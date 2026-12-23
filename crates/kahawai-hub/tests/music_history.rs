//! The Continue and Rediscover rules (HUB-19), against a real catalogue and a
//! clock the test sets.

#[path = "../../kahawai-mediadb/tests/common/mod.rs"]
mod catalogue;

use std::collections::BTreeMap;

use catalogue::{delta, file_media, offer, store, tagged};
use kahawai_core::media::MediaInfo;
use kahawai_hub::music::{self, BadEvent, ListeningEvent, Page};
use kahawai_mediadb::{MediaType, Store};
use kahawai_sqlite::Database;

const DAY: i64 = 24 * 60 * 60 * 1000;
const USER: &str = "user";
const ALL: Page = page(0, 100);

const fn page(offset: usize, limit: usize) -> Page {
    Page { offset, limit }
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    db: Database,
    libraries: Vec<String>,
    /// Title to album and, in order, its tracks.
    albums: BTreeMap<String, (String, Vec<String>)>,
    /// Reports so far: each comes from a device of its own unless a test says
    /// otherwise, so that their times are what orders them.
    reports: std::cell::Cell<i64>,
    /// A day on which everything in the library has been there two months.
    now: i64,
}

/// `(artist, album, tracks, minutes per track)`
type Record<'a> = (&'a str, &'a str, u32, u64);

