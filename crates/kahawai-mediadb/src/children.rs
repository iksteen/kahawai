//! Child identities name native positions under an immutable library identity.
//! They are derived, never allocated or persisted. Sources determine visibility;
//! provider descriptions cannot manufacture children. Numbering corrections move
//! sources between keys; metadata edits and list order never change a key.
//! Absolute and seasonal episodes, and unknown/explicit disc numbers, remain
//! distinct. Unnumbered tracks use a physical-entry discriminator.
//! Queries merge compact coverage intervals before counting/paging, so a combined
//! file cannot allocate an unbounded list. Reads never repair or write the database.
use crate::*;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sqlx::Connection;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChildPosition {
    Episode { season: Option<u32>, episode: u32 },
    Track { disc: Option<u32>, track: u32 },
    UnnumberedTrack { disc: Option<u32>, entry_id: String },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildId {
    pub parent: String,
    pub position: ChildPosition,
}
impl ChildId {
    pub fn encode(&self) -> String {
        let opt = |n: Option<u32>| n.map_or("u".into(), |n| n.to_string());
        let suffix = match &self.position {
            ChildPosition::Episode { season, episode } => format!("e:{}:{episode}", opt(*season)),
            ChildPosition::Track { disc, track } => format!("t:{}:{track}", opt(*disc)),
            ChildPosition::UnnumberedTrack { disc, entry_id } => {
                format!("u:{}:{entry_id}", opt(*disc))
            }
        };
        format!("child1:{}:{suffix}", self.parent)
    }
    pub fn parse(value: &str) -> Result<Self> {
        let p: Vec<_> = value.split(':').collect();
        ensure!(p.len() >= 4 && p[0] == "child1", "invalid child ID");
        ensure!(ulid::Ulid::from_string(p[1]).is_ok(), "invalid parent ID");
        let opt =
            |s: &str| -> Result<Option<u32>> { Ok(if s == "u" { None } else { Some(s.parse()?) }) };
        let position = match p.as_slice() {
            [_, _, "e", season, episode] => ChildPosition::Episode {
                season: opt(season)?,
                episode: episode.parse()?,
            },
            [_, _, "t", disc, track] => {
                let disc = opt(disc)?;
                let track = track.parse()?;
                ensure!(disc != Some(0) && track > 0, "invalid track position");
                ChildPosition::Track { disc, track }
            }
            [_, _, "u", disc, entry] => {
                let disc = opt(disc)?;
                ensure!(disc != Some(0), "invalid disc");
                ensure!(ulid::Ulid::from_string(entry).is_ok(), "invalid entry ID");
                ChildPosition::UnnumberedTrack {
                    disc,
                    entry_id: (*entry).into(),
                }
            }
            _ => anyhow::bail!("invalid child ID"),
        };
        let result = Self {
            parent: p[1].into(),
            position,
        };
        ensure!(result.encode() == value, "noncanonical child ID");
        Ok(result)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct LibraryChild {
    pub id: String,
    pub parent_id: String,
    pub position: ChildPosition,
    pub title: String,
    pub artist: Option<String>,
    pub metadata: ResolvedDescription,
    pub representative_id: String,
    pub source_count: usize,
}
#[derive(Debug, Clone)]
pub struct LibraryChildDetail {
    pub child: LibraryChild,
    pub parent: LibraryItem,
    pub renditions: Vec<MediaEntry>,
}
#[derive(Debug, Clone, Default)]
pub struct ChildFilter {
    /// None is all numbering groups; Some(None) is absolute numbering.
    pub season: Option<Option<u32>>,
    pub disc: Option<Option<u32>>,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ChildGroup {
    pub kind: String,
    pub number: Option<u32>,
    pub total: u64,
    #[serde(default)]
    pub metadata: Option<ResolvedDescription>,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct LibraryChildren {
    pub children: Vec<LibraryChild>,
    pub total: u64,
    pub groups: Vec<ChildGroup>,
    pub offset: u64,
    pub limit: u32,
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Episode(Option<u32>),
    Track(Option<u32>),
    Unnumbered(Option<u32>),
}
struct Copy {
    id: String,
    entries: Vec<MediaEntry>,
    children: Option<crate::metadata::ChildCatalogue>,
    artwork: Vec<crate::season_artwork::SeasonEvidence>,
}
pub(crate) struct Snapshot {
    parent: LibraryItem,
    copies: Vec<Copy>,
    ranges: BTreeMap<Group, Vec<(u32, u32)>>,
    unnumbered: BTreeMap<Option<u32>, Vec<String>>,
}
impl Snapshot {
    fn season_artwork(&self, season: Option<u32>) -> Option<ResolvedSeasonArtwork> {
        let copies: Vec<_> = self
            .copies
            .iter()
            .filter_map(|copy| {
                let groups: std::collections::BTreeSet<_> = copy
                    .entries
                    .iter()
                    .flat_map(|e| match &e.data.kind {
                        EntryKind::Episode { episodes } => {
                            episodes.iter().map(|s| s.season).collect::<Vec<_>>()
                        }
                        _ => vec![],
                    })
                    .collect();
                groups.contains(&season).then_some((
                    copy.id.as_str(),
                    groups.len() == 1,
                    copy.artwork.as_slice(),
                ))
            })
            .collect();
        crate::season_artwork::resolve(&copies, season)
    }
    pub(crate) fn parent(&self) -> &LibraryItem {
        &self.parent
    }
    pub(crate) fn into_parent(self) -> LibraryItem {
        self.parent
    }
    pub(crate) fn track_positions(&self) -> Vec<ChildPosition> {
        let mut out = Vec::new();
        for (group, intervals) in &self.ranges {
            match group {
                Group::Episode(_) => {}
                Group::Track(disc) => {
                    for track in intervals.iter().flat_map(|&(a, b)| a..=b) {
                        out.push(ChildPosition::Track { disc: *disc, track });
                    }
                }
                Group::Unnumbered(disc) => {
                    for entry_id in &self.unnumbered[disc] {
                        out.push(ChildPosition::UnnumberedTrack {
                            disc: *disc,
                            entry_id: entry_id.clone(),
                        });
                    }
                }
            }
        }
        out
    }
    pub(crate) async fn read(
        c: &mut sqlx::SqliteConnection,
        library: &str,
        parent: &str,
    ) -> Result<Self> {
        Self::read_with_catalogues(c, library, parent, true).await
    }
    async fn read_groups(
        c: &mut sqlx::SqliteConnection,
        library: &str,
        parent: &str,
    ) -> Result<Self> {
        Self::read_with_catalogues(c, library, parent, false).await
    }
    async fn read_with_catalogues(
        c: &mut sqlx::SqliteConnection,
        library: &str,
        parent: &str,
        descriptions: bool,
    ) -> Result<Self> {
        let parent = crate::library::read_item(c, library, parent).await?;
        let mut copies = Vec::new();
        let mut ranges: BTreeMap<Group, Vec<(u32, u32)>> = BTreeMap::new();
        let mut unnumbered: BTreeMap<Option<u32>, Vec<String>> = BTreeMap::new();
        for id in &parent.copy_ids {
            let entries = crate::occurrence::read_entries(c, id).await?;
            for entry in &entries {
                match &entry.data.kind {
                    EntryKind::Movie => {}
                    EntryKind::Episode { episodes } => {
                        for span in episodes {
                            ranges
                                .entry(Group::Episode(span.season))
                                .or_default()
                                .push((span.episode, span.episode_end.unwrap_or(span.episode)));
                        }
                    }
                    EntryKind::Track {
                        disc,
                        track: Some(track),
                    } => {
                        ranges
                            .entry(Group::Track(*disc))
                            .or_default()
                            .push((*track, *track));
                    }
                    EntryKind::Track { disc, track: None } => {
                        unnumbered.entry(*disc).or_default().push(entry.id.clone())
                    }
                }
            }
            copies.push(Copy {
                id: id.clone(),
                entries,
                children: if descriptions {
                    crate::metadata::resolve_children(c, id).await?
                } else {
                    None
                },
                artwork: crate::season_artwork::evidence(c, id).await?,
            });
        }
        for intervals in ranges.values_mut() {
            intervals.sort_unstable();
            let mut merged: Vec<(u32, u32)> = Vec::new();
            for &(start, end) in intervals.iter() {
                if let Some(last) = merged.last_mut()
                    && u64::from(start) <= u64::from(last.1) + 1
                {
                    last.1 = last.1.max(end);
                } else {
                    merged.push((start, end));
                }
            }
            *intervals = merged;
        }
        for (disc, entries) in &mut unnumbered {
            entries.sort();
            ranges.insert(Group::Unnumbered(*disc), vec![]);
        }
        Ok(Self {
            parent,
            copies,
            ranges,
            unnumbered,
        })
    }
    fn count(&self, group: &Group) -> u64 {
        match group {
            Group::Unnumbered(disc) => self.unnumbered[disc].len() as u64,
            _ => self.ranges[group]
                .iter()
                .map(|&(a, b)| u64::from(b) - u64::from(a) + 1)
                .sum(),
        }
    }
    fn groups(&self) -> Vec<ChildGroup> {
        let mut groups: Vec<ChildGroup> = Vec::new();
        for group in self.ranges.keys() {
            let (kind, number) = match group {
                Group::Episode(season) => ("episode", *season),
                Group::Track(disc) | Group::Unnumbered(disc) => ("track", *disc),
            };
            let count = self.count(group);
            if let Some(existing) = groups
                .iter_mut()
                .find(|g| g.kind == kind && g.number == number)
            {
                existing.total += count;
            } else {
                groups.push(ChildGroup {
                    kind: kind.into(),
                    number,
                    total: count,
                    metadata: if kind == "episode" {
                        self.season_artwork(number).map(|a| a.metadata)
                    } else {
                        None
                    },
                });
            }
        }
        groups
    }
    fn contains(entry: &MediaEntry, position: &ChildPosition) -> bool {
        match (&entry.data.kind, position) {
            (EntryKind::Episode { episodes }, ChildPosition::Episode { season, episode }) => {
                episodes.iter().any(|s| {
                    s.season == *season
                        && s.episode <= *episode
                        && *episode <= s.episode_end.unwrap_or(s.episode)
                })
            }
            (
                EntryKind::Track {
                    disc,
                    track: Some(track),
                },
                ChildPosition::Track { disc: d, track: t },
            ) => disc == d && track == t,
            (
                EntryKind::Track { disc, track: None },
                ChildPosition::UnnumberedTrack { disc: d, entry_id },
            ) => disc == d && entry.id == *entry_id,
            _ => false,
        }
    }
    pub(crate) fn resolve(
        &self,
        position: ChildPosition,
    ) -> Result<(LibraryChild, Vec<MediaEntry>)> {
        let mut renditions = Vec::new();
        let mut representative = None;
        for copy in &self.copies {
            for entry in &copy.entries {
                if Self::contains(entry, &position) {
                    representative.get_or_insert((copy, entry));
                    renditions.push(entry.clone());
                }
            }
        }
        let (copy, entry) = representative.ok_or(crate::NotFound)?;
        let descriptions = copy
            .children
            .as_ref()
            .map(|catalogue| catalogue.children.as_slice())
            .unwrap_or_default();
        let matches: Vec<_> = descriptions
            .iter()
            .filter(|d| match &position {
                ChildPosition::Episode {
                    season: Some(s),
                    episode,
                } => d.position.season == Some(*s) && d.position.episode == Some(*episode),
                ChildPosition::Episode {
                    season: None,
                    episode,
                } => {
                    d.position.absolute == Some(*episode)
                        || (d.position.season.is_none() && d.position.episode == Some(*episode))
                }
                ChildPosition::Track { disc, track } => {
                    d.position.track == Some(*track) && (disc.is_none() || d.position.disc == *disc)
                }
                ChildPosition::UnnumberedTrack { .. } => false,
            })
            .collect();
        let matched = (matches.len() == 1).then(|| matches[0]);
        let fallback_title = if let ChildPosition::Episode { episode, .. } = &position
            && let EntryKind::Episode { episodes } = &entry.data.kind
            && (episodes.len() > 1
                || episodes
                    .iter()
                    .any(|s| s.episode_end.is_some_and(|end| end != s.episode)))
        {
            format!("Episode {episode}")
        } else {
            entry.data.title.clone()
        };
        let title = matched
            .map(|d| d.title.as_str())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(&fallback_title)
            .to_owned();
        let description = matched.map(|d| d.description.clone()).unwrap_or_default();
        let mut provenance = BTreeMap::from([("title".into(), "detected".into())]);
        if let Some(source) =
            matched.and_then(|_| copy.children.as_ref().map(|catalogue| &catalogue.record_id))
        {
            for (field, supplied) in [
                ("title", matched.is_some_and(|d| !d.title.trim().is_empty())),
                ("overview", description.overview.is_some()),
                ("rating", description.rating.is_some()),
                ("release_date", description.release_date.is_some()),
                ("artwork", description.artwork.is_some()),
                ("logo", description.logo.is_some()),
                ("banner", description.banner.is_some()),
                ("backdrop", description.backdrop.is_some()),
                ("original_title", description.original_title.is_some()),
                ("original_language", description.original_language.is_some()),
                ("genres", description.genres.is_some()),
                ("cast", description.cast.is_some()),
            ] {
                if supplied {
                    provenance.insert(field.into(), source.clone());
                }
            }
        }
        // Child cards can show the parent's poster/title too. Preserve those
        // credits and add the provider that supplies this child's own fields.
        let mut providers = self.parent.metadata.providers.clone();
        if let Some(catalogue) = copy.children.as_ref().filter(|_| matched.is_some()) {
            providers.insert(catalogue.record_id.clone(), catalogue.provider.clone());
        }
        Ok((
            LibraryChild {
                id: ChildId {
                    parent: self.parent.id.clone(),
                    position: position.clone(),
                }
                .encode(),
                parent_id: self.parent.id.clone(),
                position,
                title,
                artist: entry
                    .data
                    .artist
                    .clone()
                    .or_else(|| self.parent.artist.clone()),
                metadata: ResolvedDescription {
                    description,
                    provenance,
                    providers,
                },
                representative_id: copy.id.clone(),
                source_count: renditions.len(),
            },
            renditions,
        ))
    }
}
/// A `files` row joined to its root's token, as a member of `item`.
pub(crate) fn file_info(r: &sqlx::sqlite::SqliteRow, item: &str) -> Result<FileInfo> {
    use sqlx::Row;
    Ok(FileInfo {
        id: r.get("id"),
        root_id: r.get("root_id"),
        root_token: r.get("token"),
        path: r.get("path"),
        size: r.get::<Option<i64>, _>("size").map(|v| v as u64),
        mtime: r.get("mtime"),
        head_hash: crate::catalogue::hash(r.get("head_hash"))?,
        tail_hash: crate::catalogue::hash(r.get("tail_hash"))?,
        oshash: crate::catalogue::hash(r.get("oshash"))?,
        media: r
            .get::<Option<&str>, _>("media_json")
            .map(serde_json::from_str)
            .transpose()?,
        item_id: Some(item.into()),
        mapping_error: r.get("mapping_error"),
    })
}
/// A rendition and its exact physical addresses, read with membership and child
/// coverage in one transaction. The hub owns connection/codec decisions.
#[derive(Debug, Clone)]
pub struct PlaybackRendition {
    pub entry: MediaEntry,
    pub mediahost_id: String,
    pub collection_id: String,
    pub files: Vec<FileInfo>,
    pub downloaded_subtitles: Vec<DownloadedSubtitle>,
    /// Source-owned observations captured in the same read transaction as files.
    pub segment_facts: BTreeMap<String, kahawai_proto::v1::SegmentDetectionResult>,
}
#[derive(Debug, Clone)]
pub struct PlaybackItem {
    pub parent_id: String,
    pub track: bool,
    pub renditions: Vec<PlaybackRendition>,
}
impl Store {
    pub async fn library_season_artwork(
        &self,
        library: &str,
        parent: &str,
        season: Option<u32>,
    ) -> Result<Option<ResolvedSeasonArtwork>> {
        let mut c = self.db.read_pool().acquire().await?;
        let mut tx = c.begin().await?;
        let snapshot = Snapshot::read_groups(&mut tx, library, parent).await?;
        ensure!(
            snapshot.ranges.contains_key(&Group::Episode(season)),
            crate::NotFound
        );
        let cover = snapshot.season_artwork(season);
        tx.commit().await?;
        Ok(cover)
    }
    pub async fn playback_item(&self, library: &str, item: &str) -> Result<PlaybackItem> {
        use sqlx::Row;
        let mut tx = self.db.read_pool().begin().await?;
        let (parent_id, track, entries) = if item.starts_with("child1:") {
            let key = ChildId::parse(item)?;
            let snapshot = Snapshot::read(&mut tx, library, &key.parent).await?;
            let (child, entries) = snapshot.resolve(key.position)?;
            (
                key.parent,
                !matches!(child.position, ChildPosition::Episode { .. }),
                entries,
            )
        } else {
            let parent = crate::library::read_item(&mut tx, library, item).await?;
            let mut entries = Vec::new();
            if parent.kind == LibraryItemKind::Movie {
                for copy in parent.copy_ids {
                    entries.extend(crate::occurrence::read_entries(&mut tx, &copy).await?);
                }
            }
            (item.to_owned(), false, entries)
        };
        let mut renditions = Vec::new();
        for entry in entries {
            let (mediahost_id, collection_id): (String, String) = sqlx::query_as(
                "SELECT c.mediahost_id,c.remote_id FROM collection_items i JOIN collections c ON c.id=i.collection_id WHERE i.id=?")
                .bind(&entry.item_id).fetch_one(&mut *tx).await?;
            let rows = sqlx::query("SELECT f.*,r.token FROM media_parts p JOIN files f ON f.id=p.file_id JOIN collection_roots r ON r.id=f.root_id WHERE p.entry_id=? ORDER BY p.ordinal")
                .bind(&entry.id).fetch_all(&mut *tx).await?;
            let mut files = rows
                .iter()
                .map(|r| file_info(r, &entry.item_id))
                .collect::<Result<Vec<_>>>()?;
            let mut segment_facts = BTreeMap::new();
            for file in &mut files {
                let Some(info) = &mut file.media else {
                    continue;
                };
                let facts = sqlx::query("SELECT kind,payload FROM source_facts WHERE file_id=?")
                    .bind(&file.id)
                    .fetch_all(&mut *tx)
                    .await?;
                for row in facts {
                    match SourceFact::decode(row.get("kind"), row.get("payload"))? {
                        SourceFact::Segments(fact) => {
                            segment_facts.insert(file.id.clone(), fact);
                        }
                        SourceFact::Attachments(fact) => {
                            info.attachments = Some(serde_json::from_str(&fact.attachments_json)?);
                            if let Some(chapters) = fact.chapters_json {
                                info.chapters = Some(serde_json::from_str(&chapters)?);
                            }
                        }
                        SourceFact::Keyframe(fact) => {
                            for video in &mut info.video {
                                video.max_keyframe_interval_ms = fact.max_keyframe_interval_ms;
                            }
                        }
                        SourceFact::Geometry(fact) if fact.error.is_empty() => {
                            let geometry: Vec<kahawai_core::media::VideoGeometry> =
                                serde_json::from_str(&fact.geometry_json)?;
                            if geometry.len() == info.video.len() {
                                for (video, geometry) in info.video.iter_mut().zip(geometry) {
                                    video.pixel_aspect_ratio = Some(geometry.pixel_aspect_ratio);
                                    video.orientation = Some(geometry.orientation);
                                    video.display_width = Some(geometry.display_width);
                                    video.display_height = Some(geometry.display_height);
                                }
                                info.video_geometry_probed = true;
                                info.video_geometry_error = None;
                            }
                        }
                        _ => {}
                    }
                }
            }
            let downloaded_subtitles =
                crate::subtitles::read_downloaded(&mut tx, &entry.id, &files).await?;
            renditions.push(PlaybackRendition {
                downloaded_subtitles,
                segment_facts,
                entry,
                mediahost_id,
                collection_id,
                files,
            });
        }
        tx.commit().await?;
        Ok(PlaybackItem {
            parent_id,
            track,
            renditions,
        })
    }
}
impl Store {
    pub async fn library_child(&self, library: &str, child: &str) -> Result<LibraryChildDetail> {
        let key = ChildId::parse(child)?;
        let mut c = self.db.read_pool().acquire().await?;
        let mut tx = c.begin().await?;
        let snapshot = Snapshot::read(&mut tx, library, &key.parent).await?;
        let (child, renditions) = snapshot.resolve(key.position)?;
        let result = LibraryChildDetail {
            child,
            parent: snapshot.parent,
            renditions,
        };
        tx.commit().await?;
        Ok(result)
    }
    /// Find the next physical episode without expanding coverage intervals.
    /// The caller supplies its sequence anchor and already-finished positions;
    /// user history itself remains outside mediadb.
    pub async fn next_episode(
        &self,
        library: &str,
        parent: &str,
        after: (Option<u32>, u32),
        finished: &std::collections::BTreeSet<(Option<u32>, u32)>,
    ) -> Result<Option<LibraryChildDetail>> {
        let mut c = self.db.read_pool().acquire().await?;
        let mut tx = c.begin().await?;
        let snapshot = Snapshot::read(&mut tx, library, parent).await?;
        let mut position = None;
        'groups: for (group, intervals) in &snapshot.ranges {
            let Group::Episode(season) = group else {
                continue;
            };
            if *season < after.0 {
                continue;
            }
            for &(start, end) in intervals {
                let mut n = u64::from(start);
                if *season == after.0 {
                    n = n.max(u64::from(after.1) + 1);
                }
                while n <= u64::from(end) {
                    if !finished.contains(&(*season, n as u32)) {
                        position = Some(ChildPosition::Episode {
                            season: *season,
                            episode: n as u32,
                        });
                        break 'groups;
                    }
                    n += 1;
                }
            }
        }
        let result = if let Some(position) = position {
            let (child, renditions) = snapshot.resolve(position)?;
            Some(LibraryChildDetail {
                child,
                parent: snapshot.parent,
                renditions,
            })
        } else {
            None
        };
        tx.commit().await?;
        Ok(result)
    }
    /// Validate child membership together, against one physical-source snapshot.
    pub async fn existing_children(
        &self,
        library: &str,
        parent: &str,
        ids: &[String],
    ) -> Result<Vec<ChildId>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut c = self.db.read_pool().acquire().await?;
        let mut tx = c.begin().await?;
        let snapshot = Snapshot::read_groups(&mut tx, library, parent).await?;
        let found = ids
            .iter()
            .filter_map(|id| ChildId::parse(id).ok())
            .filter(|id| {
                id.parent == parent
                    && snapshot.copies.iter().any(|copy| {
                        copy.entries
                            .iter()
                            .any(|entry| Snapshot::contains(entry, &id.position))
                    })
            })
            .collect();
        tx.commit().await?;
        Ok(found)
    }
    /// The series, of those asked about, whose every episode is in `played`.
    ///
    /// Judged against the copies this library holds now, so an episode that
    /// arrives makes its series unfinished again and one that leaves is no
    /// longer waited for. Specials (season 0) are not waited for either, as Up
    /// next never goes back for them, unless the series holds nothing else.
    ///
    /// The caller names only series somebody has watched something of; the rest
    /// of a page costs nothing here. Each span is looked up in `played` rather
    /// than expanded, so its length is no cost, and copies may overlap.
    pub async fn finished_series(
        &self,
        library: &str,
        played: &BTreeMap<String, BTreeSet<(Option<u32>, u32)>>,
    ) -> Result<BTreeSet<String>> {
        if played.is_empty() {
            return Ok(BTreeSet::new());
        }
        // One row per series rather than one per episode, which is what a page
        // of long series would otherwise spend most of its time handing over.
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT i.library_item_id,json_group_array(json_array(s.season,s.episode,s.episode_end))
            FROM collection_items i
            JOIN library_collections lc ON lc.collection_id=i.collection_id
            JOIN media_entries e ON e.item_id=i.id
            JOIN media_entry_episodes s ON s.entry_id=e.id
            WHERE lc.library_id=? AND i.library_item_id IN (SELECT value FROM json_each(?))
            GROUP BY i.library_item_id",
        )
        .bind(library)
        .bind(serde_json::to_string(&played.keys().collect::<Vec<_>>())?)
        .fetch_all(self.db.read_pool())
        .await?;
        let mut finished = BTreeSet::new();
        for (id, spans) in rows {
            let spans: Vec<(Option<u32>, u32, Option<u32>)> = serde_json::from_str(&spans)?;
            let only_specials = spans.iter().all(|(season, ..)| *season == Some(0));
            let played = &played[&id];
            let done = spans
                .iter()
                .filter(|(season, ..)| only_specials || *season != Some(0))
                .all(|&(season, first, last)| {
                    let last = last.unwrap_or(first);
                    let seen = played.range((season, first)..=(season, last)).count();
                    seen as u64 == u64::from(last) - u64::from(first) + 1
                });
            if done {
                finished.insert(id);
            }
        }
        Ok(finished)
    }
    /// All source-backed episode groups, independent of child pagination. No
    /// provider child catalogue is decoded and no episode interval is expanded.
    pub async fn library_seasons(&self, library: &str, parent: &str) -> Result<Vec<ChildGroup>> {
        let mut c = self.db.read_pool().acquire().await?;
        let mut tx = c.begin().await?;
        let snapshot = Snapshot::read_groups(&mut tx, library, parent).await?;
        let groups = snapshot
            .groups()
            .into_iter()
            .filter(|g| g.kind == "episode")
            .collect();
        tx.commit().await?;
        Ok(groups)
    }
    pub async fn library_children(
        &self,
        library: &str,
        parent: &str,
        offset: u64,
        limit: u32,
        filter: &ChildFilter,
    ) -> Result<LibraryChildren> {
        ensure!((1..=200).contains(&limit), "invalid child page size");
        ensure!(
            !(filter.season.is_some() && filter.disc.is_some()) && filter.disc != Some(Some(0)),
            "invalid child group"
        );
        let mut c = self.db.read_pool().acquire().await?;
        let mut tx = c.begin().await?;
        let snapshot = Snapshot::read(&mut tx, library, parent).await?;
        let groups = snapshot.groups();
        let mut children = Vec::new();
        let mut skip = offset;
        let mut total = 0;
        for (group, intervals) in &snapshot.ranges {
            let allowed = match group {
                Group::Episode(season) => {
                    filter.disc.is_none() && filter.season.is_none_or(|s| s == *season)
                }
                Group::Track(disc) | Group::Unnumbered(disc) => {
                    filter.season.is_none() && filter.disc.is_none_or(|d| d == *disc)
                }
            };
            let count = snapshot.count(group);
            if !allowed {
                continue;
            }
            total += count;
            if skip >= count {
                skip -= count;
                continue;
            }
            if let Group::Unnumbered(disc) = group {
                for id in snapshot.unnumbered[disc]
                    .iter()
                    .skip(skip as usize)
                    .take(limit as usize - children.len())
                {
                    children.push(
                        snapshot
                            .resolve(ChildPosition::UnnumberedTrack {
                                disc: *disc,
                                entry_id: id.clone(),
                            })?
                            .0,
                    );
                }
                skip = 0;
            } else {
                for &(start, end) in intervals {
                    let count = u64::from(end) - u64::from(start) + 1;
                    if skip >= count {
                        skip -= count;
                        continue;
                    }
                    let from = u64::from(start) + skip;
                    skip = 0;
                    let take =
                        (u64::from(end) - from + 1).min(u64::from(limit) - children.len() as u64);
                    for n in from..from + take {
                        let position = match group {
                            Group::Episode(season) => ChildPosition::Episode {
                                season: *season,
                                episode: n as u32,
                            },
                            Group::Track(disc) => ChildPosition::Track {
                                disc: *disc,
                                track: n as u32,
                            },
                            Group::Unnumbered(_) => unreachable!(),
                        };
                        children.push(snapshot.resolve(position)?.0);
                    }
                }
            }
        }
        tx.commit().await?;
        Ok(LibraryChildren {
            children,
            total,
            groups,
            offset,
            limit,
        })
    }
}

/// A song that matched a title search, named the way the album lists it: its
/// [`ChildId`], so opening or marking it addresses the same child the album's
/// track list does, and every copy of that position is one hit.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct TrackHit {
    pub id: String,
    pub parent_id: String,
    pub album: String,
    pub position: ChildPosition,
    /// The detected title, which is what the search matched. A provider's
    /// track title can differ; the album page shows that one.
    pub title: String,
    pub artist: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct TrackHits {
    pub tracks: Vec<TrackHit>,
    pub total: u64,
}

impl Store {
    /// Songs in `library` whose title contains `query`, case-insensitively —
    /// SQLite folds ASCII only, in `LIKE` exactly as in the artist search's
    /// `lower()`. One hit per child position, ordered by title.
    ///
    /// A substring match cannot use an index, so every search scans the
    /// library's tracks; the work per scanned row is what is kept small.
    /// - Positions are per COPY (`media_entries.item_id`): a music copy is
    ///   always its own library item (`identity` gives music a per-copy
    ///   singleton), so no two copies can hold one child.
    /// - A position holds more than one entry only rarely — renditions of one
    ///   track side by side. Those positions are found from the
    ///   `track_positions` index, which streams; grouping every match instead
    ///   cost a temporary B-tree over all of them, the bulk of the time at
    ///   250k tracks. Each such position keeps the entry with the least title
    ///   (`MIN(title)`, as a grouped query would) and the least artist of its
    ///   matches; the others are left out of the scan by rowid, so the page
    ///   and the count are both per position.
    /// - Pages walk `track_titles`, which covers the filter and is in the
    ///   sort's order (NOCASE being the same ASCII folding as `lower()`), so a
    ///   page stops once it has its rows and an offset skips index entries
    ///   rather than sorting every match ahead of it.
    /// - Album titles and the artist fallback are joined onto the page's rows,
    ///   not onto every match.
    /// - A page that comes back short has seen every match, so its total is
    ///   known without the counting pass; only a full page pays one.
    pub async fn search_tracks(
        &self,
        library: &str,
        query: &str,
        offset: u64,
        limit: u32,
    ) -> Result<TrackHits> {
        use sqlx::Row;
        ensure!((1..=200).contains(&limit), "invalid track page size");
        let pattern = format!(
            "%{}%",
            query
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let matching = "e.kind='track' AND e.title LIKE ? ESCAPE '\\'
            AND e.collection_id IN (SELECT collection_id FROM library_collections WHERE library_id=?)";
        let mut c = self.db.read_pool().acquire().await?;
        let mut tx = c.begin().await?;

        // The matching entries of positions that hold more than one.
        let shared = sqlx::query(sqlx::AssertSqlSafe(format!(
            "WITH d AS (SELECT item_id,disc,track FROM media_entries INDEXED BY track_positions
                        WHERE kind='track' AND track IS NOT NULL
                        GROUP BY item_id,disc,track HAVING COUNT(*)>1)
             SELECT e.rowid AS rid,e.item_id,e.disc,e.track,e.id,e.title,e.artist
             FROM media_entries e JOIN d ON d.item_id=e.item_id AND d.disc IS e.disc AND d.track=e.track
             WHERE {matching}"
        )))
        .bind(&pattern)
        .bind(library)
        .fetch_all(&mut *tx)
        .await?;
        type Position = (String, Option<i64>, i64);
        /// rowid, title, entry id, artist.
        type Entry = (i64, String, String, Option<String>);
        let mut groups: BTreeMap<Position, Vec<Entry>> = BTreeMap::new();
        for r in &shared {
            groups
                .entry((r.get("item_id"), r.get("disc"), r.get("track")))
                .or_default()
                .push((r.get("rid"), r.get("title"), r.get("id"), r.get("artist")));
        }
        let mut excluded = Vec::new();
        let mut artists: BTreeMap<i64, Option<String>> = BTreeMap::new();
        for entries in groups.values_mut() {
            entries.sort_by(|a, b| (&a.1, &a.2).cmp(&(&b.1, &b.2)));
            let keep = entries[0].0;
            artists.insert(keep, entries.iter().filter_map(|e| e.3.clone()).min());
            excluded.extend(entries[1..].iter().map(|e| e.0));
        }
        let excluded_json = serde_json::to_string(&excluded)?;
        let kept = format!("{matching} AND e.rowid NOT IN (SELECT value FROM json_each(?))");

        let mut rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT h.*,i.library_item_id AS parent,i.artist AS album_artist,w.title AS album
             FROM (SELECT e.rowid AS rid,e.item_id,e.disc,e.track,e.id,e.title,e.artist
                   FROM media_entries e INDEXED BY track_titles WHERE {kept}
                   ORDER BY e.title COLLATE NOCASE,e.item_id,e.disc,e.track,e.id
                   LIMIT ? OFFSET ?) h
             JOIN collection_items i ON i.id=h.item_id JOIN library_items w ON w.id=i.library_item_id"
        )))
        .bind(&pattern)
        .bind(library)
        .bind(&excluded_json)
        .bind(i64::from(limit))
        .bind(i64::try_from(offset)?)
        .fetch_all(&mut *tx)
        .await?;
        let seen_all = rows.len() < limit as usize && (offset == 0 || !rows.is_empty());
        let total = if seen_all {
            offset + rows.len() as u64
        } else {
            let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM media_entries e INDEXED BY track_titles WHERE {kept}"
            )))
            .bind(&pattern)
            .bind(library)
            .bind(&excluded_json)
            .fetch_one(&mut *tx)
            .await?;
            u64::try_from(n)?
        };
        // The page's own order, restored here rather than by an outer ORDER BY
        // on the joined rows: the same keys, NOCASE being ASCII folding and
        // NULL (None) sorting first, as in SQLite.
        rows.sort_by_cached_key(|r| {
            (
                r.get::<String, _>("title").to_ascii_lowercase(),
                r.get::<String, _>("item_id"),
                r.get::<Option<i64>, _>("disc"),
                r.get::<Option<i64>, _>("track"),
                r.get::<String, _>("id"),
            )
        });
        tx.commit().await?;
        let tracks = rows
            .into_iter()
            .map(|r| -> Result<TrackHit> {
                let parent: String = r.get("parent");
                let disc = r
                    .get::<Option<i64>, _>("disc")
                    .map(u32::try_from)
                    .transpose()?;
                let position = match r.get::<Option<i64>, _>("track") {
                    Some(track) => ChildPosition::Track {
                        disc,
                        track: u32::try_from(track)?,
                    },
                    None => ChildPosition::UnnumberedTrack {
                        disc,
                        entry_id: r.get("id"),
                    },
                };
                let artist = match artists.get(&r.get::<i64, _>("rid")) {
                    Some(group) => group.clone(),
                    None => r.get("artist"),
                };
                Ok(TrackHit {
                    id: ChildId {
                        parent: parent.clone(),
                        position: position.clone(),
                    }
                    .encode(),
                    parent_id: parent,
                    album: r.get("album"),
                    position,
                    title: r.get("title"),
                    artist: artist.or_else(|| r.get("album_artist")),
                })
            })
            .collect::<Result<_>>()?;
        Ok(TrackHits { tracks, total })
    }
}
