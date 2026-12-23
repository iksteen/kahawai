//! What an account has listened to, and the two rows a home screen makes of it.
//!
//! `catalogue_watch_state` answers "played or not" and nothing else about a
//! track, on purpose. Music needs two more facts, kept here and keyed, like
//! those, by mediadb's immutable identities with no foreign key into it: a
//! lost source must not erase history. User deletion cascades.
//!
//! * `music_plays` has a row per finished listen. The client makes the ID, so
//!   a phone that reports an offline afternoon twice counts it once.
//! * `music_album_progress` has each client's last marker per album: the track
//!   and position to resume. `finished` keeps the row, because its time is what
//!   stops an older offline report from bringing the album back.
//!
//! Every event carries the time it HAPPENED, and arrives in any order: a late
//! play is history, and marks its track played only where nobody has decided
//! otherwise since.
//!
//! What moves a marker is ordered twice, because clocks answer only half of
//! it. One client's own events are ordered by the number it gives them, which
//! neither a wrong clock nor one being set right can disturb: a row keeps the
//! highest seen, and anything not above it is a repeat or was overtaken.
//! Between clients the newest time wins, and a clock running ahead is held to
//! the hub's own, or one bad report would outrank every later one. At one
//! instant a finished marker wins, then the later position.
//!
//! Which client wins is worked out when it is asked, and never stored: a
//! client that sets its clock back takes its own marker down with it, and the
//! one that had lost to it has to be there still.
//!
//! # Continue
//!
//! Unfinished markers, newest first. Only listening to an album *as an album*
//! writes one: the client reports progress after 30 seconds of an album queue,
//! never for a single track or a shuffle, since only it knows which it is
//! playing. Nothing else moves a marker, so an album left halfway waits
//! through any amount of other music. A marker whose track has gone resumes at
//! the start of the next track that exists, and vanishes when none does.
//!
//! # Rediscover
//!
//! Albums played before and not within [`FORGOTTEN_MS`], drawn with
//! probability proportional to how many times each was heard through; then,
//! while there is room, albums never played that arrived over [`SETTLED_MS`]
//! ago. One per artist, no singles, and nothing that is in Continue. The draw
//! depends on a seed and the album alone, so a row keeps its members all day
//! and playing one album does not reshuffle the others.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use kahawai_mediadb as m;
use kahawai_sqlite::Database;
use serde::Deserialize;
use sqlx::Row;
use utoipa::ToSchema;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const FORGOTTEN_MS: i64 = 90 * DAY_MS;
const SETTLED_MS: i64 = 30 * DAY_MS;
/// A release this small in both senses is a single.
const SINGLE_TRACKS: i64 = 3;
const SINGLE_MS: u64 = 20 * 60 * 1000;

/// The most events one report may carry.
pub const MAX_EVENTS: usize = 500;

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ListeningEvent {
    /// A track was heard to at least 90 percent.
    Play {
        /// Made by the client, unique per listen. A repeat is ignored.
        id: String,
        track_id: String,
        /// Unix milliseconds when it finished.
        at_ms: i64,
    },
    /// An album being played as an album reached this point.
    Progress {
        track_id: String,
        position_ms: i64,
        /// Unix milliseconds when the player was there.
        at_ms: i64,
        /// The client's own count of its `progress` and `dismiss` events, one
        /// for both: each new event is higher than the last, whatever the
        /// clock says, and a retry repeats its number. Keep it with
        /// `client_id` across restarts. One that starts over is answered 204
        /// and its positions ignored until it passes the highest seen; a
        /// client that lost its count needs a new `client_id`.
        seq: i64,
        /// The album's last track finished: nothing is left to resume.
        #[serde(default)]
        finished: bool,
    },
    /// The listener took an album out of the ones to continue. It returns
    /// when it is played again.
    Dismiss {
        album_id: String,
        /// Unix milliseconds when they did.
        at_ms: i64,
        /// From the same count as `progress`, under the same rules.
        seq: i64,
    },
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The album a track ID belongs to, or `None` when it is no track's.
fn album_of(track: &str) -> Option<String> {
    let id = m::ChildId::parse(track).ok()?;
    match id.position {
        m::ChildPosition::Episode { .. } => None,
        _ => Some(id.parent),
    }
}

/// Which event of a report is malformed, for the caller to name.
#[derive(Debug, thiserror::Error)]
#[error("event {index}: {reason}")]
pub struct BadEvent {
    pub index: usize,
    pub reason: &'static str,
}

/// Where an album was left, as one event tells it.
struct Marker<'a> {
    album: &'a str,
    /// Empty for a dismissal, which is never resumed.
    track: &'a str,
    position_ms: i64,
    at_ms: i64,
    seq: i64,
    finished: bool,
}

