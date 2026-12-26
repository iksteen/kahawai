//! Collection scanner (MH-2/3/5/8): walk roots, discover
//! technical metadata, compute content identity + oshash in one read pass,
//! and push FileUpsert batches up the link.
//! Scans reserve storage, not the sustained-analysis CPU slot: discovery is
//! bounded per file, identity reads cover only the first/last 64 KiB, and
//! container declarations read headers/indexes. Full-file analysis is queued
//! separately. This lets catalogue freshness progress during playback.
//!
//! The durable scanner reconciles complete directory inventories before probing.
//! Unchanged media reuses its stored probe and hashes; sidecars are refreshed
//! independently. Only new/changed media, stale discovery generations and an
//! explicit deep scan invoke discovery. Failed root walks never remove sources.
//! A rescan that finds nothing changed writes no file row at all: presence is
//! settled by comparing the walk against the stored inventory in memory, so
//! the catalogue commits twice (begin and finish) however large the walk.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use kahawai_proto::v1::{FileError, FileRecord, FileUpsert, HostToHub, ScanProgress, host_to_hub};
use tokio::sync::mpsc::Sender;

pub use kahawai_core::media::CollectionConfig;

const AUDIO_EXTS: &[&str] = &["flac", "mp3", "m4a", "ogg", "opus", "wav", "aac", "wma"];

const MEDIA_EXTS: &[&str] = &[
    "mkv", "mp4", "m4v", "webm", "avi", "mov", "ts", "m2ts", "ogv", // video
    "flac", "mp3", "ogg", "oga", "opus", "m4a", "aac", "wav", // audio
];
const BATCH: usize = 32;

/// Counts of the scan in flight, one per collection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanCounts {
    /// Files discovered or refreshed this scan.
    pub scanned: u32,
    pub failed: u32,
    /// Unchanged files answered from the stored probe.
    pub skipped: u32,
}

/// Live scan counters, held in memory by the runtime that owns the scan
/// tasks. They are a progress line for the hub's admin view and nothing
/// decides on them, so they are not durable: SQLite used to carry them and
/// every refresh was one fsynced autocommit — fifty-odd per no-change walk of
/// a large music collection on a NAS whose fsync costs 40–240 ms. The
/// `scanning` flag and the generations stay in the catalogue; they are what
/// answering a hub's cursor and the replay floor are decided on.
#[derive(Debug, Clone, Default)]
pub struct ScanCounters(
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, ScanCounts>>>,
);

impl ScanCounters {
    pub fn new() -> Self {
        Self::default()
    }

    fn set(&self, collection: &str, counts: ScanCounts) {
        self.0
            .lock()
            .unwrap()
            .insert(collection.to_string(), counts);
    }

    /// Zero until the first scan of this process starts.
    pub fn counts(&self, collection: &str) -> ScanCounts {
        self.0
            .lock()
            .unwrap()
            .get(collection)
            .copied()
            .unwrap_or_default()
    }
}
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanOutcome {
    Completed,
    InSync,
    RootAdoptionAcknowledged,
}

#[derive(Clone)]
pub(crate) struct ScanAdmission {
    scheduler: crate::scheduler::Scheduler,
    resources: crate::scheduler::Resources,
    priority: crate::scheduler::Priority,
    owner: Option<String>,
}

impl ScanAdmission {
    pub(crate) fn new(
        scheduler: crate::scheduler::Scheduler,
        resources: crate::scheduler::Resources,
        priority: crate::scheduler::Priority,
        owner: Option<String>,
    ) -> Self {
        Self {
            scheduler,
            resources,
            priority,
            owner,
        }
    }
}

