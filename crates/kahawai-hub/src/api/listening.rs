//! Listening reported after the fact, by a player that opens no session.
//!
//! A session's progress steers a live pipeline and `…/watched` is somebody's
//! decision about one item. This is neither: it is a batch of what happened,
//! possibly days ago, that has to survive being repeated and reordered. The
//! rules are in `crate::music`.
use super::*;
use crate::music::{self, ListeningEvent};

pub(super) fn routes(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/api/v1/playback/listening-events", post(listening_events))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_bearer,
        ))
}

#[derive(Deserialize, ToSchema)]
pub(super) struct ListeningReport {
    /// This installation of the client, 1 to 64 characters of its own making.
    /// `seq` counts within it, so the two are kept, and lost, together.
    client_id: String,
    events: Vec<ListeningEvent>,
}

/// Report listening
///
/// Finished plays, album positions and dismissals, up to 500 at a time,
/// applied together or not at all. Safe to repeat, and to send late or out of
/// order: a play counts once per ID, an album keeps the last event of each
/// client and the newest of those, and neither overrides a watched mark made
/// since.
#[utoipa::path(post,path="/api/v1/playback/listening-events",tag="Playback",security(("bearer_auth"=[])),request_body=ListeningReport,responses(
    (status=204),
    (status=400,description="Names the first event at fault; none was applied",body=ApiErrorBody)))]
pub(super) async fn listening_events(
    State(s): State<AppState>,
    axum::Extension(claims): axum::Extension<crate::auth::Claims>,
    ApiJson(report): ApiJson<ListeningReport>,
) -> Result<StatusCode, ApiError> {
    if report.events.len() > music::MAX_EVENTS {
        return Err(ApiError::new(
            ErrorCode::BadRequest,
            format!("at most {} events per report", music::MAX_EVENTS),
        ));
    }
    if report.client_id.is_empty() || report.client_id.len() > 64 {
        return Err(ApiError::new(
            ErrorCode::BadRequest,
            "client_id must be 1 to 64 characters",
        ));
    }
    music::record(
        s.registry.db(),
        &claims.sub,
        &report.client_id,
        &report.events,
        music::now_ms(),
    )
    .await
    .map_err(|e| match e.downcast_ref::<music::BadEvent>() {
        Some(bad) => ApiError::new(ErrorCode::BadRequest, bad.to_string()),
        None => internal(e),
    })?;
    Ok(StatusCode::NO_CONTENT)
}