/// Apply one client's report, whole or not at all.
pub async fn record(
    db: &Database,
    user: &str,
    client: &str,
    events: &[ListeningEvent],
    now: i64,
) -> Result<()> {
    let mut tx = db.begin().await?;
    for (index, event) in events.iter().enumerate() {
        let bad = |reason| BadEvent { index, reason };
        let track_album = |id: &str| album_of(id).ok_or(bad("track_id is not a music track"));
        match event {
            ListeningEvent::Play {
                id,
                track_id,
                at_ms,
            } => {
                if id.is_empty() || id.len() > 64 {
                    return Err(bad("id must be 1 to 64 characters").into());
                }
                let album = track_album(track_id)?;
                let at = (*at_ms).min(now);
                let new = sqlx::query(
                    "INSERT INTO music_plays(user_id,id,track_id,album_id,played_at_ms)
                     VALUES(?,?,?,?,?) ON CONFLICT DO NOTHING",
                )
                .bind(user)
                .bind(id)
                .bind(track_id)
                .bind(&album)
                .bind(at)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if new > 0 {
                    crate::watch::heard(&mut *tx, user, &album, track_id, at).await?;
                }
            }
            ListeningEvent::Progress {
                track_id,
                position_ms,
                at_ms,
                seq,
                finished,
            } => {
                if *position_ms < 0 {
                    return Err(bad("position_ms is negative").into());
                }
                let marker = Marker {
                    album: &track_album(track_id)?,
                    track: track_id,
                    position_ms: *position_ms,
                    at_ms: (*at_ms).min(now),
                    seq: *seq,
                    finished: *finished,
                };
                place(&mut tx, user, client, marker).await?;
            }
            ListeningEvent::Dismiss {
                album_id,
                at_ms,
                seq,
            } => {
                if ulid::Ulid::from_string(album_id).is_err() {
                    return Err(bad("album_id is not an album").into());
                }
                // Written even where there is no marker: progress from before
                // it may still be on its way from another device.
                let marker = Marker {
                    album: album_id,
                    track: "",
                    position_ms: 0,
                    at_ms: (*at_ms).min(now),
                    seq: *seq,
                    finished: true,
                };
                place(&mut tx, user, client, marker).await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Keep a client's marker for an album, unless it has said something later.
async fn place(
    tx: &mut sqlx::SqliteConnection,
    user: &str,
    client: &str,
    m: Marker<'_>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO music_album_progress
            (user_id,album_id,client_id,seq,track_id,position_ms,at_ms,finished)
         VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(user_id,album_id,client_id) DO UPDATE SET
         seq=excluded.seq,track_id=excluded.track_id,position_ms=excluded.position_ms,
         at_ms=excluded.at_ms,finished=excluded.finished
         WHERE excluded.seq>music_album_progress.seq",
    )
    .bind(user)
    .bind(m.album)
    .bind(client)
    .bind(m.seq)
    .bind(m.track)
    .bind(m.position_ms)
    .bind(m.at_ms)
    .bind(m.finished)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

pub struct Resume {
    pub library: String,
    pub album: m::Album,
    pub track_id: String,
    pub position_ms: i64,
    pub at_ms: i64,
}

/// The part of a row a request asked for, and how long the whole row is.
pub struct Selection<T> {
    pub albums: Vec<T>,
    pub total: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct Page {
    pub offset: usize,
    pub limit: usize,
}

/// Every album with something to play, through the first of `libraries` that
/// holds it: an album in two libraries is one album.
async fn shelf(
    store: &m::Store,
    libraries: &[String],
) -> Result<BTreeMap<String, (String, m::AlbumBrief)>> {
    let mut briefs = BTreeMap::new();
    for library in libraries {
        for brief in store.album_briefs(library).await? {
            briefs
                .entry(brief.id.clone())
                .or_insert((library.clone(), brief));
        }
    }
    Ok(briefs)
}

/// An album with its tracks, or `None` when it went since it was listed.
async fn read(store: &m::Store, library: &str, id: &str) -> Result<Option<m::Album>> {
    match store.album(library, id).await {
        Ok(album) if album.tracks.is_empty() => Ok(None),
        Ok(album) => Ok(Some(album)),
        Err(e) if e.is::<m::NotFound>() => Ok(None),
        Err(e) => Err(e),
    }
}

pub async fn unfinished(
    db: &Database,
    store: &m::Store,
    libraries: &[String],
    user: &str,
    page: Page,
) -> Result<Selection<Resume>> {
    let mut albums = resumable(db, store, libraries, user).await?;
    let total = albums.len();
    albums.drain(..page.offset.min(total));
    albums.truncate(page.limit);
    Ok(Selection { albums, total })
}

/// Every album Continue has to offer, newest first. A marker alone does not
/// make one: whether there is a track left to resume is what decides. Few
/// albums are ever unfinished, so reading each is cheaper than a look at the
/// whole shelf.
async fn resumable(
    db: &Database,
    store: &m::Store,
    libraries: &[String],
    user: &str,
) -> Result<Vec<Resume>> {
    let rows = sqlx::query(
        "SELECT album_id,track_id,position_ms,at_ms FROM (
            SELECT *,ROW_NUMBER() OVER (PARTITION BY album_id
                ORDER BY at_ms DESC,finished DESC,position_ms DESC,client_id) AS place
            FROM music_album_progress WHERE user_id=?)
         WHERE place=1 AND finished=0 ORDER BY at_ms DESC,album_id",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    let mut albums = Vec::new();
    for row in rows {
        for library in libraries {
            let Some(album) = read(store, library, row.get("album_id")).await? else {
                continue;
            };
            let saved: String = row.get("track_id");
            if let Some((track_id, position_ms)) = resume_at(&album, &saved, row.get("position_ms"))
            {
                albums.push(Resume {
                    library: library.clone(),
                    album,
                    track_id,
                    position_ms,
                    at_ms: row.get("at_ms"),
                });
            }
            break;
        }
    }
    Ok(albums)
}

fn resume_at(album: &m::Album, saved: &str, position_ms: i64) -> Option<(String, i64)> {
    if album.tracks.iter().any(|t| t.child.id == saved) {
        return Some((saved.to_owned(), position_ms));
    }
    let gone = m::ChildId::parse(saved).ok()?.position;
    album
        .tracks
        .iter()
        .find(|t| t.child.position.track_order() > gone.track_order())
        .map(|t| (t.child.id.clone(), 0))
}

/// Albums by when they were last played, newest first.
pub async fn recent(
    db: &Database,
    store: &m::Store,
    libraries: &[String],
    user: &str,
    page: Page,
) -> Result<Selection<(String, m::Album, i64)>> {
    let shelf = shelf(store, libraries).await?;
    let mut rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT album_id,MAX(played_at_ms) AS at FROM music_plays WHERE user_id=?
         GROUP BY album_id ORDER BY at DESC,album_id",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    rows.retain(|(id, _)| shelf.contains_key(id));
    let total = rows.len();
    let mut albums = Vec::new();
    for (id, at) in rows.into_iter().skip(page.offset).take(page.limit) {
        let library = &shelf[&id].0;
        if let Some(album) = read(store, library, &id).await? {
            albums.push((library.clone(), album, at));
        }
    }
    Ok(Selection { albums, total })
}

struct Heard {
    plays: i64,
    last_ms: i64,
}

/// The order albums are considered in: forgotten ones by weighted draw, then
/// unheard ones by a plain one. Pure, so the rule can be tested whole.
fn candidates<'a>(
    briefs: impl IntoIterator<Item = &'a m::AlbumBrief>,
    heard: &HashMap<String, Heard>,
    seed: &str,
    now: i64,
) -> Vec<&'a m::AlbumBrief> {
    let mut forgotten = Vec::new();
    let mut unheard = Vec::new();
    for brief in briefs {
        // In (0, 1], the same for one seed and album whatever else is there.
        let draw = {
            use sha2::Digest;
            let hash = sha2::Sha256::digest(format!("{seed}:{}", brief.id));
            let n = u64::from_be_bytes(hash[..8].try_into().unwrap());
            (n as f64 + 1.0) / (u64::MAX as f64 + 1.0)
        };
        match heard.get(&brief.id) {
            Some(h) if h.last_ms < now - FORGOTTEN_MS => {
                // Weighted sampling without replacement (Efraimidis and
                // Spirakis, 2006): order by draw^(1/weight), highest first.
                // The weight is whole listens, or a double album would count
                // for two.
                let weight = h.plays as f64 / brief.tracks.max(1) as f64;
                forgotten.push((-draw.ln() / weight, brief));
            }
            Some(_) => {}
            None => {
                let arrived = ulid::Ulid::from_string(&brief.newest)
                    .map_or(i64::MAX, |u| u.timestamp_ms() as i64);
                if arrived < now - SETTLED_MS {
                    unheard.push((draw, brief));
                }
            }
        }
    }
    for list in [&mut forgotten, &mut unheard] {
        list.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));
    }
    forgotten
        .into_iter()
        .chain(unheard)
        .map(|(_, brief)| brief)
        .collect()
}

pub async fn rediscover(
    db: &Database,
    store: &m::Store,
    libraries: &[String],
    user: &str,
    seed: &str,
    page: Page,
    now: i64,
) -> Result<Selection<(String, m::Album)>> {
    let shelf = shelf(store, libraries).await?;
    let continuing: BTreeSet<String> = resumable(db, store, libraries, user)
        .await?
        .into_iter()
        .map(|r| r.album.item.id)
        .collect();
    let heard = sqlx::query(
        "SELECT album_id,COUNT(*) AS plays,MAX(played_at_ms) AS last FROM music_plays
         WHERE user_id=? GROUP BY album_id",
    )
    .bind(user)
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|r| {
        let heard = Heard {
            plays: r.get("plays"),
            last_ms: r.get("last"),
        };
        (r.get("album_id"), heard)
    })
    .collect();

    // How long the ones small enough to be a single are: a question about half
    // the shelf in a library of singles, so not one to ask album by album.
    let mut small: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (library, brief) in shelf.values() {
        if brief.tracks <= SINGLE_TRACKS {
            small.entry(library).or_default().push(&brief.id);
        }
    }
    let mut lengths = HashMap::new();
    for (library, ids) in small {
        lengths.extend(store.album_lengths(library, &ids).await?);
    }
    let is_single = |brief: &m::AlbumBrief| {
        brief.tracks <= SINGLE_TRACKS && lengths.get(&brief.id).is_none_or(|ms| *ms < SINGLE_MS)
    };

    let mut chosen = Vec::new();
    let mut artists = BTreeSet::new();
    for brief in candidates(shelf.values().map(|(_, b)| b), &heard, seed, now) {
        // An album nobody is credited for shares its artist with no one.
        let repeated = brief.artist.as_ref().is_some_and(|a| artists.contains(a));
        if continuing.contains(&brief.id) || repeated || is_single(brief) {
            continue;
        }
        artists.extend(brief.artist.clone());
        chosen.push((&shelf[&brief.id].0, &brief.id));
    }
    let total = chosen.len();
    let mut albums = Vec::new();
    for (library, id) in chosen.into_iter().skip(page.offset).take(page.limit) {
        if let Some(album) = read(store, library, id).await? {
            albums.push((library.clone(), album));
        }
    }
    Ok(Selection { albums, total })
}
