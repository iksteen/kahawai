//! Music tracks as Opus files, rendered on demand and shared (HUB-19).
//!
//! Not a play session: a request names a track and a quality and reads bytes.
//! Nothing here counts against the stream cap, and nothing is owed an end.
//!
//! # Scratch, not a cache
//!
//! OPS-6 keeps what is expensive to rebuild or slow at the moment it is
//! needed. This is neither. *Cost to rebuild*: one read of the source (two for
//! a format that does not state its sample count, to count them first) and
//! about two seconds of one core for a four-minute track. *Latency when
//! needed*: a reader follows the file while it is written, so it waits for the
//! first second of audio and never for the last. Behind the counting read,
//! where there is one, that second comes after a decode of the whole track:
//! 2.8 s for an hour of MP3, 0.3 s for a five-minute one. A render therefore lives as
//! long as somebody is reading it, plus [`KEEP`] for the seeks and retries of
//! one listening session. The durable copy is the client's.
//!
//! # Slots
//!
//! Downloading an album asks for a dozen renders at once, and must not stand
//! in front of the person who presses play. Downloads take turns in a slot of
//! their own; a listener who wants a track that is queued behind them moves it
//! into the playback slots ([`AudioRender::hurry`]).

use super::*;

use kahawai_media::audio_file::{self, LayoutFile};
use tokio::sync::{Semaphore, watch};

/// Idle time before a finished render is deleted.
const KEEP: Duration = Duration::from_secs(15 * 60);
/// Concurrent renders for listeners, and for downloads.
const PLAYBACK_SLOTS: usize = 3;
const DOWNLOAD_SLOTS: usize = 1;
/// A render that has written nothing for this long is stuck (a mediahost that
/// stopped answering, say) and gives its slot back.
const STALLED: Duration = Duration::from_secs(5 * 60);
/// How often a running render's growth is looked at. Bounds the latency this
/// adds to the first byte.
const POLL: Duration = Duration::from_millis(20);

#[derive(Clone, Default)]
struct Progress {
    /// The finished length, known before a sample is encoded.
    layout: Option<LayoutFile>,
    written: u64,
    end: Option<Result<(), Arc<anyhow::Error>>>,
}

pub struct AudioRender {
    dir: PathBuf,
    progress: watch::Sender<Progress>,
    urgent: watch::Sender<bool>,
    touched: Mutex<std::time::Instant>,
}

/// One file version at one bitrate.
type Key = (String, u32);

pub(super) struct AudioRenders {
    renders: Mutex<HashMap<Key, Arc<AudioRender>>>,
    playback: Arc<Semaphore>,
    downloads: Arc<Semaphore>,
    seq: std::sync::atomic::AtomicU64,
}

impl Default for AudioRenders {
    fn default() -> Self {
        Self {
            renders: Default::default(),
            playback: Arc::new(Semaphore::new(PLAYBACK_SLOTS)),
            downloads: Arc::new(Semaphore::new(DOWNLOAD_SLOTS)),
            seq: Default::default(),
        }
    }
}

impl AudioRenders {
    /// Wait for a turn: behind the downloads until `urgent` says otherwise.
    async fn slot(
        &self,
        mut urgent: watch::Receiver<bool>,
    ) -> Result<tokio::sync::OwnedSemaphorePermit> {
        Ok(tokio::select! {
            biased;
            slot = async {
                urgent.wait_for(|u| *u).await?;
                anyhow::Ok(self.playback.clone().acquire_owned().await?)
            } => slot?,
            slot = self.downloads.clone().acquire_owned() => slot?,
        })
    }
}

impl AudioRender {
    fn new(dir: PathBuf, listening: bool) -> Arc<Self> {
        Arc::new(Self {
            dir,
            progress: watch::channel(Progress::default()).0,
            urgent: watch::channel(listening).0,
            touched: Mutex::new(std::time::Instant::now()),
        })
    }

    fn touch(&self) {
        *self.touched.lock().unwrap() = std::time::Instant::now();
    }

    /// Somebody is listening: stop waiting behind the downloads.
    fn hurry(&self) {
        self.urgent.send_replace(true);
    }

