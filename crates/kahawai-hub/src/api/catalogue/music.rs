//! Albums as a music player wants them: with their tracks. The index a client
//! syncs is a form of catalogue search; the rows made from an account's
//! listening are feeds. The listening rules are in `crate::music`; library
//! grants are applied here, to every read.
use super::*;
use crate::music::{self, Page};

#[derive(Serialize, ToSchema)]
pub struct MusicTrack {
    id: String,
    disc: Option<u32>,
    track: Option<u32>,
    title: String,
    artist: Option<String>,
    duration_ms: Option<u64>,
    /// Changes when the file does. A cached or downloaded copy made from
    /// another version is not this track's audio.
    version: String,
    size: u64,
    codec: Option<String>,
    sample_rate: Option<u32>,
    channels: Option<u32>,
    replay_gain: Option<kahawai_core::media::ReplayGain>,
}

#[derive(Serialize, ToSchema)]
pub struct MusicAlbum {
    id: String,
    title: String,
    artist: Option<String>,
    year: Option<i32>,
    genres: Vec<String>,
    /// Unix milliseconds when the album arrived.
    added_ms: Option<u64>,
    tracks: Vec<MusicTrack>,
}

impl From<m::Album> for MusicAlbum {
    fn from(album: m::Album) -> Self {
        let tracks = album
            .tracks
            .into_iter()
            .map(|m::AlbumTrack { child, file }| {
                let (disc, track) = match child.position {
                    m::ChildPosition::Track { disc, track } => (disc, Some(track)),
                    m::ChildPosition::UnnumberedTrack { disc, .. } => (disc, None),
                    m::ChildPosition::Episode { .. } => (None, None),
                };
                let version = crate::sessions::catalogue::file_version(&file);
                let info = file.media.unwrap_or_default();
                let audio = info.audio.into_iter().next();
                MusicTrack {
                    id: child.id,
                    disc,
                    track,
                    title: child.title,
                    artist: child.artist,
                    duration_ms: info.duration_ms,
                    version,
                    size: file.size.unwrap_or(0),
                    sample_rate: audio.as_ref().map(|a| a.sample_rate),
                    channels: audio.as_ref().map(|a| a.channels),
                    codec: audio.map(|a| a.codec),
                    replay_gain: info.replay_gain,
                }
            })
            .collect();
        Self {
            added_ms: album
                .item
                .copy_ids
                .iter()
                .max()
                .and_then(|id| ulid::Ulid::from_string(id).ok())
                .map(|id| id.timestamp_ms()),
            id: album.item.id,
            title: album.item.title,
            artist: album.item.artist,
            year: album.item.year,
            genres: album.item.metadata.description.genres.unwrap_or_default(),
            tracks,
        }
    }
}

/// A page of a library's albums with their tracks, in identity order.
#[derive(Serialize, ToSchema)]
pub struct AlbumIndex {
    albums: Vec<MusicAlbum>,
    /// Pass as `after` for the next page; null on the last one.
    next: Option<String>,
}

