//! Owner-only Admin realtime event stream.
use super::*;

#[utoipa::path(
    get,
    path = "/api/admin/v1/events",
    tag = "admin",
    responses(
        (
            status = 200,
            description = "Owner-authenticated Admin invalidation stream. Each `invalidation` or `reset` event carries one Invalidation Event as JSON data.",
            content_type = "text/event-stream",
            body = realtime::Invalidation<realtime::AdminResource>
        ),
        (
            status = 503,
            description = "Server concurrent SSE connection limit reached",
            body = crate::http::ApiErrorBody
        ),
    )
)]
pub(super) async fn admin_events(
    State(state): State<AppState>,
    Extension(session): Extension<crate::http::AuthenticatedSession>,
    Extension(request_id): Extension<crate::http::RequestId>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<realtime::CursorQuery>,
) -> Response {
    let cursor = realtime::parse_cursor(
        headers.get("last-event-id").and_then(|v| v.to_str().ok()),
        query.after.as_deref(),
    );
    realtime::sse_response(
        state.admin_realtime().stream_with_session(
            cursor,
            state.database(),
            session.0.session_id.clone(),
            session.0.role.clone(),
            session.0.expires_at,
        ),
        &request_id.0,
    )
}
