//! One music track as one file, at the quality the listener chose (HUB-19).
use super::*;
use crate::sessions::{CataloguePlayback, Quality, SourceOffline};

/// What was delivered, since it can differ from what was asked for: `original`,
/// or `opus-` and the bitrate.
pub(crate) const DELIVERED: &str = "x-kahawai-audio";

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct AudioQuery {
    /// `original` (the default), or an Opus bitrate in kbit/s: `320`, `256`,
    /// `192`, `128` or `96`.
    quality: Option<String>,
    /// True when saving the track rather than playing it: the work waits its
    /// turn behind listeners.
    #[serde(default)]
    download: bool,
}

/// A music file's type, among those the contract lists: an MP4 that holds a
/// song is not a video.
fn audio_type(container: Option<&str>) -> &'static str {
    match content_type(container) {
        "video/mp4" => "audio/mp4",
        audio if audio.starts_with("audio/") => audio,
        _ => "application/octet-stream",
    }
}

/// Fetch a track's audio
///
/// The whole track as one file with a known length and byte ranges, so it can
/// be sought, cached and joined to the next without a gap. `original` is the
/// file on disk. Anything else is Opus in MP4, readable while it is encoded,
/// except that a source at most a tenth over the bitrate is sent as it is. The
/// account's bandwidth cap has no such margin and holds the whole file, index
/// and tags included: the best quality that averages under it is sent, so a
/// cap of 128 gets `opus-96`, and the track is refused where none does.
/// `X-Kahawai-Audio` states what was delivered. No playback session is opened:
/// report listening to `/api/v1/playback/listening-events`.
#[utoipa::path(
    get, path = "/api/v1/catalogue/libraries/{id}/items/{item_id}/audio", tag = "Playback media",
    security(("bearer_auth" = []), ("media_token" = [])),
    params(
        ("id" = String, Path),
        ("item_id" = String, Path),
        AudioQuery,
        ("range" = Option<String>, Header, description = "One byte range"),
        ("if-range" = Option<String>, Header, description = "The ETag of the copy being resumed: another file version or quality is sent whole")
    ),
    responses(
        (status = 200, description = "The whole file", content(
        (Vec<u8> = "audio/mp4"),
        (Vec<u8> = "audio/flac"),
        (Vec<u8> = "audio/mpeg"),
        (Vec<u8> = "audio/ogg"),
        (Vec<u8> = "audio/wav"),
        (Vec<u8> = "application/octet-stream")), headers(
            ("x-kahawai-audio" = String, description = "`original`, or `opus-` and the bitrate"),
            ("etag" = String, description = "Names the file version and the quality delivered"),
            ("accept-ranges" = String), ("content-length" = u64))),
        (status = 206, description = "The range asked for", content(
        (Vec<u8> = "audio/mp4"),
        (Vec<u8> = "audio/flac"),
        (Vec<u8> = "audio/mpeg"),
        (Vec<u8> = "audio/ogg"),
        (Vec<u8> = "audio/wav"),
        (Vec<u8> = "application/octet-stream")), headers(
            ("x-kahawai-audio" = String, description = "`original`, or `opus-` and the bitrate"),
            ("etag" = String, description = "Names the file version and the quality delivered"),
            ("accept-ranges" = String), ("content-length" = u64), ("content-range" = String))),
        (status = 400, body = ApiErrorBody),
        (status = 401, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 409, description = "Refused about the track, and forever: `unplayable`. Or about the account, until its limit is raised: `bandwidth_cap`", body = ApiErrorBody),
        (status = 416, description = "Invalid or unsatisfiable byte range", headers(("content-range" = String))),
        (status = 503, description = "The machine holding the file is not connected: `source_offline`", body = ApiErrorBody)
    )
)]
pub(crate) async fn track_audio(
    State(s): State<AppState>,
    ApiPath((library, id)): ApiPath<(String, String)>,
    ApiQuery(q): ApiQuery<AudioQuery>,
    axum::Extension(claims): axum::Extension<crate::auth::Claims>,
    mut headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    visible(&s, &claims, &library).await?;
    let asked = match q.quality.as_deref() {
        None => Quality::Original,
        Some(name) => name.parse().map_err(|()| {
            ApiError::new(
                ErrorCode::BadRequest,
                "quality must be original, 320, 256, 192, 128 or 96",
            )
        })?,
    };
    let item = s
        .registry
        .catalogue()
        .playback_item(&library, &id)
        .await
        .map_err(store_error)?;
    if !item.track {
        return Err(ApiError::new(
            ErrorCode::BadRequest,
            "only a music track has an audio file",
        ));
    }
    let input = CataloguePlayback {
        subtitle_cache: s.subtitles.cache_dir().into(),
        library_id: library,
        item,
        media_entry_id: None,
    };
    let mut candidates = input.candidates().map_err(session_refusal)?;
    // A track split over files has no single file to serve.
    candidates.retain(|(parts, _)| parts.len() == 1);
    if candidates.is_empty() {
        return Err(session_refusal(anyhow::anyhow!("no single-file source")));
    }
    let (mut parts, info) = candidates
        .into_iter()
        .find(|(parts, _)| s.registry.is_connected(&parts[0].module_id))
        .ok_or_else(|| session_refusal(SourceOffline.into()))?;
    let part = parts.remove(0);
    let file_kbps = info
        .duration_ms
        .filter(|ms| *ms > 0)
        .map(|ms| u32::try_from((part.size * 8).div_ceil(ms)).unwrap_or(u32::MAX));
    let cap = crate::sessions::bandwidth_cap(s.registry.db(), &claims.sub)
        .await
        .map_err(internal)?;
    let version = crate::sessions::catalogue::fingerprint(std::slice::from_ref(&part));

    // Not known to fit until its length is, which for some formats takes a
    // decode; so the best one is started, and the next only if it does not.
    let mut encoded = None;
    if !crate::sessions::passes(asked, file_kbps, cap) {
        for kbps in crate::sessions::rates(asked, cap) {
            let render = s
                .sessions
                .audio_render(&s.registry, &part, kbps, !q.download);
            let layout = render.layout().await.map_err(|error| {
                session_refusal(if error.is::<SourceOffline>() {
                    SourceOffline.into()
                } else {
                    anyhow::anyhow!("{error:#}")
                })
            })?;
            if cap.is_none_or(|cap| layout.fits(cap)) {
                encoded = Some((kbps, layout.len, render));
                break;
            }
        }
        if encoded.is_none() {
            return Err(ApiError::new(
                ErrorCode::BandwidthCap,
                "this account's bandwidth limit is below the smallest quality there is",
            ));
        }
    }
    let delivered = match &encoded {
        None => "original".to_string(),
        Some((kbps, ..)) => format!("opus-{kbps}"),
    };
    let etag = axum::http::HeaderValue::try_from(format!("\"{version}-{delivered}\""))
        .map_err(internal)?;
    // A client resuming a copy of something else gets the whole file, not the
    // tail of this one.
    if headers
        .get(axum::http::header::IF_RANGE)
        .is_some_and(|held| held != etag)
    {
        headers.remove(axum::http::header::RANGE);
    }

    let mut response = match encoded {
        None => {
            let lease = s
                .sessions
                .bytes
                .open_lease(
                    &s.registry,
                    &part.module_id,
                    &part.collection_id,
                    &part.root_token,
                    &part.path_rel,
                    if q.download {
                        crate::bytes::Reader::Sweep
                    } else {
                        crate::bytes::Reader::Viewer
                    },
                )
                .await
                .map_err(session_refusal)?;
            ranged(
                &headers,
                part.size,
                audio_type(info.container.as_deref()),
                |offset, len| lease.read_range(offset, len),
            )
        }
        Some((_, len, render)) => ranged(&headers, len, "audio/mp4", |offset, len| {
            render.read_range(offset, len)
        }),
    };
    let headers = response.headers_mut();
    headers.insert(axum::http::header::ETAG, etag);
    headers.insert(DELIVERED, delivered.parse().expect("an ASCII quality name"));
    Ok(response)
}