    /// The finished file's measure, as soon as it is known.
    pub async fn layout(&self) -> Result<LayoutFile, Arc<anyhow::Error>> {
        self.touch();
        let mut progress = self.progress.subscribe();
        let seen = progress
            .wait_for(|p| p.layout.is_some() || p.end.is_some())
            .await
            .expect("the sender lives in self");
        match (&seen.end, seen.layout) {
            (Some(Err(error)), _) => Err(error.clone()),
            (_, Some(layout)) => Ok(layout),
            _ => Err(Arc::new(anyhow::anyhow!("the render published no length"))),
        }
    }

    /// Bytes `offset..offset + len`, waiting for the ones not written yet. A
    /// render that fails under a reader errors the stream, so a client never
    /// mistakes half a track for a whole one.
    pub fn read_range(
        self: &Arc<Self>,
        offset: u64,
        len: u64,
    ) -> tokio_stream::wrappers::ReceiverStream<std::io::Result<bytes::Bytes>> {
        const CHUNK: u64 = 64 * 1024;
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let render = self.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncSeekExt};
            let copy = async {
                let mut progress = render.progress.subscribe();
                let mut file = tokio::fs::File::open(render.dir.join(audio_file::AUDIO)).await?;
                file.seek(std::io::SeekFrom::Start(offset)).await?;
                let (mut at, end) = (offset, offset + len);
                while at < end {
                    render.touch();
                    let written = {
                        let seen = progress
                            .wait_for(|p| p.written > at || p.end.is_some())
                            .await
                            .expect("the sender lives in render");
                        if seen.written <= at {
                            return Err(std::io::Error::other("the audio render failed"));
                        }
                        seen.written
                    };
                    let mut chunk = vec![0u8; CHUNK.min(written.min(end) - at) as usize];
                    file.read_exact(&mut chunk).await?;
                    at += chunk.len() as u64;
                    if tx.send(Ok(chunk.into())).await.is_err() {
                        return Ok(()); // the client left
                    }
                }
                Ok(())
            };
            if let Err(error) = copy.await {
                let _ = tx.send(Err(error)).await;
            }
        });
        tokio_stream::wrappers::ReceiverStream::new(rx)
    }

    /// Publish what the worker has written so far.
    async fn observe(&self) {
        // Copied out: the guard must not be held across the read.
        let known = self.progress.borrow().layout;
        let layout = match known {
            Some(layout) => Some(layout),
            None => tokio::fs::read(self.dir.join(audio_file::LAYOUT))
                .await
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok()),
        };
        if layout.is_none() {
            return;
        }
        let written = tokio::fs::metadata(self.dir.join(audio_file::AUDIO))
            .await
            .map_or(0, |m| m.len());
        self.progress.send_if_modified(|p| {
            let changed = p.layout != layout || p.written != written;
            (p.layout, p.written) = (layout, written);
            changed
        });
    }
}