impl Fixture {
    async fn new(records: &[Record<'_>]) -> Self {
        let (dir, store) = store().await;
        let mut f = Self {
            _dir: dir,
            store,
            db: kahawai_hub::db::open_in_memory().await.unwrap(),
            libraries: Vec::new(),
            albums: BTreeMap::new(),
            reports: 0.into(),
            now: music::now_ms() + 60 * DAY,
        };
        sqlx::query("INSERT INTO users(id,username,password_hash) VALUES('user','user','')")
            .execute(&f.db)
            .await
            .unwrap();
        f.scan(1, records).await;
        f
    }

    /// Make the collection hold exactly these records.
    async fn scan(&mut self, epoch: u64, records: &[Record<'_>]) {
        let mut files = Vec::new();
        for (artist, album, tracks, minutes) in records {
            for n in 1..=*tracks {
                let mut info = MediaInfo {
                    duration_ms: Some(minutes * 60_000),
                    ..tagged(album, 1, n)
                };
                info.tags.insert("artist".into(), (*artist).into());
                info.tags.insert("album_artist".into(), (*artist).into());
                let version = epoch * 1000 + files.len() as u64;
                files.push(file_media(
                    version,
                    &format!("{artist}/{album}/{n:02}.flac"),
                    info,
                ));
            }
        }
        let version = epoch * 1000 + files.len() as u64;
        let mut offered = offer("music", MediaType::Music, version);
        offered.epoch = format!("epoch-{epoch}");
        let (col, _) = self.store.offer_collection("host", &offered).await.unwrap();
        let mut snapshot = delta("music", true, true, version, files);
        snapshot.epoch = offered.epoch;
        self.store.apply_catalogue("host", &snapshot).await.unwrap();
        if self.libraries.is_empty() {
            let id = self
                .store
                .create_library("Music", MediaType::Music, std::slice::from_ref(&col))
                .await
                .unwrap();
            self.libraries.push(id);
        }
        self.albums = self
            .store
            .album_page(&self.libraries[0], None, 200)
            .await
            .unwrap()
            .albums
            .into_iter()
            .map(|a| {
                let tracks = a.tracks.into_iter().map(|t| t.child.id).collect();
                (a.item.title, (a.item.id, tracks))
            })
            .collect();
    }

    fn track(&self, album: &str, number: usize) -> String {
        self.albums[album].1[number - 1].clone()
    }

    async fn record(&self, events: &[ListeningEvent]) {
        self.reports.set(self.reports.get() + 1);
        self.record_from(&format!("device {}", self.reports.get()), events)
            .await;
    }

    async fn record_from(&self, client: &str, events: &[ListeningEvent]) {
        music::record(&self.db, USER, client, events, self.now)
            .await
            .unwrap();
    }

    fn progress(&self, album: &str, track: usize, seq: i64, at_ms: i64) -> ListeningEvent {
        ListeningEvent::Progress {
            track_id: self.track(album, track),
            position_ms: 40_000,
            at_ms,
            seq,
            finished: false,
        }
    }

    fn dismissal(&self, album: &str, seq: i64, at_ms: i64) -> ListeningEvent {
        ListeningEvent::Dismiss {
            album_id: self.albums[album].0.clone(),
            at_ms,
            seq,
        }
    }

    async fn reach(&self, album: &str, track: usize, position_ms: i64, at_ms: i64, finished: bool) {
        self.record(&[ListeningEvent::Progress {
            track_id: self.track(album, track),
            position_ms,
            at_ms,
            seq: 1,
            finished,
        }])
        .await;
    }

    async fn dismiss(&self, album: &str, at_ms: i64) {
        self.record(&[self.dismissal(album, 1, at_ms)]).await;
    }

    /// Decide, on the real clock, that tracks are unplayed. When that was.
    async fn unmark(&self, album: &str, tracks: &[String]) -> i64 {
        kahawai_hub::watch::mark(&self.db, USER, &self.albums[album].0, tracks, false)
            .await
            .unwrap();
        sqlx::query_scalar("SELECT updated_ms FROM catalogue_watch_state WHERE item_id=?")
            .bind(&tracks[0])
            .fetch_one(&self.db)
            .await
            .unwrap()
    }

    async fn played(&self, album: &str, track: usize) -> bool {
        let id = [self.track(album, track)];
        let state = kahawai_hub::watch::read(&self.db, USER, &id).await.unwrap();
        state.get(&id[0]).is_some_and(|w| w.played)
    }

    /// Hear every track of an album `times` times, `days` ago.
    async fn hear(&self, album: &str, times: usize, days: i64) {
        let tracks = &self.albums[album].1;
        let events: Vec<_> = (0..times)
            .flat_map(|round| tracks.iter().map(move |t| (round, t)))
            .map(|(round, t)| ListeningEvent::Play {
                id: format!("{round}-{days}-{}", &t[7..]),
                track_id: t.clone(),
                at_ms: self.now - days * DAY,
            })
            .collect();
        self.record(&events).await;
    }

    async fn continuing(&self) -> Vec<(String, String, i64)> {
        music::unfinished(&self.db, &self.store, &self.libraries, USER, ALL)
            .await
            .unwrap()
            .albums
            .into_iter()
            .map(|r| (r.album.item.title, r.track_id, r.position_ms))
            .collect()
    }

    async fn rediscover(&self, seed: &str, limit: usize) -> Vec<String> {
        music::rediscover(
            &self.db,
            &self.store,
            &self.libraries,
            USER,
            seed,
            page(0, limit),
            self.now,
        )
        .await
        .unwrap()
        .albums
        .into_iter()
        .map(|(_, a)| a.item.title)
        .collect()
    }

    async fn plays(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM music_plays")
            .fetch_one(&self.db)
            .await
            .unwrap()
    }
}

const THREE: &[Record] = &[("A", "One", 4, 5), ("B", "Two", 4, 5), ("C", "Three", 4, 5)];

#[tokio::test]
async fn an_album_waits_at_its_exact_position_through_other_music() {
    let f = Fixture::new(THREE).await;
    f.reach("One", 3, 61_500, f.now - 3000, false).await;
    f.reach("Two", 1, 40_000, f.now - 2000, false).await;
    f.hear("Three", 1, 0).await;
    assert_eq!(
        f.continuing().await,
        [
            ("Two".into(), f.track("Two", 1), 40_000),
            ("One".into(), f.track("One", 3), 61_500),
        ],
        "newest first, and a play is not a marker"
    );
    f.reach("Two", 4, 299_000, f.now - 1000, true).await;
    assert_eq!(f.continuing().await.len(), 1, "its last track finished");
    f.reach("Two", 1, 31_000, f.now, false).await;
    assert_eq!(f.continuing().await[0].0, "Two", "and it was started again");
}

#[tokio::test]
async fn the_newest_report_wins_in_whatever_order_they_arrive() {
    let mut f = Fixture::new(THREE).await;
    f.reach("One", 3, 5000, f.now - 1000, false).await;
    f.reach("One", 1, 9000, f.now - 9000, false).await;
    assert_eq!(f.continuing().await[0].1, f.track("One", 3));

    // Dismissed now; what a phone did offline before that stays dismissed,
    // whichever of the two the hub is told of first.
    f.dismiss("One", f.now).await;
    f.reach("One", 4, 5000, f.now - 500, false).await;
    f.dismiss("Three", f.now - 100).await;
    f.reach("Three", 1, 40_000, f.now - 200, false).await;
    assert!(f.continuing().await.is_empty());
    // And a dismissal delivered late does not take away newer listening.
    f.reach("Three", 2, 50_000, f.now, false).await;
    f.dismiss("Three", f.now - 50).await;
    assert_eq!(f.continuing().await.len(), 1);

    // A clock a year ahead does not outrank everything after it.
    f.reach("Two", 1, 1000, f.now + 365 * DAY, false).await;
    f.now += 1;
    f.reach("Two", 2, 2000, f.now, false).await;
    assert_eq!(f.continuing().await[0].1, f.track("Two", 2));
}

/// One phone's own events keep the order it gave them, in whatever order and
/// however often they arrive, while its clock runs a minute fast and after the
/// hub has caught up with what it claimed.
#[tokio::test]
async fn one_clients_events_keep_their_order_whatever_its_clock_says() {
    const FAST: i64 = 60_000;
    for dismissal_first in [true, false] {
        let mut f = Fixture::new(THREE).await;
        let listened = f.progress("One", 2, 1, f.now + FAST + 1000);
        let dismissed = f.dismissal("One", 2, f.now + FAST + 2000);
        let mut arrivals = [listened.clone(), dismissed.clone()];
        if dismissal_first {
            arrivals.reverse();
        }
        for event in arrivals {
            f.record_from("phone", &[event]).await;
            f.now += 8;
        }
        assert!(f.continuing().await.is_empty(), "{dismissal_first}");
        for later in [1000, FAST, 2 * FAST] {
            f.now += later;
            f.record_from("phone", std::slice::from_ref(&listened))
                .await;
            assert!(f.continuing().await.is_empty(), "back after {later} ms");
        }
        // Its clock is set right, so its next words carry an earlier time.
        let again = f.progress("One", 3, 3, f.now - 2 * FAST);
        f.record_from("phone", &[again]).await;
        assert_eq!(f.continuing().await[0].1, f.track("One", 3));
    }
}

/// A repeat stays one when somebody else moved the marker in between, and so
/// does an event its own sender has overtaken.
#[tokio::test]
async fn a_repeat_does_not_undo_what_another_device_did_since() {
    let mut f = Fixture::new(THREE).await;
    let fast = f.now + 60_000;
    f.record_from("phone", &[f.progress("One", 2, 2, fast)])
        .await;
    assert_eq!(f.continuing().await.len(), 1);
    f.now += 5000;
    f.dismiss("One", f.now).await;
    for later in [1000, 120_000] {
        f.now += later;
        f.record_from("phone", &[f.progress("One", 2, 2, fast)])
            .await;
        f.record_from("phone", &[f.progress("One", 1, 1, fast - 1)])
            .await;
        assert!(f.continuing().await.is_empty(), "back after {later} ms");
    }
    f.record_from("phone", &[f.progress("One", 2, 3, f.now)])
        .await;
    assert_eq!(f.continuing().await.len(), 1, "and it can be played again");
}

/// A phone listens, a tablet dismisses, and the phone listens again after its
/// clock was set back: by its own count that replaces what it said first, and
/// so the tablet's is the newest word. In whichever order the three arrive,
/// and whoever repeats themselves.
#[tokio::test]
async fn a_clock_set_back_does_not_bring_back_what_another_device_dismissed() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let f = Fixture::new(THREE).await;
        let said = [
            ("phone", f.progress("One", 1, 1, 3000)),
            ("tablet", f.dismissal("One", 1, 2000)),
            ("phone", f.progress("One", 2, 2, 1000)),
        ];
        for n in order {
            f.record_from(said[n].0, &[said[n].1.clone()]).await;
        }
        assert!(f.continuing().await.is_empty(), "{order:?}");
        for (client, event) in &said {
            f.record_from(client, std::slice::from_ref(event)).await;
            assert!(f.continuing().await.is_empty(), "{order:?}, {event:?}");
        }
        // The dismissal is only as old as it is: newer listening ends it.
        f.record_from("phone", &[f.progress("One", 3, 3, 2001)])
            .await;
        assert_eq!(f.continuing().await[0].1, f.track("One", 3), "{order:?}");
    }
}