/// `include=tracks`: what a client that keeps its own copy of a library pages
/// through. Its own answer and not a flag on [`CatalogueItem`], whose watch
/// state would change a page's ETag with every track played.
pub(super) async fn album_index(
    s: &AppState,
    claims: &crate::auth::Claims,
    q: &SearchQuery,
    headers: &axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let bad = |message: &'static str| ApiError::new(ErrorCode::BadRequest, message);
    if q.include.as_deref() != Some("tracks") {
        return Err(bad(match q.include {
            Some(_) => "include can only be tracks",
            None => "after needs include=tracks",
        }));
    }
    if q.kinds.as_deref() != Some("items") || q.sort.as_deref() != Some("id") {
        return Err(bad("include=tracks needs kinds=items and sort=id"));
    }
    if q.q.is_some() || q.artist.is_some() || q.offset.is_some() {
        return Err(bad(
            "include=tracks lists a whole library: page it with after, not q, artist or offset",
        ));
    }
    let id = match q.libraries.as_deref() {
        Some(id) if !id.contains(',') => id,
        _ => return Err(bad("include=tracks needs one library")),
    };
    let limit = search_limit(q.limit)?;
    visible(s, claims, id).await?;
    let catalogue = s.registry.catalogue();
    let library = catalogue
        .libraries()
        .await
        .map_err(internal)?
        .into_iter()
        .find(|l| l.id == id)
        .ok_or_else(|| hidden("library"))?;
    if library.media_type != m::MediaType::Music {
        return Err(bad("include=tracks needs a music library"));
    }
    let page = catalogue
        .album_page(id, q.after.as_deref(), limit)
        .await
        .map_err(store_error)?;
    let answer = CatalogueSearch {
        libraries: vec![LibraryHits {
            library: library.into(),
            items: None,
            artists: None,
            tracks: None,
            albums: Some(AlbumIndex {
                albums: page.albums.into_iter().map(MusicAlbum::from).collect(),
                next: page.next,
            }),
        }],
    };
    let body = serde_json::to_vec(&answer).map_err(internal)?;
    let etag = {
        use sha2::Digest;
        let hash = sha2::Sha256::digest(&body);
        format!("\"{}\"", data_encoding::BASE64URL_NOPAD.encode(&hash[..16]))
    };
    let held = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        // Weak comparison: a compressing layer or proxy marks the tag `W/`.
        .is_some_and(|v| {
            v.split(',')
                .any(|t| t.trim().trim_start_matches("W/") == etag)
        });
    let head = [(axum::http::header::ETAG, etag)];
    Ok(if held {
        (StatusCode::NOT_MODIFIED, head).into_response()
    } else {
        let json = [(axum::http::header::CONTENT_TYPE, "application/json")];
        (head, json, body).into_response()
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FeedKind {
    /// Albums stopped partway, newest first, with where to resume.
    ContinueListening,
    /// Albums by their last finished track, newest first. Not what was
    /// recently added, which is a catalogue search sorted by `-added`.
    RecentlyPlayed,
    /// Albums worth returning to: not played for 90 days, favouring those
    /// played most, then in the library for 30 days and never played.
    Rediscover,
}
#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct FeedQuery {
    kind: FeedKind,
    /// Only what this library holds; every library the viewer may see when
    /// absent.
    library: Option<String>,
    offset: Option<u32>,
    /// 1 to 200; 12 when absent.
    limit: Option<u32>,
    /// With `kind=rediscover` only: the same seed draws the same albums. The
    /// UTC date when absent; send another for a fresh draw.
    seed: Option<String>,
}
#[derive(Serialize, ToSchema)]
pub struct ResumePoint {
    track_id: String,
    position_ms: i64,
    /// Unix milliseconds when the listener was there.
    at_ms: i64,
}
#[derive(Serialize, ToSchema)]
pub struct FeedAlbum {
    library_id: String,
    album: MusicAlbum,
    /// With `kind=continue-listening`.
    resume: Option<ResumePoint>,
    /// Unix milliseconds of the last finished track, with
    /// `kind=recently-played`.
    played_ms: Option<i64>,
}
#[derive(Serialize, ToSchema)]
pub struct FeedAlbums {
    albums: Vec<FeedAlbum>,
    total: usize,
    offset: u32,
    limit: u32,
}

/// Albums chosen by an account's own listening
///
/// One selection per request, so a slow one holds up nothing else. An album
/// in several libraries is listed once.
#[utoipa::path(get,path="/api/v1/catalogue/feeds",tag="Catalogue",security(("bearer_auth"=[])),params(FeedQuery),responses(
    (status=200,body=FeedAlbums),
    (status=400,body=ApiErrorBody),
    (status=404,body=ApiErrorBody)))]
pub(in crate::api) async fn catalogue_feeds(
    State(s): State<AppState>,
    ApiQuery(q): ApiQuery<FeedQuery>,
    axum::Extension(claims): axum::Extension<crate::auth::Claims>,
) -> Result<Json<FeedAlbums>, ApiError> {
    let (offset, limit) = (q.offset.unwrap_or(0), q.limit.unwrap_or(12));
    let bad = |message: &'static str| ApiError::new(ErrorCode::BadRequest, message);
    if !(1..=200).contains(&limit) {
        return Err(bad("limit must be between 1 and 200"));
    }
    if q.seed.is_some() && q.kind != FeedKind::Rediscover {
        return Err(bad("seed needs kind=rediscover"));
    }
    let libraries = feeds::feed_libraries(&s, &claims, q.library.as_deref())
        .await?
        .into_iter()
        .filter(|l| l.media_type == m::MediaType::Music)
        .map(|l| l.id)
        .collect::<Vec<_>>();
    let page = Page {
        offset: offset as usize,
        limit: limit as usize,
    };
    let (db, store) = (s.registry.db(), s.registry.catalogue());
    let listed = |library_id, album: m::Album| FeedAlbum {
        library_id,
        album: album.into(),
        resume: None,
        played_ms: None,
    };
    let (albums, total) = match q.kind {
        FeedKind::ContinueListening => {
            let row = music::unfinished(db, store, &libraries, &claims.sub, page)
                .await
                .map_err(internal)?;
            let resumed = row.albums.into_iter().map(|r| FeedAlbum {
                resume: Some(ResumePoint {
                    track_id: r.track_id,
                    position_ms: r.position_ms,
                    at_ms: r.at_ms,
                }),
                ..listed(r.library, r.album)
            });
            (resumed.collect(), row.total)
        }
        FeedKind::RecentlyPlayed => {
            let row = music::recent(db, store, &libraries, &claims.sub, page)
                .await
                .map_err(internal)?;
            let played = row
                .albums
                .into_iter()
                .map(|(library, album, at)| FeedAlbum {
                    played_ms: Some(at),
                    ..listed(library, album)
                });
            (played.collect(), row.total)
        }
        FeedKind::Rediscover => {
            let now = music::now_ms();
            let seed = q
                .seed
                .unwrap_or_else(|| (now / (24 * 60 * 60 * 1000)).to_string());
            let row = music::rediscover(db, store, &libraries, &claims.sub, &seed, page, now)
                .await
                .map_err(internal)?;
            let drawn = row.albums.into_iter().map(|(l, album)| listed(l, album));
            (drawn.collect(), row.total)
        }
    };
    Ok(Json(FeedAlbums {
        albums,
        total,
        offset,
        limit,
    }))
}