impl Sessions {
    /// The render of `part` at `kbps`, started if nobody has. `listening` is
    /// false for a download.
    pub fn audio_render(
        self: &Arc<Self>,
        registry: &Arc<Registry>,
        part: &PartSource,
        kbps: u32,
        listening: bool,
    ) -> Arc<AudioRender> {
        let key = (catalogue::fingerprint(std::slice::from_ref(part)), kbps);
        let mut renders = self.audio.renders.lock().unwrap();
        if let Some(render) = renders.get(&key) {
            render.touch();
            if listening {
                render.hurry();
            }
            return render.clone();
        }
        let seq = self
            .audio
            .seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let render = AudioRender::new(
            self.scratch_root.join("audio").join(seq.to_string()),
            listening,
        );
        renders.insert(key.clone(), render.clone());
        drop(renders);

        let (sessions, registry, part) = (self.clone(), registry.clone(), part.clone());
        let running = render.clone();
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            let outcome = sessions.run_audio(&registry, &part, kbps, &running).await;
            match &outcome {
                Ok(()) => tracing::info!(
                    track = part.path_rel,
                    kbps,
                    ms = started.elapsed().as_millis() as u64,
                    "audio rendered"
                ),
                Err(error) => {
                    tracing::warn!(
                        track = part.path_rel,
                        kbps,
                        error = format!("{error:#}"),
                        "audio render failed"
                    );
                    // Forgotten, so the next request tries again: an offline
                    // host comes back.
                    sessions.audio.renders.lock().unwrap().remove(&key);
                    let _ = tokio::fs::remove_dir_all(&running.dir).await;
                }
            }
            running
                .progress
                .send_modify(|p| p.end = Some(outcome.map_err(Arc::new)));
        });
        render
    }

    async fn run_audio(
        &self,
        registry: &Registry,
        part: &PartSource,
        kbps: u32,
        render: &AudioRender,
    ) -> Result<()> {
        let _slot = self.audio.slot(render.urgent.subscribe()).await?;
        // A download yields to the mediahost's other work, as a sweep does.
        let reader = if *render.urgent.borrow() {
            crate::bytes::Reader::Viewer
        } else {
            crate::bytes::Reader::Sweep
        };
        let lease = self
            .bytes
            .open_lease(
                registry,
                &part.module_id,
                &part.collection_id,
                &part.root_token,
                &part.path_rel,
                reader,
            )
            .await?;
        kahawai_core::private::create_dir(&render.dir)
            .with_context(|| format!("creating {}", render.dir.display()))?;
        let source = Arc::new(local::LeaseByteSource {
            lease,
            size: part.size,
        });
        let work =
            kahawai_playback::audio::render(self.executor.worker_exe(), &render.dir, source, kbps);
        tokio::pin!(work);
        let mut poll = tokio::time::interval(POLL);
        let (mut written, mut grew) = (0, tokio::time::Instant::now());
        let outcome = loop {
            tokio::select! {
                outcome = &mut work => break outcome,
                _ = poll.tick() => {
                    render.observe().await;
                    let now = render.progress.borrow().written;
                    if now != written {
                        (written, grew) = (now, tokio::time::Instant::now());
                    }
                    anyhow::ensure!(grew.elapsed() < STALLED, "the render stalled at {written} bytes");
                }
            }
        };
        render.observe().await;
        outcome?;
        let seen = render.progress.borrow().clone();
        anyhow::ensure!(
            seen.layout.is_some_and(|l| l.len == seen.written),
            "rendered {} bytes of {:?}",
            seen.written,
            seen.layout
        );
        Ok(())
    }

    /// Delete finished renders nobody has read for `keep`.
    pub(super) async fn reap_audio(&self, keep: Duration) {
        let mut stale = Vec::new();
        self.audio.renders.lock().unwrap().retain(|_, render| {
            let idle = render.touched.lock().unwrap().elapsed() > keep;
            let done = render.progress.borrow().end.is_some();
            // A reader paused in the middle holds an Arc; its file stays.
            let unread = Arc::strong_count(render) == 1;
            if idle && done && unread {
                stale.push(render.dir.clone());
                return false;
            }
            true
        });
        for dir in stale {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
    }

    pub(super) async fn reap_idle_audio(&self) {
        self.reap_audio(KEEP).await;
    }
}

/// What a client asked to hear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    Original,
    Kbps(u32),
}

impl std::str::FromStr for Quality {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        if s == "original" {
            return Ok(Self::Original);
        }
        let kbps = s.parse().map_err(|_| ())?;
        if audio_file::BITRATES_KBPS.contains(&kbps) {
            Ok(Self::Kbps(kbps))
        } else {
            Err(())
        }
    }
}

/// Whether a file of `file_kbps`, everything in it counted, is sent as it is.
///
/// A source about as small as what was asked for is: encoding it again would
/// cost quality and save nothing. "About" is a tenth, because the file is more
/// than its audio. Tags and a cover put a 320 kbit/s MP3 at 321 to 330, while
/// the next MPEG rate above any on offer is a sixth higher. The rate the scan
/// probed would be the exact answer and is not used: GStreamer states none for
/// an MP3 with a LAME header, which is most of them, and for others an average
/// of the seconds it read (FLACs of 940 kbit/s say 190).
///
/// The user's standing bandwidth cap (HUB-15) is a limit and not a preference,
/// so nothing is rounded in its favour: the whole file fits under it or is not
/// sent.
pub fn passes(asked: Quality, file_kbps: Option<u32>, cap: Option<u32>) -> bool {
    let small = match asked {
        Quality::Original => true,
        Quality::Kbps(kbps) => file_kbps.is_some_and(|f| f <= kbps + kbps / 10),
    };
    small && cap.is_none_or(|cap| file_kbps.is_some_and(|f| f <= cap))
}

