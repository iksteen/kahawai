//! Albums with their tracks and files, for a client that keeps its own index.
//!
//! The same identities the child list serves, read an album at a time: a
//! player that syncs a library wants every track with its duration, loudness
//! and file version, and asking per track costs tens of thousands of requests.
use crate::children::Snapshot;
use crate::*;
use anyhow::{Result, ensure};
use sqlx::Connection;

/// The most albums one page may hold.
pub const MAX_ALBUM_PAGE: u32 = 200;

#[derive(Debug, Clone)]
pub struct AlbumTrack {
    pub child: LibraryChild,
    /// The rendition playback tries first.
    pub file: FileInfo,
}
#[derive(Debug, Clone)]
pub struct Album {
    pub item: LibraryItem,
    /// In album order. A track whose file is not probed yet, or that is split
    /// over several files, has nothing to play as one file and is left out.
    pub tracks: Vec<AlbumTrack>,
}
/// Albums in identity order, and where the next page starts if there is one.
#[derive(Debug, Clone)]
pub struct AlbumPage {
    pub albums: Vec<Album>,
    pub next: Option<String>,
}
/// What choosing between albums needs, without reading any of them.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct AlbumBrief {
    pub id: String,
    pub artist: Option<String>,
    /// The newest accessible copy; its ULID is when the album arrived.
    pub newest: String,
    /// As many as [`Album::tracks`] holds, and never zero.
    pub tracks: i64,
}

impl ChildPosition {
    /// Album order, comparable between a position that exists and one that no
    /// longer does. Unnumbered tracks follow the numbered ones of every disc,
    /// as the child list shows them.
    pub fn track_order(&self) -> (bool, Option<u32>, u32, &str) {
        match self {
            Self::Track { disc, track } => (false, *disc, *track, ""),
            Self::UnnumberedTrack { disc, entry_id } => (true, *disc, 0, entry_id),
            Self::Episode { season, episode } => (false, *season, *episode, ""),
        }
    }
}

async fn read_album(c: &mut sqlx::SqliteConnection, library: &str, id: &str) -> Result<Album> {
    let snapshot = Snapshot::read(c, library, id).await?;
    ensure!(
        snapshot.parent().kind == LibraryItemKind::Album,
        crate::NotFound
    );
    let mut files = std::collections::BTreeMap::new();
    for copy in &snapshot.parent().copy_ids {
        let rows = sqlx::query(
            "SELECT e.id AS entry_id,f.*,r.token FROM media_entries e
             JOIN media_parts p ON p.entry_id=e.id JOIN files f ON f.id=p.file_id
             JOIN collection_roots r ON r.id=f.root_id WHERE e.item_id=? AND e.kind='track'
             AND f.size IS NOT NULL AND f.media_json IS NOT NULL
             AND NOT EXISTS(SELECT 1 FROM media_parts o WHERE o.entry_id=e.id AND o.ordinal<>1)",
        )
        .bind(copy)
        .fetch_all(&mut *c)
        .await?;
        for row in rows {
            use sqlx::Row;
            files.insert(
                row.get::<String, _>("entry_id"),
                crate::children::file_info(&row, copy)?,
            );
        }
    }
    let mut tracks = Vec::new();
    for position in snapshot.track_positions() {
        let (child, entries) = snapshot.resolve(position)?;
        if let Some(file) = entries.iter().find_map(|e| files.remove(&e.id)) {
            tracks.push(AlbumTrack { child, file });
        }
    }
    tracks.sort_by(|a, b| {
        a.child
            .position
            .track_order()
            .cmp(&b.child.position.track_order())
    });
    Ok(Album {
        item: snapshot.into_parent(),
        tracks,
    })
}

impl Store {
    pub async fn album(&self, library: &str, id: &str) -> Result<Album> {
        let mut c = self.db.read_pool().acquire().await?;
        let mut tx = c.begin().await?;
        let album = read_album(&mut tx, library, id).await?;
        tx.commit().await?;
        Ok(album)
    }