async fn scan_blocking<T, F>(permit: &crate::scheduler::JobPermit, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(crate::scheduler::JobPermit) -> T + Send + 'static,
{
    permit.checkpoint().await?;
    let permit = permit.clone();
    tokio::task::spawn_blocking(move || work(permit))
        .await
        .context("scan blocking task failed")
}

/// Protocol-4 scan: reconcile the filesystem into the mediahost's own durable
/// catalogue. Network links consume versions independently and are never on
/// this I/O path, so reconnecting a second hub cannot start a second walker.
pub(crate) async fn scan_local_collection(
    cfg: CollectionConfig,
    catalog: crate::catalog::Catalog,
    counters: ScanCounters,
    changed_files: std::collections::HashSet<PathBuf>,
    deep: bool,
    permit: crate::scheduler::JobPermit,
) -> Result<u64> {
    let generation = catalog.begin_scan(&cfg.name).await?;
    counters.set(&cfg.name, ScanCounts::default());
    let known = std::sync::Arc::new(catalog.known_files(&cfg.name).await?);
    let changed_files = std::sync::Arc::new(changed_files);
    let include_audio = cfg.media_type == "music";
    let music = cfg.media_type == "music";
    // Roots settled by this scan: reconciled ones are exact, unavailable ones
    // are left alone. finish_scan sweeps only what is outside this set.
    let mut retained_roots = std::collections::HashSet::new();
    let (mut scanned, mut failed, mut skipped, mut refreshed) = (0u32, 0u32, 0u32, 0u32);

    let mut inventories = Vec::new();
    for configured_root in cfg.resolved_roots() {
        let root_token = configured_root.token;
        let root = configured_root.path;
        let root_for_walk = root.clone();
        let paths = match scan_blocking(&permit, move |permit| {
            walk_interruptible(&root_for_walk, include_audio, || {
                permit.checkpoint_blocking()
            })
        })
        .await?
        {
            Ok(paths) => paths,
            Err(error) => {
                failed += 1;
                retained_roots.insert(root_token.clone());
                tracing::warn!(collection = %cfg.name, %root_token,
                    error = format!("{error:#}"), "collection root unavailable");
                continue;
            }
        };
        let present: Vec<String> = paths
            .iter()
            .map(|(root, path)| {
                path.strip_prefix(root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        catalog
            .reconcile_root(&cfg.name, &root_token, &present)
            .await?;
        retained_roots.insert(root_token.clone());
        inventories.push((root_token, paths));
    }
    for (root_token, paths) in inventories {
        for batch in paths.chunks(250) {
            let batch = batch.to_vec();
            let known = known.clone();
            let changed_files = changed_files.clone();
            let batch_root_token = root_token.clone();
            let verdicts = scan_blocking(&permit, move |permit| {
                let folders = Folders::default();
                batch
                    .into_iter()
                    .map(|(root_local, path)| {
                        permit.checkpoint_blocking()?;
                        let rel = path
                            .strip_prefix(&root_local)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .into_owned();
                        let old = known.get(&(batch_root_token.clone(), rel.clone()));
                        let action = classify_file(
                            &folders,
                            &root_local,
                            &path,
                            old,
                            deep || changed_files.contains(&path),
                            music,
                        );
                        Ok((root_local, path, rel, action))
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .await??;
            let mut baselines = Vec::new();
            for (root_local, path, rel, action) in verdicts {
                let metadata_stale = match action {
                    ScanAction::Unchanged => {
                        skipped += 1;
                        continue;
                    }
                    ScanAction::Baseline(revision) => {
                        skipped += 1;
                        baselines.push((rel, revision));
                        continue;
                    }
                    ScanAction::Sidecars(mut record) => {
                        refreshed += 1;
                        record.source = Some(kahawai_proto::v1::SourcePath {
                            root_token: root_token.clone(),
                            path_rel: rel,
                        });
                        catalog.upsert_file(&cfg.name, &record, generation).await?;
                        continue;
                    }
                    ScanAction::Probe { metadata_stale } => metadata_stale,
                };
                let (root2, path2) = (root_local.clone(), path.clone());
                match scan_blocking(&permit, move |_permit| inspect(&root2, &path2)).await? {
                    Ok((size, mtime_unix, head_xxh3, tail_xxh3, oshash, info)) => {
                        scanned += 1;
                        catalog
                            .upsert_file_with_music_tag_generation(
                                &cfg.name,
                                &FileRecord {
                                    source: Some(kahawai_proto::v1::SourcePath {
                                        root_token: root_token.clone(),
                                        path_rel: rel,
                                    }),
                                    size,
                                    mtime_unix,
                                    head_xxh3,
                                    tail_xxh3,
                                    oshash,
                                    streams_json: serde_json::to_string(&info)?,
                                },
                                generation,
                                if music {
                                    kahawai_media::MUSIC_TAG_GENERATION
                                } else {
                                    0
                                },
                            )
                            .await?;
                    }
                    Err(error) => {
                        failed += 1;
                        if metadata_stale {
                            // A requested metadata refresh failed against bytes whose
                            // stat, identity and sidecars are unchanged. The
                            // old probe remains usable; keep it visible and
                            // leave its generation stale so a later scan tries
                            // again instead of turning an optional metadata
                            // refresh into media loss.
                            tracing::warn!(path = %path.display(), error = format!("{error:#}"),
                                "metadata refresh failed; retaining previous source");
                            continue;
                        }
                        tracing::warn!(path = %path.display(), error = format!("{error:#}"),
                            "scan failed");
                        catalog
                            .record_error(
                                &cfg.name,
                                &FileError {
                                    collection_id: cfg.name.clone(),
                                    source: Some(kahawai_proto::v1::SourcePath {
                                        root_token: root_token.clone(),
                                        path_rel: rel,
                                    }),
                                    error: format!("{error:#}"),
                                },
                                generation,
                            )
                            .await?;
                    }
                }
            }
            catalog
                .baseline_sidecars(&cfg.name, &root_token, &baselines)
                .await?;
            counters.set(
                &cfg.name,
                ScanCounts {
                    scanned: scanned + refreshed,
                    failed,
                    skipped,
                },
            );
        }
    }
    counters.set(
        &cfg.name,
        ScanCounts {
            scanned: scanned + refreshed,
            failed,
            skipped,
        },
    );
    let version = catalog
        .finish_scan(&cfg.name, generation, &retained_roots)
        .await?;
    tracing::info!(collection = %cfg.name, scanned, refreshed, failed, skipped, version,
        "local catalogue scan complete");
    Ok(version)
}

enum ScanAction {
    Unchanged,
    Baseline(String),
    Sidecars(FileRecord),
    Probe { metadata_stale: bool },
}

fn classify_file(
    folders: &Folders,
    root: &Path,
    path: &Path,
    old: Option<&crate::catalog::KnownFile>,
    deep: bool,
    music: bool,
) -> ScanAction {
    let probe = ScanAction::Probe {
        metadata_stale: false,
    };
    let Some(old) = old else { return probe };
    if deep
        || !std::fs::metadata(path).is_ok_and(|meta| {
            meta.len() == old.size
                && meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_secs() as i64)
                    == Some(old.mtime_unix)
        })
    {
        return probe;
    }
    if old.reprobe_required
        || (music && old.music_tag_generation < kahawai_media::MUSIC_TAG_GENERATION)
    {
        return ScanAction::Probe {
            metadata_stale: true,
        };
    }
    let Ok(mut info) = serde_json::from_str::<kahawai_core::media::MediaInfo>(&old.streams_json)
    else {
        return probe;
    };
    let previous = info.clone();
    refresh_sidecars(folders, root, path, &mut info);
    if info == previous {
        return ScanAction::Unchanged;
    }
    if previous.sidecar_revision.is_none() {
        let revision = info.sidecar_revision.take();
        if info == previous
            && let Some(revision) = revision
        {
            // Learning the initial stat baseline is not a sidecar change.
            // Keep it local instead of republishing every existing album/movie.
            return ScanAction::Baseline(revision);
        }
        info.sidecar_revision = revision;
    }
    ScanAction::Sidecars(FileRecord {
        source: None,
        size: old.size,
        mtime_unix: old.mtime_unix,
        head_xxh3: old.head_xxh3,
        tail_xxh3: old.tail_xxh3,
        oshash: old.oshash,
        streams_json: serde_json::to_string(&info).expect("media info serializes"),
    })
}

/// Scan one collection, sending batches over the link. Errors only when the
/// link is gone; per-file failures become FileError messages (MH-8).
pub(crate) async fn scan_collection(
    cfg: CollectionConfig,
    tx: Sender<HostToHub>,
    mut manifest: tokio::sync::mpsc::Receiver<kahawai_proto::v1::Manifest>,
    force_dirs: std::collections::HashSet<std::path::PathBuf>,
    deep: bool,
    sync_version: u64,
    admission: ScanAdmission,
) -> Result<ScanOutcome> {
    let (mut scanned, mut failed, mut skipped) = (0u32, 0u32, 0u32);
    // Live progress (HUB-35/HUB-26): a start beacon (after the in-sync
    // gate — a skipped scan must not leave a stale "scanning" state),
    // then interim reports for the admin UI.
    let mut last_reported = 0u32;
    let mut batch: Vec<FileRecord> = Vec::with_capacity(BATCH);

    // Collect the protocol-3 manifest (chunked). Hub slowness is not
    // permission to scan: root adoption can legitimately hold SQLite while it
    // rewrites a large legacy collection, and converting that latency into a
    // full scan defeats the lossless upgrade. Link teardown drops the engine
    // and this sender, so a closed channel still fails the cycle promptly.
    let mut known: std::collections::HashMap<(String, String), (u64, i64, String)> =
        Default::default();
    let mut compare_sidecars = false;
    loop {
        let m = manifest
            .recv()
            .await
            .context("link closed before manifest completed")?;
        if m.in_sync {
            if m.root_adoption {
                tx.send(HostToHub {
                    msg: Some(host_to_hub::Msg::RootAdoptionAck(
                        kahawai_proto::v1::RootAdoptionAck {
                            collection_id: cfg.name.clone(),
                        },
                    )),
                })
                .await
                .context("link closed before root adoption acknowledgement")?;
                tracing::info!(collection = %cfg.name,
                    "root adoption acknowledged; retrying deferred scan");
                return Ok(ScanOutcome::RootAdoptionAcknowledged);
            }
            tracing::info!(collection = %cfg.name, "in sync with hub; scan skipped");
            return Ok(ScanOutcome::InSync);
        }
        compare_sidecars |= m.sidecars_compared;
        for e in m.entries {
            let source = e.source.context("manifest entry missing exact source")?;
            known.insert(
                (source.root_token, source.path_rel),
                (e.size, e.mtime_unix, e.sidecars),
            );
        }
        if m.done {
            break;
        }
    }
    // The manifest is control-plane input, not media work. Reserving CPU and
    // storage while a hub produces it can stall unrelated local work for an
    // unbounded network/database wait.
    let permit = admission
        .scheduler
        .acquire(
            admission.priority,
            admission.resources,
            admission.owner,
            format!("catalog scan {}", cfg.name),
        )
        .await?;
    tx.send(HostToHub {
        msg: Some(host_to_hub::Msg::ScanProgress(ScanProgress {
            collection_id: cfg.name.clone(),
            scanned: 0,
            failed: 0,
            complete: false,
            skipped: 0,
            sync_version: 0,
        })),
    })
    .await
    .context("link closed")?;
    let mut seen_batch: Vec<kahawai_proto::v1::SourcePath> = Vec::new();

    let include_audio = cfg.media_type == "music";
    let force = std::sync::Arc::new(force_dirs);
    for configured_root in cfg.resolved_roots() {
        let root_token = configured_root.token;
        let root = configured_root.path;
        let paths = match scan_blocking(&permit, move |permit| {
            walk_interruptible(&root, include_audio, || permit.checkpoint_blocking())
        })
        .await?
        {
            Ok(paths) => paths,
            Err(error) => {
                // One unavailable mount must not make another root stand in
                // for it, nor may reconciliation interpret its whole manifest
                // as deleted. Report the exact root and carry its prior rows
                // forward as seen; later sweeps retry it independently.
                failed += 1;
                tracing::warn!(collection = %cfg.name, %root_token,
                    error = format!("{error:#}"), "collection root unavailable");
                tx.send(HostToHub {
                    msg: Some(host_to_hub::Msg::FileError(FileError {
                        collection_id: cfg.name.clone(),
                        source: Some(kahawai_proto::v1::SourcePath {
                            root_token: root_token.clone(),
                            path_rel: String::new(),
                        }),
                        error: format!("root unavailable: {error:#}"),
                    })),
                })
                .await
                .context("link closed")?;
                seen_batch.extend(known.keys().filter(|(token, _)| token == &root_token).map(
                    |(token, path_rel)| kahawai_proto::v1::SourcePath {
                        root_token: token.clone(),
                        path_rel: path_rel.clone(),
                    },
                ));
                if seen_batch.len() >= 1000 {
                    send_seen(&tx, &cfg.name, std::mem::take(&mut seen_batch)).await?;
                }
                continue;
            }
        };
        // Stat in batches ON THE BLOCKING POOL: a network mount makes
        // each stat a round trip, and doing tens of thousands of them
        // inline starved async peers of this task for tens of seconds.
        // Each batch yields (rel, unchanged) verdicts.
        for stat_batch in paths.chunks(250).map(<[_]>::to_vec) {
            let known2 = known.clone();
            let root_token2 = root_token.clone();
            let force2 = force.clone();
            let compare2 = compare_sidecars;
            let verdicts: Vec<((std::path::PathBuf, std::path::PathBuf), String, bool)> =
                scan_blocking(&permit, move |permit| {
                    let folders = Folders::default();
                    stat_batch
                        .into_iter()
                        .map(|(root_local, path)| {
                            permit.checkpoint_blocking()?;
                            let rel = path
                                .strip_prefix(&root_local)
                                .unwrap_or(&path)
                                .to_string_lossy()
                                .into_owned();
                            let unchanged = !deep
                                && !path.parent().is_some_and(|p| force2.contains(p))
                                && known2.get(&(root_token2.clone(), rel.clone())).is_some_and(
                                    |(size, mtime, sidecars)| {
                                        let stat_matches =
                                            std::fs::metadata(&path).is_ok_and(|m| {
                                                m.len() == *size
                                                    && m.modified()
                                                        .ok()
                                                        .and_then(|t| {
                                                            t.duration_since(std::time::UNIX_EPOCH)
                                                                .ok()
                                                        })
                                                        .map(|d| d.as_secs() as i64)
                                                        == Some(*mtime)
                                            });
                                        // Size and mtime describe the MEDIA file and do
                                        // not move when a .nfo or a cover appears beside
                                        // it, so a sidecar dropped in next to an
                                        // already-scanned file used to stay invisible
                                        // until the file itself changed. Costs a few
                                        // stats per file, and only where the hub asked.
                                        stat_matches
                                            && (!compare2
                                                || &sidecar_sig(&folders, &root_local, &path)
                                                    == sidecars)
                                    },
                                );
                            Ok(((root_local, path), rel, unchanged))
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .await??;
            for ((root_local, path), rel, unchanged) in verdicts {
                if unchanged {
                    skipped += 1;
                    seen_batch.push(kahawai_proto::v1::SourcePath {
                        root_token: root_token.clone(),
                        path_rel: rel,
                    });
                    if seen_batch.len() >= 1000 {
                        send_seen(&tx, &cfg.name, std::mem::take(&mut seen_batch)).await?;
                    }
                    continue;
                }
                let (r, p) = (root_local.clone(), path.clone());
                let record = scan_blocking(&permit, move |_permit| inspect(&r, &p)).await?;
                match record {
                    Ok((size, mtime_unix, head_xxh3, tail_xxh3, oshash, info)) => {
                        scanned += 1;
                        batch.push(FileRecord {
                            source: Some(kahawai_proto::v1::SourcePath {
                                root_token: root_token.clone(),
                                path_rel: rel,
                            }),
                            size,
                            mtime_unix,
                            head_xxh3,
                            tail_xxh3,
                            oshash,
                            streams_json: serde_json::to_string(&info)?,
                        });
                        if batch.len() >= BATCH {
                            send_upsert(&tx, &cfg.name, std::mem::take(&mut batch)).await?;
                        }
                    }
                    Err(e) => {
                        failed += 1;
                        tracing::warn!(path = %path.display(), error = format!("{e:#}"), "scan failed");
                        tx.send(HostToHub {
                            msg: Some(host_to_hub::Msg::FileError(FileError {
                                collection_id: cfg.name.clone(),
                                source: Some(kahawai_proto::v1::SourcePath {
                                    root_token: root_token.clone(),
                                    path_rel: rel,
                                }),
                                error: format!("{e:#}"),
                            })),
                        })
                        .await
                        .context("link closed")?;
                    }
                }
            }
            // Interim progress once per stat batch, counting skips too —
            // an incremental rescan of an unchanged collection is mostly
            // skips, and those must move the admin UI as well.
            let processed = scanned + failed + skipped;
            if processed - last_reported >= 500 {
                last_reported = processed;
                tx.send(HostToHub {
                    msg: Some(host_to_hub::Msg::ScanProgress(ScanProgress {
                        collection_id: cfg.name.clone(),
                        scanned,
                        failed,
                        complete: false,
                        skipped,
                        sync_version: 0,
                    })),
                })
                .await
                .context("link closed")?;
            }
        }
    }
    if !batch.is_empty() {
        send_upsert(&tx, &cfg.name, batch).await?;
    }
    if !seen_batch.is_empty() {
        send_seen(&tx, &cfg.name, seen_batch).await?;
    }
    tx.send(HostToHub {
        msg: Some(host_to_hub::Msg::ScanProgress(ScanProgress {
            collection_id: cfg.name.clone(),
            scanned,
            failed,
            complete: true,
            skipped,
            sync_version,
        })),
    })
    .await
    .context("link closed")?;
    tracing::info!(collection = %cfg.name, scanned, failed, skipped, "scan complete");
    Ok(ScanOutcome::Completed)
}

async fn send_seen(
    tx: &Sender<HostToHub>,
    collection: &str,
    sources: Vec<kahawai_proto::v1::SourcePath>,
) -> Result<()> {
    tx.send(HostToHub {
        msg: Some(host_to_hub::Msg::FilesSeen(kahawai_proto::v1::FilesSeen {
            collection_id: collection.to_string(),
            sources,
        })),
    })
    .await
    .context("link closed")
}

async fn send_upsert(
    tx: &Sender<HostToHub>,
    collection: &str,
    files: Vec<FileRecord>,
) -> Result<()> {
    tx.send(HostToHub {
        msg: Some(host_to_hub::Msg::FileUpsert(FileUpsert {
            collection_id: collection.to_string(),
            files,
        })),
    })
    .await
    .context("link closed")
}

/// Media files under `root`, sorted for deterministic batches.
#[cfg(test)]
fn walk(root: &Path, include_audio: bool) -> Result<Vec<(PathBuf, PathBuf)>> {
    walk_interruptible(root, include_audio, || Ok(()))
}

fn walk_interruptible(
    root: &Path,
    include_audio: bool,
    mut checkpoint: impl FnMut() -> Result<()>,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        checkpoint()?;
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let is_media = entry
            .path()
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                let e = e.to_ascii_lowercase();
                MEDIA_EXTS.contains(&e.as_str())
                    || (include_audio && AUDIO_EXTS.contains(&e.as_str()))
            });
        if is_media {
            out.push((root.to_path_buf(), entry.into_path()));
        }
    }
    out.sort();
    Ok(out)
}

type Inspected = (u64, i64, u64, u64, u64, kahawai_core::media::MediaInfo);

/// One stat + one head/tail read pass + GStreamer discovery + sidecars.
fn inspect(root: &Path, path: &Path) -> Result<Inspected> {
    let meta = std::fs::metadata(path)?;
    let size = meta.len();
    let mtime_unix = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (head_xxh3, tail_xxh3, oshash) = identity_hashes(path, size)?;
    let mut info = kahawai_media::discover(path, DISCOVER_TIMEOUT)?;
    refresh_sidecars(&Folders::default(), root, path, &mut info);
    // The longest keyframe gap, from the container index — kilobytes of
    // reads, and the only honest bound on a copy session's segment
    // length (and so on EXT-X-TARGETDURATION). Failure is not fatal:
    // the field stays None and callers treat that as "could be long".
    if let Some(v) = info.video.first_mut() {
        match kahawai_media::subindex::max_keyframe_interval_ms(path) {
            Ok(ms) => v.max_keyframe_interval_ms = ms,
            Err(e) => tracing::debug!(
                path = %path.display(),
                error = format!("{e:#}"),
                "keyframe interval probe failed"
            ),
        }
    }
    // MH-4: declare embedded attachments (fonts) — name/mime/byte range
    // only, payloads are never read at scan time. Chapters come off the
    // same header walk, and from the container rather than from
    // discovery's TOC: matroskademux posts no TOC for some files whose
    // chapters this reads out exactly.
    if matches!(info.container.as_deref(), Some("matroska" | "webm")) {
        match kahawai_media::subindex::declare(path) {
            Ok(declared) => {
                info.attachments = Some(declared.attachments);
                info.chapters = Some(declared.chapters);
                if let Some(tracks) = declared.subtitles {
                    apply_declared_subtitles(path, &mut info.subtitles, &tracks);
                }
            }
            Err(e) => {
                tracing::debug!(
                    path = %path.display(),
                    error = format!("{e:#}"),
                    "container header declaration failed"
                );
                // Discovery pre-filled chapters from the demuxer's TOC, which
                // for matroska is exactly the answer this sparse read exists
                // to replace (the demuxer misses some). A failed declaration
                // leaves the question OPEN for the backfill worklist rather
                // than settling it with the unreliable answer.
                info.chapters = None;
            }
        }
    }
    Ok((size, mtime_unix, head_xxh3, tail_xxh3, oshash, info))
}

/// The header's names and flags onto discovery's streams. Entry n is the
/// stream served as `e{n}`, which is the alignment extraction already
/// relies on; when the counts disagree that alignment is in doubt, and a
/// flag on the wrong track is worse than none, so the streams keep only
/// what discovery found.
///
/// The header also fills what discovery could not say. matroskademux has
/// no mapping for `S_TEXT/WEBVTT` (the Netflix WEB-DL muxing): the track
/// arrives as `application/x-subtitle-unknown`, with no language, and was
/// stored as an unservable "unknown". Its blocks are plain cue text, which
/// both extraction paths already read as text whatever the caps say, so
/// naming it `webvtt` is all it takes for the hub to serve it. Only the
/// Matroska form: WebM's `D_WEBVTT/*` prefixes each payload with the cue's
/// identifier and settings lines, which extraction would show as text.
fn apply_declared_subtitles(
    path: &Path,
    streams: &mut [kahawai_core::media::SubtitleStream],
    declared: &[kahawai_media::subindex::DeclaredSubtitle],
) {
    use kahawai_core::media::SubtitleVariant;
    if streams.len() != declared.len() {
        tracing::debug!(
            path = %path.display(),
            discovered = streams.len(),
            declared = declared.len(),
            "subtitle track counts differ; no header flags applied"
        );
        return;
    }
    for (stream, track) in streams.iter_mut().zip(declared) {
        if stream.title.is_none() {
            stream.title = track.name.clone();
        }
        if stream.format == "unknown" && track.codec_id == "S_TEXT/WEBVTT" {
            stream.format = "webvtt".into();
        }
        if stream.language.is_none() {
            stream.language = track.language.clone();
        }
        let flags = SubtitleVariant {
            forced: track.forced,
            hearing_impaired: track.hearing_impaired,
            commentary: track.commentary,
        };
        let named = stream
            .title
            .as_deref()
            .map(SubtitleVariant::from_title)
            .unwrap_or_default();
        stream.variant = flags.union(named);
    }
}

/// The image and subtitle files of each directory looked at so far, so that
/// sidecar matching reads a directory once however many media files share it.
///
/// Every media file is matched against its directory's names on every scan. A
/// library kept as one flat folder makes that quadratic, which is harmless as
/// a comparison of names in memory and was not as system calls: 949 movies in
/// a 1,270-entry folder took over three minutes an hour to find unchanged.
///
/// A listing is a snapshot. Keep one of these for a batch, never for longer:
/// a sidecar that appears after it was read is found by the next scan.
#[derive(Default)]
struct Folders(
    std::cell::RefCell<std::collections::HashMap<PathBuf, Option<std::rc::Rc<FolderListing>>>>,
);

/// Files by extension alone: whether an entry is a regular file costs a
/// system call, so it is asked only of an entry whose name already matched.
struct FolderListing {
    /// Sorted, so the first match does not depend on directory order.
    images: Vec<PathBuf>,
    subtitles: Vec<PathBuf>,
}

impl Folders {
    /// `None` when the directory cannot be read.
    fn list(&self, dir: &Path) -> Option<std::rc::Rc<FolderListing>> {
        if let Some(known) = self.0.borrow().get(dir) {
            return known.clone();
        }
        let listing = std::fs::read_dir(dir).ok().map(|entries| {
            let (mut images, mut subtitles) = (Vec::new(), Vec::new());
            for path in entries.flatten().map(|entry| entry.path()) {
                let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
                    continue;
                };
                if IMAGE_EXTS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(ext))
                {
                    images.push(path);
                } else if SUBTITLE_EXTS
                    .iter()
                    .any(|(known, _)| known.eq_ignore_ascii_case(ext))
                {
                    subtitles.push(path);
                }
            }
            images.sort();
            std::rc::Rc::new(FolderListing { images, subtitles })
        });
        self.0
            .borrow_mut()
            .insert(dir.to_path_buf(), listing.clone());
        listing
    }
}

/// Refresh only facts about companion files. No media content reads or
/// discovery. Include sub-second timestamps and sizes so in-place edits are
/// visible on ordinary sweeps too, even if a watcher event was missed.
fn refresh_sidecars(
    folders: &Folders,
    root: &Path,
    path: &Path,
    info: &mut kahawai_core::media::MediaInfo,
) {
    info.external_subtitles = find_sidecars(folders, root, path);
    info.artwork = find_artwork(folders, root, path);
    info.artwork_images = find_title_images(folders, root, path);
    info.season_artwork = path
        .strip_prefix(root)
        .ok()
        .and_then(|p| p.to_str())
        .and_then(kahawai_core::names::parse_episode)
        .map(|_| find_season_artwork(folders, root, path));
    info.nfo = find_nfo(root, path);
    let mut paths: Vec<String> = info
        .external_subtitles
        .iter()
        .map(|s| s.path_rel.clone())
        .chain(info.artwork.iter().cloned())
        .chain(info.artwork_images.values().cloned())
        .chain(info.nfo.iter().cloned())
        .chain(info.season_artwork.iter().flatten().map(|a| a.path.clone()))
        .collect();
    // VobSub's index and payload are one external subtitle.
    paths.extend(
        info.external_subtitles
            .iter()
            .filter(|s| s.path_rel.ends_with(".idx"))
            .map(|s| {
                Path::new(&s.path_rel)
                    .with_extension("sub")
                    .to_string_lossy()
                    .into_owned()
            }),
    );
    paths.sort();
    paths.dedup();
    info.sidecar_revision = if paths.is_empty() {
        None
    } else {
        let stamps: Vec<_> = paths
            .into_iter()
            .map(|rel| {
                let stamp = std::fs::metadata(root.join(&rel)).ok().map(|meta| {
                    (
                        meta.len(),
                        meta.modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()),
                    )
                });
                (rel, stamp)
            })
            .collect();
        Some(format!(
            "{:016x}",
            xxhash_rust::xxh3::xxh3_64(
                &serde_json::to_vec(&stamps).expect("sidecar stamps serialize")
            )
        ))
    };
}

/// Local artwork (MH-4): a cover image in the media file's directory.
/// Names in preference order; first hit wins.
/// The sidecars visible beside `media` right now, in the hub's spelling
/// (`kahawai_hub::registry::sidecar_sig`). The two must agree verbatim:
/// this is compared as a string, not parsed.
fn sidecar_sig(folders: &Folders, root: &Path, media: &Path) -> String {
    let nfo = find_nfo(root, media).unwrap_or_default();
    let art = find_artwork(folders, root, media).unwrap_or_default();
    let seasons = find_season_artwork(folders, root, media);
    let images = find_title_images(folders, root, media);
    // Subtitle sidecars too (.srt/.ass/.vtt, .idx pairs): a pair
    // appearing next to an UNCHANGED movie must bust the identity
    // fast-path, or it stays invisible until the movie changes.
    let mut subs: Vec<String> = find_sidecars(folders, root, media)
        .into_iter()
        .map(|s| s.path_rel)
        .collect();
    subs.sort();
    subs.dedup();
    if nfo.is_empty()
        && art.is_empty()
        && subs.is_empty()
        && seasons.is_empty()
        && images.is_empty()
    {
        return String::new();
    }
    let mut base = format!("n:{nfo}|a:{art}|s:{}", subs.join(","));
    if !images.is_empty() {
        base.push_str(&format!(
            "|images:{}",
            images
                .iter()
                .map(|(kind, path)| format!("{kind}:{path}"))
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    if seasons.is_empty() {
        base
    } else {
        format!(
            "{base}|seasons:{}",
            seasons
                .iter()
                .map(|s| format!("{}:{}", s.season, s.path))
                .collect::<Vec<_>>()
                .join(",")
        )
    }
}

/// Conventional season directory names must agree with the episode's own
/// parsed number; folder positions and absolute anime numbers are not evidence.
fn season_dir(dir: &Path) -> Option<u32> {
    let name = dir.file_name()?.to_str()?.to_ascii_lowercase();
    if name == "specials" {
        return Some(0);
    }
    let number = name
        .strip_prefix("season")
        .or_else(|| name.strip_prefix('s'))?
        .trim();
    if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}
const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp"];

fn image_in(folders: &Folders, root: &Path, dir: &Path, names: &[String]) -> Option<String> {
    let listing = folders.list(dir)?;
    let has = |part: Option<&std::ffi::OsStr>, wanted: &str| {
        part.and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case(wanted))
    };
    for name in names {
        for ext in IMAGE_EXTS {
            for p in &listing.images {
                if has(p.file_stem(), name) && has(p.extension(), ext) && p.is_file() {
                    return p
                        .strip_prefix(root)
                        .ok()
                        .map(|p| p.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}
fn title_artwork_dir<'a>(root: &Path, media: &'a Path) -> Option<&'a Path> {
    let mut dir = media.parent()?;
    let parsed = media
        .strip_prefix(root)
        .ok()
        .and_then(|p| p.to_str())
        .and_then(kahawai_core::names::parse_episode);
    if season_dir(dir).is_some_and(|n| parsed.as_ref().is_some_and(|g| g.season == Some(n))) {
        dir = dir.parent()?;
    }
    Some(dir)
}

fn find_title_images(
    folders: &Folders,
    root: &Path,
    media: &Path,
) -> std::collections::BTreeMap<String, String> {
    let Some(dir) = title_artwork_dir(root, media) else {
        return Default::default();
    };
    [
        ("logo", &["clearlogo", "logo"][..]),
        ("banner", &["banner"][..]),
        ("backdrop", &["fanart", "backdrop", "background"][..]),
    ]
    .into_iter()
    .filter_map(|(kind, names)| {
        image_in(
            folders,
            root,
            dir,
            &names.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        )
        .map(|path| (kind.to_owned(), path))
    })
    .collect()
}

fn find_artwork(folders: &Folders, root: &Path, media: &Path) -> Option<String> {
    let dir = title_artwork_dir(root, media)?;
    image_in(
        folders,
        root,
        dir,
        &[
            "cover".into(),
            "folder".into(),
            "poster".into(),
            "front".into(),
        ],
    )
}
fn find_season_artwork(
    folders: &Folders,
    root: &Path,
    media: &Path,
) -> Vec<kahawai_core::media::LocalSeasonArtwork> {
    let Some(rel) = media.strip_prefix(root).ok().and_then(|p| p.to_str()) else {
        return vec![];
    };
    let Some(number) = kahawai_core::names::parse_episode(rel).and_then(|g| g.season) else {
        return vec![];
    };
    let Some(dir) = media.parent() else {
        return vec![];
    };
    let in_season = season_dir(dir) == Some(number);
    let show = if in_season {
        dir.parent().unwrap_or(dir)
    } else {
        dir
    };
    let names = if number == 0 {
        vec![
            "season-specials-poster".into(),
            "season00-poster".into(),
            "season0-poster".into(),
        ]
    } else {
        vec![
            format!("season{number:02}-poster"),
            format!("season{number}-poster"),
        ]
    };
    let image = image_in(folders, root, show, &names).or_else(|| {
        in_season
            .then(|| {
                image_in(
                    folders,
                    root,
                    dir,
                    &[
                        "poster".into(),
                        "cover".into(),
                        "folder".into(),
                        "front".into(),
                    ],
                )
            })
            .flatten()
    });
    image
        .map(|path| {
            vec![kahawai_core::media::LocalSeasonArtwork {
                season: number,
                path,
            }]
        })
        .unwrap_or_default()
}

/// A Kodi-style .nfo for this file (HUB-9): `<stem>.nfo` beside it, else
/// the directory's `movie.nfo`/`tvshow.nfo`. Only the path is recorded —
/// the hub reads and parses it, because that is where the provider chain
/// lives and the file is tiny.
fn find_nfo(root: &Path, media: &Path) -> Option<String> {
    let dir = media.parent()?;
    let rel = |p: &Path| {
        p.strip_prefix(root)
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned()
    };
    let beside = media.with_extension("nfo");
    if beside.is_file() {
        return Some(rel(&beside));
    }
    for name in ["movie.nfo", "tvshow.nfo"] {
        let p = dir.join(name);
        if p.is_file() {
            return Some(rel(&p));
        }
    }
    None
}

const SUBTITLE_EXTS: &[(&str, &str)] = &[
    ("srt", "srt"),
    ("ass", "ass"),
    ("ssa", "ass"),
    ("vtt", "vtt"),
];

/// Sidecar subtitles (MH-4): files in the media file's directory named
/// `<stem>.<ext>` or `<stem>.<tokens>.<ext>`; the first token after the
/// stem is recorded verbatim as the language ("Movie.en.srt" → "en").
fn find_sidecars(
    folders: &Folders,
    root: &Path,
    media: &Path,
) -> Vec<kahawai_core::media::SidecarSubtitle> {
    let mut out = Vec::new();
    let (Some(stem), Some(dir)) = (media.file_stem().and_then(|s| s.to_str()), media.parent())
    else {
        return out;
    };
    let Some(listing) = folders.list(dir) else {
        return out;
    };
    for p in &listing.subtitles {
        let (Some(name), Some(ext)) = (
            p.file_name().and_then(|n| n.to_str()),
            p.extension().and_then(|x| x.to_str()),
        ) else {
            continue;
        };
        let Some((_, format)) = SUBTITLE_EXTS
            .iter()
            .find(|(e, _)| e.eq_ignore_ascii_case(ext))
        else {
            continue;
        };
        if !(name.len() > stem.len()
            && name.starts_with(stem)
            && name.as_bytes()[stem.len()] == b'.')
        {
            continue;
        }
        let middle_end = name.len() - ext.len() - 1;
        let middle = if stem.len() + 1 < middle_end {
            &name[stem.len() + 1..middle_end]
        } else {
            ""
        };
        // "Movie.en.forced.srt", "Movie.en.sdh.srt": the words after the
        // language say what kind of track it is. A name that leads with
        // one ("Movie.forced.srt") has no language rather than "forced".
        let tokens: Vec<&str> = middle.split('.').filter(|t| !t.is_empty()).collect();
        let (language, rest) = match tokens.split_first() {
            Some((first, rest))
                if !kahawai_core::media::SubtitleVariant::is_variant_word(
                    &first.to_lowercase(),
                ) =>
            {
                (Some(*first).filter(|t| t.len() <= 10), rest)
            }
            _ => (None, tokens.as_slice()),
        };
        let language = language.map(|t| t.to_lowercase());
        let variant = kahawai_core::media::SubtitleVariant::from_words(rest.iter().copied());
        out.push(kahawai_core::media::SidecarSubtitle {
            path_rel: p
                .strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .into_owned(),
            format: format.to_string(),
            language,
            track: None,
            variant,
        });
    }
    // VobSub pairs: `<stem>.idx` + `<stem>.sub` — image subtitles, one
    // entry per track inside the .idx (a single pair commonly carries
    // several languages). The .idx is small text; reading it at scan is
    // how the languages become known at all — the filename says nothing.
    let idx = dir.join(format!("{stem}.idx"));
    if idx.is_file()
        && dir.join(format!("{stem}.sub")).is_file()
        && let Ok(text) = std::fs::read_to_string(&idx)
    {
        let path_rel = idx
            .strip_prefix(root)
            .unwrap_or(&idx)
            .to_string_lossy()
            .into_owned();
        for t in kahawai_media::vobsub_file::parse_idx(&text) {
            out.push(kahawai_core::media::SidecarSubtitle {
                path_rel: path_rel.clone(),
                format: "vobsub".into(),
                language: t.language,
                track: Some(t.id),
                ..Default::default()
            });
        }
    }
    out.sort_by(|a, b| (&a.path_rel, a.track).cmp(&(&b.path_rel, b.track)));
    out
}

const CHUNK: u64 = 64 * 1024;

/// Content identity (MH-5) and OpenSubtitles moviehash in the same pass:
/// xxh3 of the first and last 64 KiB, and `size + Σ u64_le(first 64 KiB)
/// + Σ u64_le(last 64 KiB)` (wrapping).
pub fn identity_hashes(path: &Path, size: u64) -> std::io::Result<(u64, u64, u64)> {
    let mut f = std::fs::File::open(path)?;
    let mut head = vec![0u8; size.min(CHUNK) as usize];
    f.read_exact(&mut head)?;
    let mut tail = vec![0u8; size.min(CHUNK) as usize];
    f.seek(SeekFrom::Start(size.saturating_sub(CHUNK)))?;
    f.read_exact(&mut tail)?;

    let head_xxh3 = xxhash_rust::xxh3::xxh3_64(&head);
    let tail_xxh3 = xxhash_rust::xxh3::xxh3_64(&tail);
    let oshash = size
        .wrapping_add(sum_u64_le(&head))
        .wrapping_add(sum_u64_le(&tail));
    Ok((head_xxh3, tail_xxh3, oshash))
}

fn sum_u64_le(bytes: &[u8]) -> u64 {
    bytes.chunks(8).fold(0u64, |acc, c| {
        let mut buf = [0u8; 8];
        buf[..c.len()].copy_from_slice(c);
        acc.wrapping_add(u64::from_le_bytes(buf))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_image_sidecars_refresh_without_a_media_probe() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Show/Season 01");
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("Show.S01E01.mkv");
        std::fs::write(&media, b"media").unwrap();
        let logo = root.path().join("Show/ClearLogo.PNG");
        std::fs::write(&logo, b"logo").unwrap();
        std::fs::write(root.path().join("Show/banner.jpg"), b"banner").unwrap();
        std::fs::write(root.path().join("Show/fanart.webp"), b"background").unwrap();
        let mut info = kahawai_core::media::MediaInfo::default();
        refresh_sidecars(&Folders::default(), root.path(), &media, &mut info);
        assert_eq!(info.artwork_images["logo"], "Show/ClearLogo.PNG");
        assert_eq!(info.artwork_images["banner"], "Show/banner.jpg");
        assert_eq!(info.artwork_images["backdrop"], "Show/fanart.webp");
        assert!(sidecar_sig(&Folders::default(), root.path(), &media).contains("|images:"));
        let revision = info.sidecar_revision.clone();
        std::fs::write(&logo, b"replacement logo").unwrap();
        refresh_sidecars(&Folders::default(), root.path(), &media, &mut info);
        assert_ne!(revision, info.sidecar_revision);
        std::fs::remove_file(&logo).unwrap();
        refresh_sidecars(&Folders::default(), root.path(), &media, &mut info);
        assert!(!info.artwork_images.contains_key("logo"));
    }

    fn scan_admission(cfg: &CollectionConfig) -> ScanAdmission {
        let scheduler =
            crate::scheduler::Scheduler::new(std::slice::from_ref(cfg), &Default::default())
                .unwrap();
        let roots = cfg
            .resolved_roots()
            .map(|root| root.token)
            .collect::<Vec<_>>();
        let resources = scheduler.resources(roots.iter().map(String::as_str), false);
        ScanAdmission::new(
            scheduler,
            resources,
            crate::scheduler::Priority::CatalogFreshness,
            None,
        )
    }

    async fn run_local_scan(
        cfg: &CollectionConfig,
        catalog: &crate::catalog::Catalog,
        counters: &ScanCounters,
        deep: bool,
    ) -> u64 {
        let admission = scan_admission(cfg);
        let permit = admission
            .scheduler
            .acquire(
                admission.priority,
                admission.resources,
                None,
                "scan regression",
            )
            .await
            .unwrap();
        scan_local_collection(
            cfg.clone(),
            catalog.clone(),
            counters.clone(),
            Default::default(),
            deep,
            permit,
        )
        .await
        .unwrap()
    }

    async fn seed_scan_file(
        catalog: &crate::catalog::Catalog,
        root: &Path,
        name: &str,
    ) -> FileRecord {
        let path = root.join(name);
        // Deliberately unprobeable: a sidecar refresh that accidentally invokes
        // discovery will fail, rather than silently passing this regression.
        std::fs::write(&path, b"stored media facts are authoritative").unwrap();
        let meta = path.metadata().unwrap();
        let mut info = kahawai_core::media::MediaInfo {
            container: Some("mp4".into()),
            duration_ms: Some(1234),
            ..Default::default()
        };
        refresh_sidecars(&Folders::default(), root, &path, &mut info);
        let file = FileRecord {
            source: Some(kahawai_proto::v1::SourcePath {
                root_token: kahawai_core::media::root_token(root),
                path_rel: name.into(),
            }),
            size: meta.len(),
            mtime_unix: meta
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
            head_xxh3: 11,
            tail_xxh3: 22,
            oshash: 33,
            streams_json: serde_json::to_string(&info).unwrap(),
        };
        let generation = catalog.begin_scan("movies").await.unwrap();
        catalog
            .upsert_file("movies", &file, generation)
            .await
            .unwrap();
        file
    }

    #[tokio::test]
    async fn learning_sidecar_baselines_does_not_republish_the_catalogue() {
        let state = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let cfg = CollectionConfig {
            name: "movies".into(),
            media_type: "movies".into(),
            roots: vec![root.path().into()],
        };
        let catalog = crate::catalog::Catalog::open(state.path(), std::slice::from_ref(&cfg))
            .await
            .unwrap();
        let counters = ScanCounters::new();
        std::fs::write(root.path().join("Movie.nfo"), "<movie/>").unwrap();
        let mut file = seed_scan_file(&catalog, root.path(), "Movie.mp4").await;
        let mut info: kahawai_core::media::MediaInfo =
            serde_json::from_str(&file.streams_json).unwrap();
        info.sidecar_revision = None;
        file.streams_json = serde_json::to_string(&info).unwrap();
        let generation = catalog.begin_scan("movies").await.unwrap();
        let before = catalog
            .upsert_file("movies", &file, generation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            run_local_scan(&cfg, &catalog, &counters, false).await,
            before
        );
        let status = counters.counts("movies");
        assert_eq!((status.scanned, status.skipped, status.failed), (0, 1, 0));
        let known = catalog.known_files("movies").await.unwrap();
        let info: kahawai_core::media::MediaInfo =
            serde_json::from_str(&known.values().next().unwrap().streams_json).unwrap();
        assert!(info.sidecar_revision.is_some());
        assert_eq!(
            run_local_scan(&cfg, &catalog, &counters, false).await,
            before
        );
        std::fs::write(
            root.path().join("Movie.nfo"),
            "<movie><plot>changed</plot></movie>",
        )
        .unwrap();
        assert!(run_local_scan(&cfg, &catalog, &counters, false).await > before);
        assert_eq!(counters.counts("movies").failed, 0);
    }

    #[tokio::test]
    async fn sidecar_edits_refresh_without_probing_and_deep_scan_still_probes() {
        let state = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let cfg = CollectionConfig {
            name: "movies".into(),
            media_type: "movies".into(),
            roots: vec![root.path().into()],
        };
        let catalog = crate::catalog::Catalog::open(state.path(), std::slice::from_ref(&cfg))
            .await
            .unwrap();
        let counters = ScanCounters::new();
        let original = seed_scan_file(&catalog, root.path(), "Movie.mp4").await;
        seed_scan_file(&catalog, root.path(), "Neighbour.mp4").await;
        run_local_scan(&cfg, &catalog, &counters, false).await;
        let status = counters.counts("movies");
        assert_eq!((status.scanned, status.skipped, status.failed), (0, 2, 0));
        let subtitle = root.path().join("Movie.en.srt");
        let nfo = root.path().join("Movie.nfo");
        let cover = root.path().join("cover.jpg");
        let key = (
            original.source.as_ref().unwrap().root_token.clone(),
            "Movie.mp4".into(),
        );
        let mut previous = original.streams_json.clone();
        for (path, content, affected) in [
            (&subtitle, Some("subtitle"), 1),
            (&subtitle, Some("edited subtitle text"), 1),
            (&nfo, Some("<movie/>"), 1),
            (&nfo, Some("<movie><plot>new</plot></movie>"), 1),
            (&cover, Some("shared artwork"), 2),
            (&cover, Some("updated shared artwork"), 2),
            (&cover, None, 2),
            (&subtitle, None, 1),
            (&nfo, None, 1),
        ] {
            match content {
                Some(bytes) => std::fs::write(path, bytes).unwrap(),
                None => std::fs::remove_file(path).unwrap(),
            }
            run_local_scan(&cfg, &catalog, &counters, false).await;
            let status = counters.counts("movies");
            assert_eq!(
                (status.scanned, status.skipped, status.failed),
                (affected, 2 - affected, 0)
            );
            let known = catalog.known_files("movies").await.unwrap();
            let current = &known[&key];
            assert_ne!(current.streams_json, previous);
            assert_eq!(
                (current.head_xxh3, current.tail_xxh3, current.oshash),
                (11, 22, 33)
            );
            let info: kahawai_core::media::MediaInfo =
                serde_json::from_str(&current.streams_json).unwrap();
            assert_eq!(info.duration_ms, Some(1234));
            previous = current.streams_json.clone();
            run_local_scan(&cfg, &catalog, &counters, false).await;
            assert_eq!(counters.counts("movies").skipped, 2);
        }
        // A content-write event is stronger evidence than a matching second-
        // resolution mtime, but must never force a neighbour to be probed.
        let admission = scan_admission(&cfg);
        let permit = admission
            .scheduler
            .acquire(
                admission.priority,
                admission.resources,
                None,
                "exact content write",
            )
            .await
            .unwrap();
        scan_local_collection(
            cfg.clone(),
            catalog.clone(),
            counters.clone(),
            [root.path().join("Movie.mp4")].into(),
            false,
            permit,
        )
        .await
        .unwrap();
        let status = counters.counts("movies");
        assert_eq!((status.skipped, status.failed), (1, 1));
        // The remaining unchanged neighbour must actually be probed when the
        // user forces a deep scan; the failed source is retried as well.
        run_local_scan(&cfg, &catalog, &counters, true).await;
        let status = counters.counts("movies");
        assert_eq!((status.scanned, status.skipped, status.failed), (0, 0, 2));
    }

    #[tokio::test]
    async fn an_unchanged_rescan_writes_no_file_rows() {
        let state = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let cfg = CollectionConfig {
            name: "movies".into(),
            media_type: "movies".into(),
            roots: vec![root.path().into()],
        };
        let catalog = crate::catalog::Catalog::open(state.path(), std::slice::from_ref(&cfg))
            .await
            .unwrap();
        let counters = ScanCounters::new();
        seed_scan_file(&catalog, root.path(), "Movie.mp4").await;
        seed_scan_file(&catalog, root.path(), "Neighbour.mp4").await;
        let written = catalog.seen_generations("movies").await;
        let before = run_local_scan(&cfg, &catalog, &counters, false).await;
        assert_eq!(
            run_local_scan(&cfg, &catalog, &counters, false).await,
            before
        );
        assert_eq!(counters.counts("movies").skipped, 2);
        // Two scans later the rows still carry the generation that wrote
        // them: presence was settled without touching them.
        assert_eq!(catalog.seen_generations("movies").await, written);
        std::fs::remove_file(root.path().join("Neighbour.mp4")).unwrap();
        assert!(run_local_scan(&cfg, &catalog, &counters, false).await > before);
        let known = catalog.known_files("movies").await.unwrap();
        assert_eq!(known.len(), 1);
    }

    #[tokio::test]
    async fn a_root_dropped_from_the_configuration_is_swept_at_finish() {
        let state = tempfile::tempdir().unwrap();
        let kept = tempfile::tempdir().unwrap();
        let dropped = tempfile::tempdir().unwrap();
        let both = CollectionConfig {
            name: "movies".into(),
            media_type: "movies".into(),
            roots: vec![kept.path().into(), dropped.path().into()],
        };
        let catalog = crate::catalog::Catalog::open(state.path(), std::slice::from_ref(&both))
            .await
            .unwrap();
        let counters = ScanCounters::new();
        let stays = seed_scan_file(&catalog, kept.path(), "Movie.mp4").await;
        let goes = seed_scan_file(&catalog, dropped.path(), "Other.mp4").await;
        let only_kept = CollectionConfig {
            roots: vec![kept.path().into()],
            ..both
        };
        run_local_scan(&only_kept, &catalog, &counters, false).await;
        let known = catalog.known_files("movies").await.unwrap();
        let key = |file: &FileRecord| {
            let source = file.source.as_ref().unwrap();
            (source.root_token.clone(), source.path_rel.clone())
        };
        assert!(known.contains_key(&key(&stays)));
        assert!(!known.contains_key(&key(&goes)));
    }

    #[tokio::test]
    async fn renamed_sources_are_removed_before_discovery_and_unavailable_roots_survive() {
        let state = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let missing = tempfile::tempdir().unwrap();
        let cfg = CollectionConfig {
            name: "movies".into(),
            media_type: "movies".into(),
            roots: vec![root.path().into(), missing.path().into()],
        };
        let catalog = crate::catalog::Catalog::open(state.path(), std::slice::from_ref(&cfg))
            .await
            .unwrap();
        let counters = ScanCounters::new();
        let old = seed_scan_file(&catalog, root.path(), "Movie (2019).mp4").await;
        seed_scan_file(&catalog, root.path(), "Neighbour.mp4").await;
        let unavailable = seed_scan_file(&catalog, missing.path(), "Keep.mp4").await;
        std::fs::rename(
            root.path().join("Movie (2019).mp4"),
            root.path().join("Movie (2009).mp4"),
        )
        .unwrap();
        std::fs::remove_dir_all(missing.path()).unwrap();
        let before = catalog
            .delta("movies", 0, true)
            .await
            .unwrap()
            .current_version;
        catalog.begin_scan("movies").await.unwrap();
        let token = old.source.as_ref().unwrap().root_token.clone();
        catalog
            .reconcile_root(
                "movies",
                &token,
                &["Movie (2009).mp4".into(), "Neighbour.mp4".into()],
            )
            .await
            .unwrap();
        // No probe and no finish_scan call: the tombstone is already durable
        // and streamable while the collection is still marked scanning.
        assert!(
            catalog
                .discovery_status("movies", Default::default())
                .await
                .unwrap()
                .scanning
        );
        let delta = catalog.delta("movies", before, false).await.unwrap();
        assert!(delta.records.iter().any(|r| r.kind == "file" && r.deleted));
        let known = catalog.known_files("movies").await.unwrap();
        assert!(!known.contains_key(&(token.clone(), "Movie (2019).mp4".into())));
        assert!(known.contains_key(&(token, "Neighbour.mp4".into())));
        let source = unavailable.source.unwrap();
        assert!(known.contains_key(&(source.root_token.clone(), source.path_rel.clone())));
        run_local_scan(&cfg, &catalog, &counters, false).await;
        let status = counters.counts("movies");
        assert_eq!((status.skipped, status.failed), (1, 2)); // new invalid file + unavailable root
        assert!(
            catalog
                .known_files("movies")
                .await
                .unwrap()
                .contains_key(&(source.root_token, source.path_rel))
        );
    }

    #[tokio::test]
    async fn flagged_depth_reprobes_unchanged_media_and_retries_failure() {
        use gstreamer::prelude::*;
        use sqlx::Connection as _;
        kahawai_media::init().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let cfg = CollectionConfig {
            name: "movies".into(),
            media_type: "movies".into(),
            roots: vec![root.path().into()],
        };
        let catalog = crate::catalog::Catalog::open(state.path(), std::slice::from_ref(&cfg))
            .await
            .unwrap();
        let failed = seed_scan_file(&catalog, root.path(), "Unprobeable.mp4").await;
        let path = root.path().join("Fixture.avi");
        let pipeline = gstreamer::parse::launch(&format!(
            "videotestsrc num-buffers=5 ! video/x-raw,width=32,height=32,framerate=5/1 ! jpegenc ! avimux ! filesink location={}", path.display()
        )).unwrap().downcast::<gstreamer::Pipeline>().unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let message = pipeline
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gstreamer::ClockTime::from_seconds(10),
                &[gstreamer::MessageType::Eos, gstreamer::MessageType::Error],
            )
            .expect("fixture generation timed out");
        pipeline.set_state(gstreamer::State::Null).unwrap();
        assert!(
            matches!(message.view(), gstreamer::MessageView::Eos(_)),
            "{message:?}"
        );
        let (size, mtime_unix, head_xxh3, tail_xxh3, oshash, mut info) =
            inspect(root.path(), &path).unwrap();
        assert_eq!(info.video[0].bit_depth, Some(8));
        info.video[0].bit_depth = None;
        let source = kahawai_proto::v1::SourcePath {
            root_token: kahawai_core::media::root_token(root.path()),
            path_rel: "Fixture.avi".into(),
        };
        let file = FileRecord {
            source: Some(source.clone()),
            size,
            mtime_unix,
            head_xxh3,
            tail_xxh3,
            oshash,
            streams_json: serde_json::to_string(&info).unwrap(),
        };
        catalog.upsert_file("movies", &file, 1).await.unwrap();
        // Seed the same durable requests the one-time migration writes.
        let mut connection = sqlx::SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new().filename(state.path().join("catalog.db")),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE catalog_files SET reprobe_required=1")
            .execute(&mut connection)
            .await
            .unwrap();
        connection.close().await.unwrap();
        let counters = ScanCounters::new();
        run_local_scan(&cfg, &catalog, &counters, false).await;
        let counts = counters.counts("movies");
        assert_eq!((counts.scanned, counts.failed, counts.skipped), (1, 1, 0));
        let known = catalog.known_files("movies").await.unwrap();
        let success = &known[&(source.root_token.clone(), source.path_rel.clone())];
        assert!(!success.reprobe_required);
        assert_eq!(
            (success.head_xxh3, success.tail_xxh3, success.oshash),
            (head_xxh3, tail_xxh3, oshash)
        );
        let measured: kahawai_core::media::MediaInfo =
            serde_json::from_str(&success.streams_json).unwrap();
        assert_eq!(measured.video[0].bit_depth, Some(8));
        let failed_source = failed.source.unwrap();
        let retained = &known[&(
            failed_source.root_token.clone(),
            failed_source.path_rel.clone(),
        )];
        assert!(retained.reprobe_required);
        assert_eq!(retained.streams_json, failed.streams_json);
        run_local_scan(&cfg, &catalog, &counters, false).await;
        let counts = counters.counts("movies");
        assert_eq!(
            (counts.scanned, counts.failed, counts.skipped),
            (0, 1, 1),
            "retry only the failed request"
        );
    }

    #[test]
    fn changed_media_and_corrupt_stored_probes_require_discovery() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Movie.mp4");
        std::fs::write(&path, b"media").unwrap();
        let meta = path.metadata().unwrap();
        let mut old = crate::catalog::KnownFile {
            size: meta.len(),
            mtime_unix: meta
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
            head_xxh3: 1,
            tail_xxh3: 2,
            oshash: 3,
            streams_json: "{}".into(),
            music_tag_generation: 0,
            reprobe_required: false,
        };
        assert!(matches!(
            classify_file(
                &Folders::default(),
                root.path(),
                &path,
                Some(&old),
                false,
                false
            ),
            ScanAction::Unchanged
        ));
        old.mtime_unix -= 1;
        assert!(matches!(
            classify_file(
                &Folders::default(),
                root.path(),
                &path,
                Some(&old),
                false,
                false
            ),
            ScanAction::Probe { .. }
        ));
        old.mtime_unix += 1;
        old.streams_json = "invalid".into();
        assert!(matches!(
            classify_file(
                &Folders::default(),
                root.path(),
                &path,
                Some(&old),
                false,
                false
            ),
            ScanAction::Probe { .. }
        ));
        old.streams_json = "{}".into();
        std::fs::write(&path, b"changed media bytes").unwrap();
        assert!(matches!(
            classify_file(
                &Folders::default(),
                root.path(),
                &path,
                Some(&old),
                false,
                false
            ),
            ScanAction::Probe { .. }
        ));
    }

    /// The two sides compare this as a STRING, so they must spell it the
    /// same way. A silent divergence here would rescan the whole library
    /// on every pass, or nothing ever again.
    #[test]
    fn the_sidecar_signature_matches_the_hub_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("Solaris (1972).mkv");
        std::fs::write(&media, b"x").unwrap();

        // Nothing beside it: empty on both sides, so an item with no
        // sidecars never looks changed.
        assert_eq!(sidecar_sig(&Folders::default(), root, &media), "");
        assert_eq!(kahawai_hub_sig("", "", &[]), "");

        std::fs::write(root.join("Solaris (1972).nfo"), b"<movie/>").unwrap();
        let with_nfo = sidecar_sig(&Folders::default(), root, &media);
        assert_eq!(with_nfo, kahawai_hub_sig("Solaris (1972).nfo", "", &[]));
        assert_ne!(with_nfo, "", "a dropped-in .nfo must change the signature");

        // Artwork is matched by name (cover/folder/poster/front), not
        // by the media's stem.
        std::fs::write(root.join("cover.jpg"), b"JPEG").unwrap();
        let both = sidecar_sig(&Folders::default(), root, &media);
        assert_eq!(
            both,
            kahawai_hub_sig("Solaris (1972).nfo", "cover.jpg", &[])
        );
        assert_ne!(both, with_nfo, "artwork appearing must change it too");

        // And removal is symmetric — the case that left a stale answer
        // pointing at a .nfo nobody could read.
        std::fs::remove_file(root.join("Solaris (1972).nfo")).unwrap();
        assert_ne!(
            sidecar_sig(&Folders::default(), root, &media),
            both,
            "a vanished .nfo must change it"
        );

        // A subtitle sidecar appearing beside an unchanged file must
        // change the signature too — the gap that hid 42 real .idx
        // pairs: the idx counts ONCE however many tracks it carries,
        // and the hub spells it from external_subtitles path_rels.
        let before = sidecar_sig(&Folders::default(), root, &media);
        std::fs::write(
            root.join("Solaris (1972).idx"),
            b"id: en, index: 0
id: nl, index: 1
",
        )
        .unwrap();
        std::fs::write(root.join("Solaris (1972).sub"), b"").unwrap();
        let with_subs = sidecar_sig(&Folders::default(), root, &media);
        assert_ne!(with_subs, before, "an .idx pair appearing must change it");
        assert_eq!(
            with_subs,
            kahawai_hub_sig("", "cover.jpg", &["Solaris (1972).idx".to_string()])
        );
    }

    /// The hub's spelling, copied here on purpose: if `sidecar_sig` on
    /// either side is edited alone, this test fails rather than the
    /// library silently rescanning forever.
    fn kahawai_hub_sig(nfo: &str, artwork: &str, subs: &[String]) -> String {
        if nfo.is_empty() && artwork.is_empty() && subs.is_empty() {
            return String::new();
        }
        format!("n:{nfo}|a:{artwork}|s:{}", subs.join(","))
    }

    #[test]
    fn season_sidecars_refresh_without_reprobing_or_borrowing_show_art() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Show/Season 02");
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("Show.S02E01.mkv");
        std::fs::write(&media, b"unchanged media").unwrap();
        std::fs::write(root.path().join("Show/poster.jpg"), b"show").unwrap();
        let mut info = kahawai_core::media::MediaInfo::default();
        refresh_sidecars(&Folders::default(), root.path(), &media, &mut info);
        assert_eq!(info.artwork.as_deref(), Some("Show/poster.jpg"));
        assert_eq!(info.season_artwork.as_deref(), Some([].as_slice()));
        let before = sidecar_sig(&Folders::default(), root.path(), &media);
        std::fs::write(dir.join("Poster.PNG"), b"season").unwrap();
        refresh_sidecars(&Folders::default(), root.path(), &media, &mut info);
        assert_ne!(
            before,
            sidecar_sig(&Folders::default(), root.path(), &media)
        );
        assert_eq!(info.season_artwork.as_ref().unwrap()[0].season, 2);
        let revision = info.sidecar_revision.clone();
        std::fs::write(dir.join("Poster.PNG"), b"changed season image").unwrap();
        refresh_sidecars(&Folders::default(), root.path(), &media, &mut info);
        assert_ne!(revision, info.sidecar_revision);
        std::fs::write(root.path().join("Show/season02-poster.webp"), b"preferred").unwrap();
        assert_eq!(
            find_season_artwork(&Folders::default(), root.path(), &media)[0].path,
            "Show/season02-poster.webp"
        );
        assert!(
            find_season_artwork(&Folders::default(), root.path(), &dir.join("Show - 12.mkv"))
                .is_empty()
        );
        assert_eq!(std::fs::read(&media).unwrap(), b"unchanged media");
    }

    #[test]
    fn oshash_of_zeros_is_the_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zeros.bin");
        std::fs::write(&path, vec![0u8; 128 * 1024]).unwrap();
        let (_, _, oshash) = identity_hashes(&path, 128 * 1024).unwrap();
        assert_eq!(oshash, 128 * 1024);
    }

    #[test]
    fn identity_tracks_content_not_name() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        std::fs::write(&a, b"same content, different name").unwrap();
        std::fs::write(&b, b"same content, different name").unwrap();
        let ha = identity_hashes(&a, 28).unwrap();
        let hb = identity_hashes(&b, 28).unwrap();
        assert_eq!(ha, hb);

        std::fs::write(&b, b"other content, different name").unwrap();
        let hb2 = identity_hashes(&b, 29).unwrap();
        assert_ne!(ha, hb2);
    }

    #[tokio::test]
    async fn failed_music_mapper_refresh_keeps_the_playable_source_retryable() {
        let state = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Unprobeable.flac");
        std::fs::write(&path, b"not really a flac file").unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let size = metadata.len();
        let mtime_unix = metadata
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let (head_xxh3, tail_xxh3, oshash) = identity_hashes(&path, size).unwrap();
        let cfg = CollectionConfig {
            name: "music".into(),
            media_type: "music".into(),
            roots: vec![root.path().into()],
        };
        let catalog = crate::catalog::Catalog::open(state.path(), std::slice::from_ref(&cfg))
            .await
            .unwrap();
        let generation = catalog.begin_scan("music").await.unwrap();
        let source = kahawai_proto::v1::SourcePath {
            root_token: kahawai_core::media::root_token(root.path()),
            path_rel: "Unprobeable.flac".into(),
        };
        let original_version = catalog
            .upsert_file(
                "music",
                &FileRecord {
                    source: Some(source.clone()),
                    size,
                    mtime_unix,
                    head_xxh3,
                    tail_xxh3,
                    oshash,
                    streams_json: serde_json::to_string(&kahawai_core::media::MediaInfo::default())
                        .unwrap(),
                },
                generation,
            )
            .await
            .unwrap()
            .unwrap();
        catalog
            .finish_scan("music", generation, &Default::default())
            .await
            .unwrap();

        let scheduler =
            crate::scheduler::Scheduler::new(std::slice::from_ref(&cfg), &Default::default())
                .unwrap();
        let permit = scheduler
            .acquire(
                crate::scheduler::Priority::CatalogFreshness,
                scheduler.resources([source.root_token.as_str()], false),
                None,
                "music tag refresh test",
            )
            .await
            .unwrap();
        let current = scan_local_collection(
            cfg,
            catalog.clone(),
            ScanCounters::new(),
            Default::default(),
            false,
            permit,
        )
        .await
        .unwrap();

        assert_eq!(
            current, original_version,
            "failure published no replacement"
        );
        let known = catalog.known_files("music").await.unwrap();
        let kept = &known[&(source.root_token, source.path_rel)];
        assert_eq!(kept.music_tag_generation, 0, "the next scan must retry");
        assert_eq!(
            kept.streams_json,
            serde_json::to_string(&kahawai_core::media::MediaInfo::default()).unwrap()
        );
    }

    /// One flat folder is read once for all the media in it, and sharing the
    /// listing changes nothing about what each file is matched with.
    #[test]
    fn a_shared_folder_is_read_once_with_the_same_answers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media: Vec<_> = (0..20)
            .map(|n| root.join(format!("Film {n}.mkv")))
            .collect();
        for path in &media {
            std::fs::write(path, b"x").unwrap();
        }
        std::fs::write(root.join("Film 3.en.srt"), b"x").unwrap();
        std::fs::write(root.join("Film 3.jpg"), b"x").unwrap();
        // Preferred by name, but a directory is not a cover.
        std::fs::create_dir(root.join("cover.jpg")).unwrap();
        std::fs::write(root.join("Folder.PNG"), b"x").unwrap();
        std::fs::write(root.join("poster.jpg"), b"x").unwrap();
        std::fs::write(root.join("fanart.webp"), b"x").unwrap();

        let shared = Folders::default();
        for path in &media {
            let (mut together, mut alone) = <(
                kahawai_core::media::MediaInfo,
                kahawai_core::media::MediaInfo,
            )>::default();
            refresh_sidecars(&shared, root, path, &mut together);
            refresh_sidecars(&Folders::default(), root, path, &mut alone);
            assert_eq!(together, alone);
            assert_eq!(together.artwork.as_deref(), Some("Folder.PNG"));
            assert_eq!(together.artwork_images["backdrop"], "fanart.webp");
            assert_eq!(
                together.external_subtitles.len(),
                usize::from(path.ends_with("Film 3.mkv"))
            );
        }
        assert_eq!(shared.0.borrow().len(), 1, "one folder, one listing");

        // An answer is as old as its listing, so a new batch sees the change.
        std::fs::remove_file(root.join("Folder.PNG")).unwrap();
        assert_eq!(
            find_artwork(&Folders::default(), root, &media[0]).as_deref(),
            Some("poster.jpg")
        );
    }

    #[test]
    fn sidecars_matched_by_stem() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("m")).unwrap();
        for f in [
            "m/Heat (1995).mkv",
            "m/Heat (1995).srt",
            "m/Heat (1995).en.srt",
            "m/Heat (1995).nl.forced.ass",
            "m/Heat (1995).en.sdh.srt",
            "m/Heat (1995).hi.srt",
            "m/Heat (1995).forced.srt",
            "m/Heat (1995).vtt",
            "m/Heat (1995) extras.srt", // no dot boundary → not a sidecar
            "m/Other.srt",
        ] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        let subs = find_sidecars(&Folders::default(), root, &root.join("m/Heat (1995).mkv"));
        let got: Vec<(&str, &str, Option<&str>, bool, bool)> = subs
            .iter()
            .map(|s| {
                (
                    s.path_rel.as_str(),
                    s.format.as_str(),
                    s.language.as_deref(),
                    s.variant.forced,
                    s.variant.hearing_impaired,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("m/Heat (1995).en.sdh.srt", "srt", Some("en"), false, true),
                ("m/Heat (1995).en.srt", "srt", Some("en"), false, false),
                // A leading kind word is not a language...
                ("m/Heat (1995).forced.srt", "srt", None, true, false),
                // ...but a leading "hi" is Hindi.
                ("m/Heat (1995).hi.srt", "srt", Some("hi"), false, false),
                (
                    "m/Heat (1995).nl.forced.ass",
                    "ass",
                    Some("nl"),
                    true,
                    false
                ),
                ("m/Heat (1995).srt", "srt", None, false, false),
                ("m/Heat (1995).vtt", "vtt", None, false, false),
            ]
        );
    }

    /// Header flags and names land on discovery's streams by position, a
    /// name's words add to the flags, and a count mismatch applies nothing.
    #[test]
    fn declared_subtitle_flags_apply_by_position() {
        use kahawai_core::media::SubtitleStream;
        use kahawai_media::subindex::DeclaredSubtitle;
        let stream = |title: Option<&str>| SubtitleStream {
            format: "pgs".into(),
            language: Some("eng".into()),
            title: title.map(Into::into),
            ..Default::default()
        };
        let declared = [
            DeclaredSubtitle {
                forced: true,
                ..Default::default()
            },
            DeclaredSubtitle::default(),
            DeclaredSubtitle {
                name: Some("English [SDH]".into()),
                ..Default::default()
            },
        ];
        let mut streams = vec![stream(None), stream(Some("SDH")), stream(None)];
        apply_declared_subtitles(Path::new("x.mkv"), &mut streams, &declared);
        let flags: Vec<(bool, bool)> = streams
            .iter()
            .map(|s| (s.variant.forced, s.variant.hearing_impaired))
            .collect();
        assert_eq!(flags, [(true, false), (false, true), (false, true)]);
        assert_eq!(streams[2].title.as_deref(), Some("English [SDH]"));

        let mut short = vec![stream(None)];
        apply_declared_subtitles(Path::new("x.mkv"), &mut short, &declared);
        assert_eq!(short, [stream(None)]);
    }

    /// Black Doves S01E04 as discovery described it: matroskademux maps no
    /// S_TEXT/WEBVTT, so every subtitle came back "unknown" and without a
    /// language. The header names the codec and the language; it only ever
    /// fills gaps, and leaves an unknown codec it cannot name unknown.
    #[test]
    fn header_names_webvtt_tracks_discovery_could_not() {
        use kahawai_core::media::SubtitleStream;
        use kahawai_media::subindex::DeclaredSubtitle;
        let unknown = SubtitleStream {
            format: "unknown".into(),
            ..Default::default()
        };
        let srt = SubtitleStream {
            format: "text".into(),
            language: Some("nl".into()),
            ..Default::default()
        };
        let declared = |codec: &str, language: &str| DeclaredSubtitle {
            codec_id: codec.into(),
            language: Some(language.into()),
            ..Default::default()
        };
        let mut streams = vec![unknown.clone(), unknown.clone(), unknown.clone(), srt];
        apply_declared_subtitles(
            Path::new("x.mkv"),
            &mut streams,
            &[
                declared("S_TEXT/WEBVTT", "en"),
                declared("S_TEXT/WEBVTT", "pt-BR"),
                declared("S_DVBSUB", "de"),
                declared("S_TEXT/UTF8", "en"),
            ],
        );
        let got: Vec<(&str, Option<&str>)> = streams
            .iter()
            .map(|s| (s.format.as_str(), s.language.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("webvtt", Some("en")),
                ("webvtt", Some("pt-BR")),
                ("unknown", Some("de")),
                ("text", Some("nl")),
            ]
        );
    }

    #[tokio::test]
    async fn equal_relative_names_under_two_roots_scan_as_exact_sources() {
        if !kahawai_media::testutil::require_elements(&["x264enc", "flacenc"]) {
            return;
        }
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let path = a.path().join("same.mkv");
        kahawai_media::testutil::render_h264_flac_mkv(&path);
        std::fs::copy(&path, b.path().join("same.mkv")).unwrap();
        let a_token = kahawai_core::media::root_token(a.path());
        let b_token = kahawai_core::media::root_token(b.path());
        let cfg = CollectionConfig {
            name: "movies".into(),
            media_type: "movies".into(),
            // Deliberately reversed relative to token ordering: list order has
            // no place in the records emitted by the scanner.
            roots: vec![b.path().into(), a.path().into()],
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let (manifest_tx, manifest_rx) = tokio::sync::mpsc::channel(1);
        manifest_tx
            .send(kahawai_proto::v1::Manifest {
                collection_id: "movies".into(),
                entries: Vec::new(),
                done: true,
                in_sync: false,
                sidecars_compared: true,
                root_adoption: false,
            })
            .await
            .unwrap();
        drop(manifest_tx);

        let admission = scan_admission(&cfg);
        assert_eq!(
            scan_collection(
                cfg,
                tx,
                manifest_rx,
                Default::default(),
                false,
                1,
                admission,
            )
            .await
            .unwrap(),
            ScanOutcome::Completed
        );
        let mut sources = Vec::new();
        while let Ok(message) = rx.try_recv() {
            if let host_to_hub::Msg::FileUpsert(upsert) = message.msg.unwrap() {
                sources.extend(upsert.files.into_iter().map(|file| {
                    let source = file.source.unwrap();
                    (source.root_token, source.path_rel)
                }));
            }
        }
        sources.sort();
        let mut expected = vec![
            (a_token, "same.mkv".to_string()),
            (b_token, "same.mkv".to_string()),
        ];
        expected.sort();
        assert_eq!(sources, expected);
    }

    #[tokio::test]
    async fn an_unavailable_root_preserves_its_manifest_and_other_roots_continue() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let available = dir.path().join("available");
        std::fs::create_dir(&available).unwrap();
        let missing_token = kahawai_core::media::root_token(&missing);
        let cfg = CollectionConfig {
            name: "movies".into(),
            media_type: "movies".into(),
            roots: vec![missing, available],
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let (manifest_tx, manifest_rx) = tokio::sync::mpsc::channel(1);
        manifest_tx
            .send(kahawai_proto::v1::Manifest {
                collection_id: "movies".into(),
                entries: vec![kahawai_proto::v1::FileStat {
                    source: Some(kahawai_proto::v1::SourcePath {
                        root_token: missing_token.clone(),
                        path_rel: "kept.mkv".into(),
                    }),
                    size: 10,
                    mtime_unix: 1,
                    sidecars: String::new(),
                }],
                done: true,
                in_sync: false,
                sidecars_compared: true,
                root_adoption: false,
            })
            .await
            .unwrap();
        drop(manifest_tx);

        let admission = scan_admission(&cfg);
        assert_eq!(
            scan_collection(
                cfg,
                tx,
                manifest_rx,
                Default::default(),
                false,
                9,
                admission,
            )
            .await
            .unwrap(),
            ScanOutcome::Completed
        );
        let mut unavailable = false;
        let mut preserved = false;
        let mut complete = false;
        while let Ok(message) = rx.try_recv() {
            match message.msg.unwrap() {
                host_to_hub::Msg::FileError(error) => {
                    let source = error.source.unwrap();
                    unavailable = source.root_token == missing_token
                        && source.path_rel.is_empty()
                        && error.error.contains("root unavailable");
                }
                host_to_hub::Msg::FilesSeen(seen) => {
                    preserved = seen.sources.iter().any(|source| {
                        source.root_token == missing_token && source.path_rel == "kept.mkv"
                    });
                }
                host_to_hub::Msg::ScanProgress(progress) if progress.complete => {
                    complete = progress.sync_version == 9;
                }
                _ => {}
            }
        }
        assert!(unavailable, "the exact unavailable root must be reported");
        assert!(
            preserved,
            "its old catalogue rows must survive reconciliation"
        );
        assert!(complete, "the collection scan must continue and finish");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_aborted_scan_keeps_its_permit_until_blocking_work_exits() {
        let scheduler = crate::scheduler::Scheduler::new(&[], &Default::default()).unwrap();
        let permit = scheduler
            .acquire(
                crate::scheduler::Priority::CatalogFreshness,
                scheduler.resources(["missing"], false),
                None,
                "blocking scan",
            )
            .await
            .unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task_guard = permit.clone();
        let task = tokio::spawn(async move {
            scan_blocking(&task_guard, move |_permit| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            })
            .await
        });
        drop(permit);
        started_rx.await.unwrap();
        task.abort();
        let scheduler2 = scheduler.clone();
        let waiter = tokio::spawn(async move {
            scheduler2
                .acquire(
                    crate::scheduler::Priority::CatalogFreshness,
                    scheduler2.resources(["missing"], false),
                    None,
                    "following scan",
                )
                .await
        });
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "abort released a live blocking permit"
        );

        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("blocking scan work did not release its permit")
            .unwrap()
            .unwrap();
    }

    #[test]
    fn walk_filters_and_sorts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("b.mkv"), b"x").unwrap();
        std::fs::write(dir.path().join("sub/a.mp4"), b"x").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        std::fs::write(dir.path().join("cover.jpg"), b"x").unwrap();
        let files = walk(dir.path(), false).unwrap();
        let names: Vec<_> = files
            .iter()
            .map(|(r, p)| p.strip_prefix(r).unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["b.mkv", "sub/a.mp4"]);
    }
}