/// The bitrates to try for a file that does not pass, best first. The cap
/// holds an encoded file whole too, and one is always a little more than its
/// audio: a cap of 128 has no room for Opus at 128. How much more depends on
/// the length, so [`LayoutFile::fits`] has the last word.
pub fn rates(asked: Quality, cap: Option<u32>) -> impl Iterator<Item = u32> {
    audio_file::BITRATES_KBPS.into_iter().filter(move |kbps| {
        !matches!(asked, Quality::Kbps(most) if *kbps > most) && cap.is_none_or(|cap| *kbps < cap)
    })
}

/// The user's standing bandwidth cap in kbit/s, if they set one (HUB-15).
pub async fn bandwidth_cap(db: &kahawai_sqlite::Database, user_id: &str) -> Result<Option<u32>> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT value FROM user_prefs
          WHERE user_id = ? AND scope = '' AND key = 'bandwidth_kbps'",
    )
    .bind(user_id)
    .fetch_optional(db)
    .await?
    .and_then(|v| v.parse().ok())
    .filter(|v| *v > 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn grow(render: &AudioRender, bytes: &[u8]) {
        use std::io::Write;
        let path = render.dir.join(audio_file::AUDIO);
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        file.write_all(bytes).unwrap();
        render.observe().await;
    }

    async fn collect(
        mut body: tokio_stream::wrappers::ReceiverStream<std::io::Result<bytes::Bytes>>,
    ) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(chunk) = tokio_stream::StreamExt::next(&mut body).await {
            out.extend_from_slice(&chunk?);
        }
        Ok(out)
    }

    /// Two readers of a file still being written: one from the start, one
    /// that sought past everything rendered so far.
    #[tokio::test]
    async fn readers_follow_a_render_and_wait_for_what_is_not_there_yet() {
        let dir = tempfile::tempdir().unwrap();
        let render = AudioRender::new(dir.path().into(), true);
        std::fs::write(
            dir.path().join(audio_file::LAYOUT),
            br#"{"len":10,"samples":1}"#,
        )
        .unwrap();
        grow(&render, b"0123").await;
        assert_eq!(render.layout().await.unwrap().len, 10);

        let whole = tokio::spawn(collect(render.read_range(0, 10)));
        let ahead = tokio::spawn(collect(render.read_range(6, 3)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!whole.is_finished() && !ahead.is_finished());
        // The part already there never waits.
        assert_eq!(collect(render.read_range(1, 3)).await.unwrap(), b"123");

        grow(&render, b"45678").await;
        assert_eq!(ahead.await.unwrap().unwrap(), b"678");
        assert!(!whole.is_finished());
        grow(&render, b"9").await;
        assert_eq!(whole.await.unwrap().unwrap(), b"0123456789");
    }

    #[tokio::test]
    async fn a_render_that_dies_errors_its_readers() {
        let dir = tempfile::tempdir().unwrap();
        let render = AudioRender::new(dir.path().into(), true);
        std::fs::write(
            dir.path().join(audio_file::LAYOUT),
            br#"{"len":10,"samples":1}"#,
        )
        .unwrap();
        grow(&render, b"0123").await;
        let reading = tokio::spawn(collect(render.read_range(0, 10)));
        render
            .progress
            .send_modify(|p| p.end = Some(Err(Arc::new(anyhow::anyhow!("crash")))));
        assert!(
            reading.await.unwrap().is_err(),
            "half a track is not a track"
        );
        assert!(render.layout().await.is_err());
    }

    #[tokio::test]
    async fn a_listener_does_not_queue_behind_downloads() {
        let renders = AudioRenders::default();
        let download = watch::channel(false).0;
        let _busy = renders.slot(download.subscribe()).await.unwrap();
        let next = watch::channel(false).0;
        let waiting = renders.slot(next.subscribe());
        tokio::pin!(waiting);
        let soon = Duration::from_millis(50);
        assert!(tokio::time::timeout(soon, &mut waiting).await.is_err());
        // Somebody pressed play on the queued one.
        next.send_replace(true);
        let _played = tokio::time::timeout(soon, waiting).await.unwrap().unwrap();
        assert_eq!(renders.playback.available_permits(), PLAYBACK_SLOTS - 1);
        // And a full playback side does not take the downloads' turn.
        let _all = renders
            .playback
            .clone()
            .acquire_many_owned(PLAYBACK_SLOTS as u32 - 1)
            .await
            .unwrap();
        drop(_busy);
        assert!(renders.slot(download.subscribe()).await.is_ok());
    }

    #[tokio::test]
    async fn only_finished_unread_renders_are_reaped() {
        let root = tempfile::tempdir().unwrap();
        let sessions = Sessions::new(root.path().into());
        let mut held = None;
        for (n, name) in ["done", "running", "read"].into_iter().enumerate() {
            let dir = root.path().join("audio").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let render = AudioRender::new(dir, true);
            if name != "running" {
                render.progress.send_modify(|p| p.end = Some(Ok(())));
            }
            if name == "read" {
                held = Some(render.clone());
            }
            let mut renders = sessions.audio.renders.lock().unwrap();
            renders.insert((name.into(), n as u32), render);
        }
        let left = || {
            let mut names: Vec<_> = std::fs::read_dir(root.path().join("audio"))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        sessions.reap_audio(KEEP).await;
        assert_eq!(left(), ["done", "read", "running"]);
        sessions.reap_audio(Duration::ZERO).await;
        assert_eq!(left(), ["read", "running"]);
        drop(held);
        sessions.reap_audio(Duration::ZERO).await;
        assert_eq!(left(), ["running"]);
        // And a restart leaves nothing behind.
        drop(Sessions::new(root.path().into()));
        assert!(!root.path().join("audio").exists());
    }

    /// What a file of ordinary length gets: its index costs under 1 kbit/s.
    fn best(asked: Quality, file_kbps: Option<u32>, cap: Option<u32>) -> Option<Quality> {
        if passes(asked, file_kbps, cap) {
            return Some(Quality::Original);
        }
        rates(asked, cap).next().map(Quality::Kbps)
    }

    #[test]
    fn delivery_takes_the_tighter_bound_and_never_encodes_upwards() {
        use Quality::*;
        for (asked, source, cap, want) in [
            (Original, Some(1000), None, Original),
            (Kbps(192), Some(1000), None, Kbps(192)),
            // An MP3 already smaller than what was asked for.
            (Kbps(192), Some(128), None, Original),
            (Kbps(192), Some(192), None, Original),
            // 320 kbit/s with a cover in it, and 224 which is not 192.
            (Kbps(320), Some(330), None, Original),
            (Kbps(192), Some(224), None, Kbps(192)),
            // The margin is on what was asked for, never on the cap.
            (Kbps(320), Some(330), Some(320), Kbps(256)),
            (Original, Some(257), Some(256), Kbps(192)),
            (Original, Some(258), Some(257), Kbps(256)),
            (Kbps(256), Some(257), Some(300), Original),
            (Kbps(128), Some(320), None, Kbps(128)),
            // The account's cap binds an original too, on the rung below it.
            (Original, Some(1000), Some(300), Kbps(256)),
            (Kbps(320), Some(1000), Some(200), Kbps(192)),
            (Kbps(128), Some(1000), Some(5000), Kbps(128)),
            (Original, Some(250), Some(300), Original),
            // An unknown source rate is not a small one.
            (Kbps(192), None, None, Kbps(192)),
        ] {
            assert_eq!(
                best(asked, source, cap),
                Some(want),
                "{asked:?} {source:?} {cap:?}"
            );
        }
    }

    #[test]
    fn a_cap_below_everything_on_offer_is_not_exceeded() {
        use Quality::*;
        for asked in [Original, Kbps(96), Kbps(320)] {
            assert_eq!(best(asked, Some(1000), Some(95)), None);
            assert_eq!(best(asked, None, Some(64)), None);
            assert_eq!(best(asked, Some(1000), Some(96)), None);
            assert_eq!(best(asked, Some(1000), Some(97)), Some(Kbps(96)));
            // A file that fits is still a file that fits.
            assert_eq!(best(asked, Some(64), Some(64)), Some(Original));
        }
    }

    #[test]
    fn quality_names_are_the_offered_ones() {
        assert_eq!("original".parse(), Ok(Quality::Original));
        assert_eq!("192".parse(), Ok(Quality::Kbps(192)));
        for bad in ["", "191", "Original", "-1", "lossless"] {
            assert_eq!(bad.parse::<Quality>(), Err(()), "{bad}");
        }
    }
}