/// Two events of one instant end the same way in either order.
#[tokio::test]
async fn events_of_the_same_instant_have_one_outcome() {
    let f = Fixture::new(THREE).await;
    f.reach("One", 1, 40_000, f.now, false).await;
    f.dismiss("One", f.now).await;
    f.dismiss("Two", f.now).await;
    f.reach("Two", 1, 40_000, f.now, false).await;
    assert!(f.continuing().await.is_empty());
}

#[tokio::test]
async fn a_marker_whose_track_is_gone_moves_to_the_next_one_there_is() {
    let mut f = Fixture::new(&[("A", "One", 4, 5), ("B", "Two", 4, 5)]).await;
    f.reach("One", 3, 5000, f.now, false).await;
    f.reach("Two", 4, 5000, f.now, false).await;
    let kept = f.track("One", 4);
    // One loses its last two tracks, Two its last.
    f.scan(2, &[("A", "One", 2, 5), ("B", "Two", 3, 5)]).await;
    assert!(
        f.continuing().await.is_empty(),
        "nothing after either saved track exists"
    );
    f.scan(3, &[("A", "One", 4, 5), ("B", "Two", 3, 5)]).await;
    assert_eq!(f.track("One", 4), kept, "identities outlive a rescan");
    let back = f.continuing().await;
    assert_eq!(back, [("One".into(), f.track("One", 3), 5000)]);
}

