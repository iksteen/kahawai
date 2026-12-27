//! User state belongs to the hub, keyed by mediadb's immutable parent or child ID.
//! Library membership is an access boundary, not part of a watch identity: the
//! same item in two permitted libraries shares state. The parent ID groups child
//! marks for season summaries. No FK points into mediadb, so losing a source or
//! deleting a library cannot erase history. User deletion does cascade.
//! Legacy user_item_state and its archived history are deliberately not imported.
//! Played is a boolean, never a count. Manual marks clear resume position; progress
//! updates it, and a nonzero report decides completion at 90%. Zero reports do not
//! change played/recency. Tracks retain completion, but no resume offset.
//! A series has no mark of its own: [`of_items`] works out whether it is watched
//! from its episodes each time it is read, because storing the answer would mean
//! correcting it on every import, deletion and renumbering, in another database.
//! `updated_ms` is when the row was last decided, in the milliseconds listening
//! is reported in: a coarser clock cannot say which of two things came last.
/// Existing atomic watch-operation bound, also used when capturing combined coverage.
pub const MAX_BATCH_ITEMS: usize = 2000;

use crate::music::now_ms;
use kahawai_mediadb::{ChildId, ChildPosition, LibraryItem, LibraryItemKind, Store};
use kahawai_sqlite::Database;
use serde::Serialize;
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};
use utoipa::ToSchema;

#[derive(Clone, Default, Serialize, ToSchema)]
pub struct WatchState {
    pub played: bool,
    pub resume_position_ms: Option<i64>,
    pub resume_duration_ms: Option<i64>,
}
pub async fn read(
    db: &Database,
    user: &str,
    ids: &[String],
) -> anyhow::Result<BTreeMap<String, WatchState>> {
    let rows = sqlx::query("SELECT item_id,position_ms,duration_ms,played FROM catalogue_watch_state WHERE user_id=? AND item_id IN (SELECT value FROM json_each(?))")
        .bind(user).bind(serde_json::to_string(ids)?).fetch_all(db).await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let played = r.get::<bool, _>("played");
            let position = r.get::<i64, _>("position_ms");
            (
                r.get("item_id"),
                WatchState {
                    played,
                    resume_position_ms: (!played && position > 0).then_some(position),
                    resume_duration_ms: r.get("duration_ms"),
                },
            )
        })
        .collect())
}
/// The state of a page of library items. A film's or album's is the row stored
/// for it. A series is played when all its episodes are (see
/// [`Store::finished_series`]), and never has a position to resume at.
///
/// Browsing waits for this (NFR-1), so the episodes looked up are only those of
/// series this user has finished at least one episode of.
pub async fn of_items(
    db: &Database,
    catalogue: &Store,
    user: &str,
    library: &str,
    items: &[LibraryItem],
) -> anyhow::Result<BTreeMap<String, WatchState>> {
    let (series, rest): (Vec<_>, Vec<_>) = items
        .iter()
        .partition(|i| i.kind == LibraryItemKind::Series);
    let ids = |items: Vec<&LibraryItem>| items.iter().map(|i| i.id.clone()).collect::<Vec<_>>();
    let mut states = if rest.is_empty() {
        BTreeMap::new()
    } else {
        read(db, user, &ids(rest)).await?
    };
    if !series.is_empty() {
        // One row per series here too; see finished_series.
        let rows = sqlx::query_as::<_, (String, String)>("SELECT parent_id,json_group_array(item_id) FROM catalogue_watch_state WHERE user_id=? AND played=1 AND parent_id IN (SELECT value FROM json_each(?)) GROUP BY parent_id")
            .bind(user).bind(serde_json::to_string(&ids(series))?).fetch_all(db).await?;
        let mut played = BTreeMap::new();
        for (parent, children) in rows {
            let positions: BTreeSet<_> = serde_json::from_str::<Vec<&str>>(&children)?
                .into_iter()
                .filter_map(|id| ChildId::parse(id).ok())
                .filter_map(|id| match id.position {
                    ChildPosition::Episode { season, episode } => Some((season, episode)),
                    _ => None,
                })
                .collect();
            played.insert(parent, positions);
        }
        for id in catalogue.finished_series(library, &played).await? {
            let state = WatchState {
                played: true,
                ..Default::default()
            };
            states.insert(id, state);
        }
    }
    Ok(states)
}
pub async fn mark(
    db: impl sqlx::SqliteExecutor<'_>,
    user: &str,
    parent: &str,
    ids: &[String],
    played: bool,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO catalogue_watch_state(user_id,item_id,parent_id,played,updated_ms) SELECT ?1,value,?2,?3,?5 FROM json_each(?4) WHERE 1 ON CONFLICT(user_id,item_id) DO UPDATE SET played=excluded.played,position_ms=0,updated_ms=excluded.updated_ms")
        .bind(user).bind(parent).bind(played).bind(serde_json::to_string(ids)?).bind(now_ms()).execute(db).await?;
    Ok(())
}
/// A track was heard to its end at `at_ms`. Unlike [`mark`], which is somebody
/// deciding now, this may be told long afterwards, so whatever was decided
/// since stands, and so does what was decided in that very millisecond.
pub async fn heard(
    db: impl sqlx::SqliteExecutor<'_>,
    user: &str,
    parent: &str,
    id: &str,
    at_ms: i64,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO catalogue_watch_state(user_id,item_id,parent_id,played,updated_ms) VALUES(?,?,?,1,?) ON CONFLICT(user_id,item_id) DO UPDATE SET played=1,position_ms=0,updated_ms=excluded.updated_ms WHERE excluded.updated_ms>catalogue_watch_state.updated_ms")
        .bind(user).bind(id).bind(parent).bind(at_ms).execute(db).await?;
    Ok(())
}

#[derive(Serialize)]
pub struct Progress {
    pub id: String,
    pub parent: String,
    pub position: u64,
    pub duration: Option<u64>,
    pub track: bool,
}
/// Write one session report atomically, including only members it actually visited.
pub async fn progress(db: &Database, user: &str, reports: &[Progress]) -> anyhow::Result<()> {
    let values: Vec<_> = reports.iter().map(|r| serde_json::json!({
        "id": r.id, "parent": r.parent,
        "position": if r.track { 0 } else { r.position.min(i64::MAX as u64) },
        "duration": r.duration.map(|d| d.min(i64::MAX as u64)),
        "played": r.duration.is_some_and(|d| d > 0 && u128::from(r.position) * 10 >= u128::from(d) * 9),
        "at_start": r.position == 0,
    })).collect();
    sqlx::query("INSERT INTO catalogue_watch_state(user_id,item_id,parent_id,position_ms,duration_ms,played,updated_ms)
        SELECT ?1,json_extract(value,'$.id'),json_extract(value,'$.parent'),json_extract(value,'$.position'),json_extract(value,'$.duration'),json_extract(value,'$.played'),?3 FROM json_each(?2) WHERE 1
        ON CONFLICT(user_id,item_id) DO UPDATE SET position_ms=excluded.position_ms,duration_ms=excluded.duration_ms,
        played=CASE WHEN json_extract((SELECT value FROM json_each(?2) WHERE json_extract(value,'$.id')=excluded.item_id),'$.at_start') THEN played ELSE excluded.played END,
        updated_ms=CASE WHEN json_extract((SELECT value FROM json_each(?2) WHERE json_extract(value,'$.id')=excluded.item_id),'$.at_start') THEN updated_ms ELSE excluded.updated_ms END")
        .bind(user).bind(serde_json::to_string(&values)?).bind(now_ms()).execute(db).await?;
    Ok(())
}