    /// Up to `limit` albums after `after`, by identity: the one order that a
    /// retitled or rescanned album does not move in, so a sync that pages
    /// while the library changes neither skips nor repeats.
    pub async fn album_page(
        &self,
        library: &str,
        after: Option<&str>,
        limit: u32,
    ) -> Result<AlbumPage> {
        ensure!(
            (1..=MAX_ALBUM_PAGE).contains(&limit),
            "invalid album page size"
        );
        let mut c = self.db.read_pool().acquire().await?;
        let mut tx = c.begin().await?;
        let mut ids: Vec<String> = sqlx::query_scalar(
            "SELECT w.id FROM library_items w WHERE w.media_type='music' AND w.id>? AND EXISTS(
                SELECT 1 FROM collection_items i JOIN library_collections lc ON lc.collection_id=i.collection_id
                WHERE i.library_item_id=w.id AND lc.library_id=?) ORDER BY w.id LIMIT ?",
        )
        .bind(after.unwrap_or(""))
        .bind(library)
        // One more than asked for: a full page says nothing about another.
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        let more = ids.len() > limit as usize;
        ids.truncate(limit as usize);
        let next = ids.last().filter(|_| more).cloned();
        let mut albums = Vec::with_capacity(ids.len());
        for id in ids {
            albums.push(read_album(&mut tx, library, &id).await?);
        }
        tx.commit().await?;
        Ok(AlbumPage { albums, next })
    }

    /// Every album of a library that has a track to play, by identity.
    pub async fn album_briefs(&self, library: &str) -> Result<Vec<AlbumBrief>> {
        Ok(sqlx::query_as(
            "SELECT i.library_item_id AS id,MIN(i.artist) AS artist,MAX(i.id) AS newest,
                COUNT(DISTINCT CASE WHEN e.track IS NULL THEN e.id
                    ELSE COALESCE(e.disc,0)||':'||e.track END) AS tracks
             FROM library_collections lc JOIN collection_items i ON i.collection_id=lc.collection_id
             JOIN media_entries e ON e.item_id=i.id AND e.kind='track'
             JOIN media_parts p ON p.entry_id=e.id JOIN files f ON f.id=p.file_id
             WHERE lc.library_id=?
             AND f.size IS NOT NULL AND f.media_json IS NOT NULL
             AND NOT EXISTS(SELECT 1 FROM media_parts o WHERE o.entry_id=e.id AND o.ordinal<>1)
             GROUP BY i.library_item_id ORDER BY i.library_item_id",
        )
        .bind(library)
        .fetch_all(self.db.read_pool())
        .await?)
    }

    /// How long each of these albums plays, by the renditions
    /// [`Album::tracks`] would hold. An album with none is not in the answer.
    pub async fn album_lengths(
        &self,
        library: &str,
        albums: &[&str],
    ) -> Result<std::collections::HashMap<String, u64>> {
        // Of two files for one track the first by identity plays, as in
        // `occurrence::read_entries`. A music album is always a single copy,
        // so there is no order of copies to follow (`library::identity`).
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "WITH renditions AS (
                SELECT i.library_item_id AS album,json_extract(f.media_json,'$.duration_ms') AS ms,
                    ROW_NUMBER() OVER (
                        PARTITION BY i.library_item_id,e.disc,e.track,CASE WHEN e.track IS NULL THEN e.id END
                        ORDER BY e.id) AS choice
                FROM collection_items i JOIN library_collections lc ON lc.collection_id=i.collection_id
                JOIN media_entries e ON e.item_id=i.id AND e.kind='track'
                JOIN media_parts p ON p.entry_id=e.id JOIN files f ON f.id=p.file_id
                WHERE lc.library_id=? AND i.library_item_id IN (SELECT value FROM json_each(?))
                AND f.size IS NOT NULL AND f.media_json IS NOT NULL
                AND NOT EXISTS(SELECT 1 FROM media_parts o WHERE o.entry_id=e.id AND o.ordinal<>1))
             SELECT album,COALESCE(SUM(ms),0) FROM renditions WHERE choice=1 GROUP BY album",
        )
        .bind(library)
        .bind(serde_json::to_string(albums)?)
        .fetch_all(self.db.read_pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, ms)| (id, ms.max(0) as u64))
            .collect())
    }
}