/// Only what Continue really offers is kept out of Rediscover. The marker is
/// kept, so the place comes back with the track.
#[tokio::test]
async fn an_album_that_cannot_be_continued_can_be_rediscovered() {
    let mut f = Fixture::new(&[("A", "One", 5, 6), ("B", "Two", 5, 6)]).await;
    f.reach("One", 5, 5000, f.now, false).await;
    f.reach("Two", 2, 5000, f.now, false).await;
    assert!(f.rediscover("s", 10).await.is_empty());
    f.scan(2, &[("A", "One", 4, 6), ("B", "Two", 4, 6)]).await;
    assert_eq!(f.rediscover("s", 10).await, ["One"]);
    assert_eq!(f.continuing().await.len(), 1);
    f.scan(3, &[("A", "One", 5, 6), ("B", "Two", 5, 6)]).await;
    assert!(f.rediscover("s", 10).await.is_empty());
    assert_eq!(f.continuing().await.len(), 2);
}

#[tokio::test]
async fn a_repeated_play_counts_once_and_does_not_undo_an_unmark() {
    let f = Fixture::new(THREE).await;
    let play = ListeningEvent::Play {
        id: "listen".into(),
        track_id: f.track("One", 1),
        at_ms: f.now,
    };
    f.record(std::slice::from_ref(&play)).await;
    assert_eq!(f.plays().await, 1);
    assert!(f.played("One", 1).await);
    let track = [f.track("One", 1)];
    kahawai_hub::watch::mark(&f.db, USER, &f.albums["One"].0, &track, false)
        .await
        .unwrap();
    f.record(&[play.clone(), play]).await;
    assert_eq!(f.plays().await, 1);
    assert!(!f.played("One", 1).await);
}

/// An offline listen told of days later is history. It is not a reason to undo
/// what the listener decided in the meantime.
#[tokio::test]
async fn a_play_reported_late_leaves_a_newer_unmark_alone() {
    let mut f = Fixture::new(THREE).await;
    // Marks are made on the real clock, so the listens go around it.
    f.now = music::now_ms();
    let tracks = [f.track("One", 1), f.track("One", 2)];
    let play = |id: &str, n: usize, at_ms| ListeningEvent::Play {
        id: id.into(),
        track_id: tracks[n - 1].clone(),
        at_ms,
    };
    f.unmark("One", &tracks[..1]).await;
    f.record(&[
        play("offline", 1, f.now - 3 * DAY),
        play("other", 2, f.now - 3 * DAY),
    ])
    .await;
    assert_eq!(f.plays().await, 2, "both happened");
    assert!(!f.played("One", 1).await, "but this was decided since");
    assert!(f.played("One", 2).await);
    f.now += 5000;
    f.record(&[play("again", 1, f.now)]).await;
    assert!(
        f.played("One", 1).await,
        "and it was heard again after that"
    );
}

/// Which came last is decided to the millisecond, and a tie leaves the
/// decision alone.
#[tokio::test]
async fn a_play_and_an_unmark_within_one_second_keep_their_order() {
    let mut f = Fixture::new(THREE).await;
    for (n, (after_ms, played)) in [(-9, false), (0, false), (1, true), (9, true)]
        .into_iter()
        .enumerate()
    {
        let decided = f.unmark("One", &[f.track("One", n + 1)]).await;
        f.now = decided + after_ms.max(0);
        f.record(&[ListeningEvent::Play {
            id: format!("listen {n}"),
            track_id: f.track("One", n + 1),
            at_ms: decided + after_ms,
        }])
        .await;
        assert_eq!(f.played("One", n + 1).await, played, "{after_ms} ms after");
    }
}

#[tokio::test]
async fn a_report_with_a_bad_event_changes_nothing() {
    let f = Fixture::new(THREE).await;
    let good = ListeningEvent::Play {
        id: "x".into(),
        track_id: f.track("One", 1),
        at_ms: f.now,
    };
    let album = f.albums["One"].0.clone();
    for (track_id, position_ms) in [
        (album.clone(), 0),
        (format!("child1:{album}:e:1:1"), 0),
        (f.track("One", 1), -1),
    ] {
        let bad = ListeningEvent::Progress {
            track_id,
            position_ms,
            at_ms: f.now,
            seq: 1,
            finished: false,
        };
        let error = music::record(&f.db, USER, "phone", &[good.clone(), bad], f.now)
            .await
            .unwrap_err();
        assert_eq!(error.downcast_ref::<BadEvent>().unwrap().index, 1);
    }
    let bad = ListeningEvent::Dismiss {
        album_id: f.track("One", 1),
        at_ms: f.now,
        seq: 1,
    };
    let error = music::record(&f.db, USER, "phone", &[good, bad], f.now)
        .await
        .unwrap_err();
    assert_eq!(error.downcast_ref::<BadEvent>().unwrap().index, 1);
    assert_eq!(f.plays().await, 0);
}

#[tokio::test]
async fn rediscover_offers_forgotten_albums_then_unheard_ones() {
    let f = Fixture::new(&[
        ("A", "Forgotten", 4, 5),
        ("B", "Lately", 4, 5),
        ("C", "Unheard", 4, 5),
        ("D", "Halfway", 4, 5),
        ("E", "Single", 2, 4),
        ("F", "Two long sides", 2, 22),
    ])
    .await;
    f.hear("Forgotten", 1, 91).await;
    f.hear("Lately", 5, 200).await;
    f.hear("Lately", 1, 89).await;
    f.reach("Halfway", 2, 40_000, f.now - DAY, false).await;
    for seed in ["1", "2", "3", "4"] {
        let mut row = f.rediscover(seed, 10).await;
        assert_eq!(row[0], "Forgotten", "ahead of anything unheard");
        row.sort();
        assert_eq!(row, ["Forgotten", "Two long sides", "Unheard"]);
    }
    assert_eq!(f.rediscover("1", 1).await, ["Forgotten"]);
}

#[tokio::test]
async fn an_album_that_just_arrived_is_not_rediscovered() {
    let mut f = Fixture::new(THREE).await;
    f.now -= 31 * DAY; // two months less a month and a day
    assert!(f.rediscover("s", 10).await.is_empty());
    f.now += 2 * DAY;
    assert_eq!(f.rediscover("s", 10).await.len(), 3);
}

#[tokio::test]
async fn rediscover_names_an_artist_once() {
    let f = Fixture::new(&[
        ("A", "One", 4, 5),
        ("A", "Two", 4, 5),
        ("A", "Three", 4, 5),
        ("B", "Four", 4, 5),
    ])
    .await;
    let row = f.rediscover("s", 10).await;
    assert_eq!(row.len(), 2, "{row:?}");
    assert!(row.contains(&"Four".to_string()));
}

/// A library that is mostly singles: they are passed over without being read
/// one by one, and the row still holds and counts exactly what it should.
#[tokio::test]
async fn singles_are_passed_over_in_bulk() {
    const SINGLES: usize = 500;
    let singles: Vec<(String, String)> = (0..SINGLES)
        .map(|n| (format!("Artist {n}"), format!("Single {n}")))
        .collect();
    let mut records: Vec<Record> = singles
        .iter()
        .map(|(artist, title)| (artist.as_str(), title.as_str(), 1, 3))
        .collect();
    // Artist 0 has a single, two albums and a long player of two tracks:
    // the single takes nobody's place, and the rest share one.
    records.extend([
        ("Artist 0", "First", 4, 5),
        ("Artist 0", "Second", 4, 5),
        ("Artist 0", "Sides", 2, 22),
        ("Artist 1", "Sides again", 2, 22),
        ("Somebody", "Third", 4, 5),
    ]);
    let f = Fixture::new(&records).await;
    let started = std::time::Instant::now();
    let row = music::rediscover(&f.db, &f.store, &f.libraries, USER, "s", page(0, 12), f.now)
        .await
        .unwrap();
    println!("{SINGLES} singles passed over in {:?}", started.elapsed());
    assert_eq!((row.total, row.albums.len()), (3, 3));
    let artists: std::collections::BTreeSet<_> =
        row.albums.iter().map(|(_, a)| &a.item.artist).collect();
    assert_eq!(artists.len(), 3, "one album each");
}

/// The row is a draw: the same all day, different tomorrow, unmoved by what
/// was played meanwhile, and favouring what was played most.
#[tokio::test]
async fn the_draw_is_stable_seeded_and_weighted() {
    let names: Vec<(String, String)> = (0..12)
        .map(|n| (format!("Artist {n}"), format!("Album {n:02}")))
        .collect();
    let records: Vec<Record> = names
        .iter()
        .map(|(artist, album)| (artist.as_str(), album.as_str(), 4, 5))
        .collect();
    let f = Fixture::new(&records).await;
    for (n, (_, album)) in names.iter().enumerate() {
        f.hear(album, if n == 0 { 8 } else { 1 }, 100).await;
    }
    let today = f.rediscover("today", 6).await;
    assert_eq!(f.rediscover("today", 6).await, today);
    assert_ne!(f.rediscover("tomorrow", 6).await, today);

    let mut first = 0;
    for seed in 0..60 {
        first += usize::from(f.rediscover(&seed.to_string(), 1).await == ["Album 00"]);
    }
    // 8 of 19 by weight; 1 in 12 if the weight did nothing.
    assert!(
        (14..=37).contains(&first),
        "drawn first {first} of 60 times"
    );

    f.hear(&today[2], 1, 0).await;
    let mut rest = today.clone();
    rest.remove(2);
    assert_eq!(f.rediscover("today", 6).await[..5], rest);
}

#[tokio::test]
async fn recent_lists_an_album_once_by_its_last_play() {
    let f = Fixture::new(THREE).await;
    f.hear("One", 1, 5).await;
    f.hear("Two", 1, 3).await;
    f.hear("One", 1, 1).await;
    let recent: Vec<_> = music::recent(&f.db, &f.store, &f.libraries, USER, ALL)
        .await
        .unwrap()
        .albums
        .into_iter()
        .map(|(_, a, at)| (a.item.title, at))
        .collect();
    assert_eq!(
        recent,
        [("One".into(), f.now - DAY), ("Two".into(), f.now - 3 * DAY)]
    );
    // Nothing is shown through a library the account cannot see.
    let none = music::recent(&f.db, &f.store, &[], USER, ALL)
        .await
        .unwrap();
    assert!(none.albums.is_empty() && none.total == 0);
}

/// Every selection can be read past its first page, and says how long it is.
#[tokio::test]
async fn selections_are_paged_and_counted() {
    let f = Fixture::new(&[
        ("A", "One", 4, 5),
        ("B", "Two", 4, 5),
        ("C", "Three", 4, 5),
        ("D", "Heard", 4, 5),
        ("E", "Single", 2, 4),
    ])
    .await;
    f.hear("Heard", 1, 100).await;
    let mut drawn = Vec::new();
    for offset in 0..5 {
        let row = music::rediscover(
            &f.db,
            &f.store,
            &f.libraries,
            USER,
            "s",
            page(offset, 1),
            f.now,
        )
        .await
        .unwrap();
        assert_eq!(row.total, 4, "a single is no part of the row");
        drawn.extend(row.albums.into_iter().map(|(_, a)| a.item.title));
    }
    assert_eq!(drawn, f.rediscover("s", 100).await);

    for (n, album) in ["One", "Two", "Three"].into_iter().enumerate() {
        f.hear(album, 1, n as i64).await;
        f.reach(album, 1, 40_000, f.now - n as i64, false).await;
    }
    for (offset, title) in ["One", "Two", "Three"].into_iter().enumerate() {
        let at = page(offset, 1);
        let row = music::unfinished(&f.db, &f.store, &f.libraries, USER, at)
            .await
            .unwrap();
        assert_eq!((row.total, row.albums.len()), (3, 1));
        assert_eq!(row.albums[0].album.item.title, title);
        let row = music::recent(&f.db, &f.store, &f.libraries, USER, at)
            .await
            .unwrap();
        assert_eq!((row.total, row.albums.len()), (4, 1));
        assert_eq!(row.albums[0].1.item.title, title);
    }
}
