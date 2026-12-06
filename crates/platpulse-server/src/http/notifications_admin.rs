//! Owner-only Notification operations (issue #49,
//! webui.md PAGE-ADMIN-DELIVERIES / PAGE-ADMIN-DELIVERY /
//! PAGE-ADMIN-CHANNELS).
//!
//! Notification Events and per-channel Delivery attempts are separate and
//! durable; Deliveries show bounded retry/backoff, Retry-After, attempt
//! history, provider results, and DeadLetter outcome. Manual retry re-arms
//! the same Delivery row -- it never creates a duplicate Event, Incident,
//! or business transition -- and duplicate parallel retries are refused by
//! the Server. Destinations and provider references are redacted by
//! construction; provider tokens never enter DTOs, logs, or Audit bodies.
//! Every mutation revalidates the browser trust boundary (JSON content
//! type, exact Origin, session CSRF), commits atomically with its Audit
//! row, and publishes an Admin invalidation so other Owner tabs refetch
//! authoritative REST. All reads inside a transaction use the transaction
//! handle: the Server pool has one connection, so pool queries inside a
//! transaction would deadlock.

use crate::http::realtime::AdminResource;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;

use crate::auth::now_utc;
use crate::config::NotificationChannels;
use crate::http::admin::{mutation_error, mutation_guard, storage_failure};
use crate::http::{AppState, AuthenticatedSession, RequestId};
use crate::notifications::{
    AttemptRow, DeliveryRow, EventRow, NotificationRequestRow, RetryError, TestSendError,
    attempts_for_delivery, deliveries_for_event, insert_notification_request, load_delivery,
    load_event, load_notification_request, provider_reference, prune_expired_notification_requests,
    rearm_delivery, redact_destination, request_intent_fingerprint, send_test_delivery,
};

const MAX_PAGE: i64 = 100;

fn parse_page(limit: Option<i64>) -> i64 {
    limit.unwrap_or(50).clamp(1, MAX_PAGE)
}

fn validate_event_kind(kind: &Option<String>) -> Result<(), String> {
    match kind.as_deref() {
        None | Some("incident") | Some("test") => Ok(()),
        Some(_) => Err("`eventKind` must be incident or test".to_owned()),
    }
}

fn validate_delivery_state(state: &Option<String>) -> Result<(), String> {
    match state.as_deref() {
        None => Ok(()),
        Some(value) if crate::notifications::DELIVERY_STATES.contains(&value) => Ok(()),
        Some(_) => Err(format!(
            "`state` must be one of {}",
            crate::notifications::DELIVERY_STATES.join(", ")
        )),
    }
}

fn validate_channel(channel: &Option<String>) -> Result<(), String> {
    match channel.as_deref() {
        None | Some("telegram") => Ok(()),
        Some(_) => Err("`channel` must be telegram".to_owned()),
    }
}

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeliverySummary {
    pub delivery_id: String,
    pub channel_kind: String,
    pub destination: String,
    pub state: String,
    pub attempt_count: i64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEventItem {
    #[serde(flatten)]
    pub event: EventRow,
    pub deliveries: Vec<DeliverySummary>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEventsResponse {
    pub items: Vec<NotificationEventItem>,
    pub next_before: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEventDetail {
    #[serde(flatten)]
    pub event: EventRow,
    pub deliveries: Vec<DeliveryRow>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NotificationDeliveriesResponse {
    pub items: Vec<DeliveryRow>,
    pub next_before: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NotificationDeliveryDetail {
    #[serde(flatten)]
    pub delivery: DeliveryRow,
    pub attempts: Vec<AttemptRow>,
    pub event: EventRow,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ChannelDto {
    pub channel_id: String,
    pub channel_kind: String,
    pub enabled: bool,
    /// Redacted destination summary (last four characters only).
    pub destination: String,
    /// Redacted provider reference (secret file base name only).
    pub provider_ref: String,
    pub max_attempts: u32,
    pub retry_base_seconds: u32,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryRetryResponse {
    #[serde(flatten)]
    pub delivery: DeliveryRow,
    pub audit_event_id: i64,
    /// The Owner-supplied request id this Server command is keyed by.
    pub request_id: String,
    /// True when the Server reconciled to an existing command result instead
    /// of re-arming another external action.
    pub deduplicated: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ChannelTestResponse {
    pub event_id: String,
    #[serde(flatten)]
    pub delivery: DeliveryRow,
    pub audit_event_id: i64,
    /// The Owner-supplied request id this Server command is keyed by.
    pub request_id: String,
    /// True when the Server reconciled to an existing command result instead
    /// of performing another external send.
    pub deduplicated: bool,
}

/// The durable Server result of one Owner test/retry command, looked up by its
/// opaque request id after an HTTP timeout or lost response. It deliberately
/// exposes only the Server's own association: the Delivery's provider outcome
/// is at-least-once, never exactly-once.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NotificationRequestResult {
    pub request_id: String,
    pub command_kind: String,
    pub event_id: Option<String>,
    pub delivery: DeliveryRow,
    pub audit_event_id: i64,
    pub created_at: String,
    pub expires_at: String,
}

/// Mutation body carrying the Owner's opaque request id. The browser
/// generates it once per Owner intent; the Server uses it for request-level
/// dedup and stable result lookup.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestIdBody {
    pub request_id: String,
}

/// Why a replayed request id could not be reconciled.
enum RequestReplayError {
    /// The same request id is recorded for a different command intent.
    Conflict,
    /// The ledger read failed.
    Database(sqlx::Error),
}

/// Reconcile a mutation's request id against the ledger. `Ok(Some(row))` is a
/// replay of the same intent; `Err(Conflict)` is a changed intent;
/// `Ok(None)` means the request id is new.
async fn resolve_request_replay(
    tx: &mut sqlx::AnyConnection,
    request_id: &str,
    fingerprint: &str,
    now: OffsetDateTime,
) -> Result<Option<NotificationRequestRow>, RequestReplayError> {
    match load_notification_request(tx, request_id, now).await {
        Ok(Some(row)) if row.intent_fingerprint == fingerprint => Ok(Some(row)),
        Ok(Some(_)) => Err(RequestReplayError::Conflict),
        Ok(None) => Ok(None),
        Err(error) => Err(RequestReplayError::Database(error)),
    }
}

/// The recorded answer to a Retry request id, when a transaction recorded it:
/// the same request-replay result a sequential duplicate receives, with no
/// second re-arm, Audit row, or ledger entry. `Ok(None)` means no transaction
/// has recorded this request id yet, so the caller keeps whatever answer it was
/// about to give; a failed read is an error, never "not recorded".
async fn recorded_retry_replay(
    state: &AppState,
    request_id: &str,
    fingerprint: &str,
    now: OffsetDateTime,
) -> Result<Option<Response>, sqlx::Error> {
    let mut tx = crate::database::begin_read(state.db().pool()).await?;
    let replay = match resolve_request_replay(&mut tx, request_id, fingerprint, now).await {
        Err(RequestReplayError::Conflict) => Ok(Some(request_id_conflict(request_id))),
        Err(RequestReplayError::Database(error)) => Err(error),
        Ok(None) => Ok(None),
        Ok(Some(existing)) => match load_delivery(&mut tx, &existing.delivery_id).await {
            Ok(Some(delivery)) => Ok(Some(
                Json(DeliveryRetryResponse {
                    delivery,
                    audit_event_id: existing.audit_event_id,
                    request_id: request_id.to_owned(),
                    deduplicated: true,
                })
                .into_response(),
            )),
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        },
    };
    let _ = tx.rollback().await;
    replay
}

/// A row the request ledger points at (the request itself, its Notification
/// Delivery, or its Event) is missing: a broken ledger invariant, not an
/// absent request. It answers 503 so the Owner reloads instead of treating
/// the command as unknown.
fn unavailable_error(request_id: &str) -> Response {
    tracing::error!("recorded notification request ledger row is missing");
    mutation_error(
        request_id,
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "Server database is unavailable",
    )
}

/// The mutation body did not carry a usable opaque request id.
fn request_id_invalid(request_id: &str) -> Response {
    mutation_error(
        request_id,
        StatusCode::BAD_REQUEST,
        "notification_request_id_invalid",
        "a non-blank requestId of at most 128 characters is required",
    )
}

/// The same request id was already recorded for a different command intent.
/// The Server refuses instead of silently performing the new intent.
fn request_id_conflict(request_id: &str) -> Response {
    mutation_error(
        request_id,
        StatusCode::CONFLICT,
        "notification_request_id_conflict",
        "this requestId was already used for a different command",
    )
}

fn channel_dto(channels: &NotificationChannels) -> Option<ChannelDto> {
    let telegram = channels.telegram()?;
    Some(ChannelDto {
        channel_id: "telegram".to_owned(),
        channel_kind: "telegram".to_owned(),
        enabled: telegram.enabled,
        destination: redact_destination(&telegram.chat_id),
        provider_ref: provider_reference(&telegram.token_file),
        max_attempts: telegram.max_attempts,
        retry_base_seconds: telegram.retry_base_seconds,
    })
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// List Notification Events (newest first) with their per-channel Delivery
/// summaries. Events are durable business records independent of Delivery
/// outcomes and remain visible across browser navigation.
#[utoipa::path(
    get,
    path = "/api/admin/v1/notifications/events",
    tag = "admin",
    params(
        ("event_kind" = Option<String>, Query, description = "Filter by event kind (incident, test)"),
        ("before" = Option<String>, Query, description = "Opaque keyset cursor from a previous page"),
        ("limit" = Option<i64>, Query, description = "Page size (1-100, default 50)"),
    ),
    responses((status = 200, body = NotificationEventsResponse), (status = 400, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn notification_events(
    State(state): State<AppState>,
    Query(params): Query<NotificationEventsQuery>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    if validate_event_kind(&params.event_kind).is_err() {
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::http::ApiErrorBody::with_fields(
                "invalid_query",
                "invalid `eventKind` filter",
                &request_id.0,
                vec!["eventKind".to_owned()],
            )),
        )
            .into_response();
    }
    let limit = parse_page(params.limit);
    let rows = sqlx::query_as::<_, EventRow>(
        "SELECT event_id, event_kind, incident_id, rule_key, subject_kind, subject_key, severity, summary, created_at FROM notification_events WHERE ($1 IS NULL OR event_kind = $1) AND ($2 IS NULL OR $2 = '' OR (created_at, event_id) < (SELECT created_at, event_id FROM notification_events WHERE event_id = $2)) ORDER BY created_at DESC, event_id DESC LIMIT $3",
    )
    .bind(params.event_kind.as_deref())
    .bind(params.before.as_deref())
    .bind(limit)
    .fetch_all(state.db().pool())
    .await;
    let events = match rows {
        Ok(events) => events,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let event_ids: Vec<&str> = events.iter().map(|event| event.event_id.as_str()).collect();
    let mut items = Vec::with_capacity(events.len());
    if !event_ids.is_empty() {
        let placeholders = std::iter::repeat_n("?", event_ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let query = format!(
            "SELECT delivery_id, event_id, channel_kind, destination, state, attempt_count, next_attempt_at, last_attempt_at, last_result, last_error_kind, retry_after_seconds, created_at, updated_at FROM notification_deliveries WHERE event_id IN ({placeholders}) ORDER BY created_at"
        );
        let query = crate::database::number_placeholders(&query);
        let mut builder = sqlx::query_as::<_, DeliveryRow>(&query);
        for event_id in &event_ids {
            builder = builder.bind(event_id);
        }
        let deliveries = match builder.fetch_all(state.db().pool()).await {
            Ok(rows) => rows,
            Err(error) => return storage_failure(&state, &request_id.0, &error),
        };
        for event in events {
            let event_deliveries: Vec<DeliverySummary> = deliveries
                .iter()
                .filter(|delivery| delivery.event_id == event.event_id)
                .map(|delivery| DeliverySummary {
                    delivery_id: delivery.delivery_id.clone(),
                    channel_kind: delivery.channel_kind.clone(),
                    destination: delivery.destination.clone(),
                    state: delivery.state.clone(),
                    attempt_count: delivery.attempt_count,
                })
                .collect();
            items.push(NotificationEventItem {
                event,
                deliveries: event_deliveries,
            });
        }
    }
    let next_before = (items.len() as i64 == limit)
        .then(|| items.last().map(|item| item.event.event_id.clone()))
        .flatten();
    Json(NotificationEventsResponse { items, next_before }).into_response()
}

/// One Notification Event with its full per-channel Deliveries.
#[utoipa::path(
    get,
    path = "/api/admin/v1/notifications/events/{event_id}",
    tag = "admin",
    params(("event_id" = String, Path, description = "Notification Event ID")),
    responses((status = 200, body = NotificationEventDetail), (status = 404, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn notification_event_detail(
    State(state): State<AppState>,
    Path(event_id): Path<String>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    let mut conn = match state.db().pool().acquire().await {
        Ok(conn) => conn,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let event = match load_event(&mut conn, &event_id).await {
        Ok(Some(event)) => event,
        Ok(None) => {
            return mutation_error(
                &request_id.0,
                StatusCode::NOT_FOUND,
                "notification_event_not_found",
                "unknown Notification Event",
            );
        }
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let deliveries = match deliveries_for_event(&mut conn, &event_id).await {
        Ok(deliveries) => deliveries,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    Json(NotificationEventDetail { event, deliveries }).into_response()
}

/// List Notification Deliveries (the Outbox) with retry/dead-letter
/// filters. Every row carries its own per-channel state, so one failed
/// destination never erases successful Delivery state.
#[utoipa::path(
    get,
    path = "/api/admin/v1/notifications/deliveries",
    tag = "admin",
    params(
        ("state" = Option<String>, Query, description = "Delivery state filter (pending, retry_scheduled, succeeded, failed, dead_letter, suppressed, cancelled, in_flight)"),
        ("channel" = Option<String>, Query, description = "Channel filter (telegram)"),
        ("before" = Option<String>, Query, description = "Opaque keyset cursor from a previous page"),
        ("limit" = Option<i64>, Query, description = "Page size (1-100, default 50)"),
    ),
    responses((status = 200, body = NotificationDeliveriesResponse), (status = 400, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn notification_deliveries(
    State(state): State<AppState>,
    Query(params): Query<NotificationDeliveriesQuery>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    if validate_delivery_state(&params.state).is_err() {
        let field = params.state.clone().unwrap_or_default();
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::http::ApiErrorBody::with_fields(
                "invalid_query",
                "invalid `state` filter",
                &request_id.0,
                vec![field],
            )),
        )
            .into_response();
    }
    if validate_channel(&params.channel).is_err() {
        let field = params.channel.clone().unwrap_or_default();
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::http::ApiErrorBody::with_fields(
                "invalid_query",
                "invalid `channel` filter",
                &request_id.0,
                vec![field],
            )),
        )
            .into_response();
    }
    let limit = parse_page(params.limit);
    let rows = sqlx::query_as::<_, DeliveryRow>(
        "SELECT delivery_id, event_id, channel_kind, destination, state, attempt_count, next_attempt_at, last_attempt_at, last_result, last_error_kind, retry_after_seconds, created_at, updated_at FROM notification_deliveries WHERE ($1 IS NULL OR state = $1) AND ($2 IS NULL OR channel_kind = $2) AND ($3 IS NULL OR $3 = '' OR (created_at, delivery_id) < (SELECT created_at, delivery_id FROM notification_deliveries WHERE delivery_id = $3)) ORDER BY created_at DESC, delivery_id DESC LIMIT $4",
    )
    .bind(params.state.as_deref())
    .bind(params.channel.as_deref())
    .bind(params.before.as_deref())
    .bind(limit)
    .fetch_all(state.db().pool())
    .await;
    let items = match rows {
        Ok(items) => items,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let next_before = (items.len() as i64 == limit)
        .then(|| items.last().map(|item| item.delivery_id.clone()))
        .flatten();
    Json(NotificationDeliveriesResponse { items, next_before }).into_response()
}

/// One Delivery with its redacted destination, attempt history, provider
/// results, Retry-After, and DeadLetter outcome.
#[utoipa::path(
    get,
    path = "/api/admin/v1/notifications/deliveries/{delivery_id}",
    tag = "admin",
    params(("delivery_id" = String, Path, description = "Notification Delivery ID")),
    responses((status = 200, body = NotificationDeliveryDetail), (status = 404, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn notification_delivery_detail(
    State(state): State<AppState>,
    Path(delivery_id): Path<String>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    let mut conn = match state.db().pool().acquire().await {
        Ok(conn) => conn,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let delivery = match load_delivery(&mut conn, &delivery_id).await {
        Ok(Some(delivery)) => delivery,
        Ok(None) => {
            return mutation_error(
                &request_id.0,
                StatusCode::NOT_FOUND,
                "notification_delivery_not_found",
                "unknown Notification Delivery",
            );
        }
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let attempts = match attempts_for_delivery(&mut conn, &delivery_id).await {
        Ok(attempts) => attempts,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let event = match load_event(&mut conn, &delivery.event_id).await {
        Ok(Some(event)) => event,
        Ok(None) => {
            return mutation_error(
                &request_id.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "Notification Event is missing",
            );
        }
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    Json(NotificationDeliveryDetail {
        delivery,
        attempts,
        event,
    })
    .into_response()
}

/// Explicit, audited retry of a retryable Delivery (issue #207, Stories
/// 30-33, webui.md §15.10). It re-arms the same Delivery row for the
/// worker: it creates a new Delivery attempt on the next worker pass but
/// never a new Notification Event, Incident, or business transition, and it
/// never rewrites history - the attempt count, the last provider result, and
/// every recorded attempt are kept, and the new pass appends attempt N+1.
/// Parallel retries racing with a *different* request id are refused
/// (409 `delivery_already_queued`), while identical concurrent retries
/// carrying one request id are a single command that replays its recorded
/// result with 200 and `deduplicated: true`; pending and in_flight are
/// already queued, and succeeded, suppressed, and
/// cancelled are not retryable (409 `delivery_not_retryable`). The re-armed
/// Delivery is still re-checked for suppression and subject deletion right
/// before channel handoff, so an explicit retry never becomes a blind resend.
/// The body carries the same opaque request id as a test command: a repeated
/// id with the same intent replays the recorded Server result, a different
/// intent is a conflict, and the result stays reconcilable after a restart.
#[utoipa::path(
    post,
    path = "/api/admin/v1/notifications/deliveries/{delivery_id}/retry",
    tag = "admin",
    params(("delivery_id" = String, Path, description = "Notification Delivery ID")),
    request_body = RequestIdBody,
    responses((status = 200, body = DeliveryRetryResponse), (status = 400, body = crate::http::ApiErrorBody), (status = 403, body = crate::http::ApiErrorBody), (status = 404, body = crate::http::ApiErrorBody), (status = 409, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn retry_delivery(
    State(state): State<AppState>,
    Path(delivery_id): Path<String>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: Bytes,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, true) {
        return response;
    }
    let Ok(payload) = serde_json::from_slice::<RequestIdBody>(&body) else {
        return request_id_invalid(&request_id.0);
    };
    if !crate::notifications::validate_request_id(&payload.request_id) {
        return request_id_invalid(&request_id.0);
    }
    let now = now_utc();
    let fingerprint = request_intent_fingerprint("retry", &delivery_id);
    let mut tx = match crate::database::begin(state.db().pool()).await {
        Ok(tx) => tx,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    if let Err(error) = prune_expired_notification_requests(&mut tx, now).await {
        let _ = tx.rollback().await;
        return storage_failure(&state, &request_id.0, &error);
    }
    match resolve_request_replay(&mut tx, &payload.request_id, &fingerprint, now).await {
        Err(RequestReplayError::Conflict) => {
            let _ = tx.rollback().await;
            return request_id_conflict(&request_id.0);
        }
        Err(RequestReplayError::Database(error)) => {
            let _ = tx.rollback().await;
            return storage_failure(&state, &request_id.0, &error);
        }
        Ok(Some(_)) => {
            let _ = tx.rollback().await;
            return match recorded_retry_replay(&state, &payload.request_id, &fingerprint, now).await
            {
                Ok(Some(response)) => response,
                Ok(None) => unavailable_error(&request_id.0),
                Err(error) => storage_failure(&state, &request_id.0, &error),
            };
        }
        Ok(None) => {}
    }
    let delivery = match rearm_delivery(&mut tx, &delivery_id, now).await {
        Ok(delivery) => delivery,
        Err(RetryError::NotFound) => {
            let _ = tx.rollback().await;
            return mutation_error(
                &request_id.0,
                StatusCode::NOT_FOUND,
                "notification_delivery_not_found",
                "unknown Notification Delivery",
            );
        }
        Err(RetryError::AlreadyQueued) => {
            let _ = tx.rollback().await;
            match recorded_retry_replay(&state, &payload.request_id, &fingerprint, now).await {
                Ok(Some(response)) => return response,
                Ok(None) => {}
                Err(error) => return storage_failure(&state, &request_id.0, &error),
            }
            return (
                StatusCode::CONFLICT,
                Json(crate::http::ApiErrorBody::with_fields(
                    "delivery_already_queued",
                    "a retry for this Delivery is already queued or in flight",
                    &request_id.0,
                    vec!["deliveryId".to_owned()],
                )),
            )
                .into_response();
        }
        Err(RetryError::Database(error)) => {
            let _ = tx.rollback().await;
            return storage_failure(&state, &request_id.0, &error);
        }
        Err(RetryError::NotRetryable { state: _ }) => {
            let _ = tx.rollback().await;
            match recorded_retry_replay(&state, &payload.request_id, &fingerprint, now).await {
                Ok(Some(response)) => return response,
                Ok(None) => {}
                Err(error) => return storage_failure(&state, &request_id.0, &error),
            }
            return (
                StatusCode::CONFLICT,
                Json(crate::http::ApiErrorBody::with_fields(
                    "delivery_not_retryable",
                    "this Delivery cannot be retried",
                    &request_id.0,
                    vec!["deliveryId".to_owned(), "state".to_owned()],
                )),
            )
                .into_response();
        }
    };
    let audit_event_id = match crate::auth::insert_audit_event(
        &mut *tx,
        Some(&principal.0.user_id),
        "notification_delivery_retried",
        "notification_delivery",
        &delivery_id,
        Some(&serde_json::json!({
            "deliveryId": delivery_id,
            "state": delivery.state,
            "requestId": payload.request_id,
        })),
    )
    .await
    {
        Ok(id) => id,
        Err(error) => {
            let _ = tx.rollback().await;
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    match insert_notification_request(
        &mut tx,
        &payload.request_id,
        "retry",
        &fingerprint,
        Some(&delivery.event_id),
        &delivery.delivery_id,
        audit_event_id,
        now,
        i64::from(state.channels().dedup_retention_seconds),
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            let _ = tx.rollback().await;
            return match recorded_retry_replay(&state, &payload.request_id, &fingerprint, now).await
            {
                Ok(Some(response)) => response,
                Ok(None) => unavailable_error(&request_id.0),
                Err(error) => storage_failure(&state, &request_id.0, &error),
            };
        }
        Err(error) => {
            let _ = tx.rollback().await;
            return storage_failure(&state, &request_id.0, &error);
        }
    }
    if let Err(error) = tx.commit().await {
        return storage_failure(&state, &request_id.0, &error);
    }
    state
        .admin_realtime()
        .publish(AdminResource::Notifications, None::<String>);
    Json(DeliveryRetryResponse {
        delivery,
        audit_event_id,
        request_id: payload.request_id,
        deduplicated: false,
    })
    .into_response()
}

/// List the configured notification channels with redacted destination
/// summaries and provider references. Policy (retry bound, backoff base)
/// is Server config, not browser state.
#[utoipa::path(
    get,
    path = "/api/admin/v1/notifications/channels",
    tag = "admin",
    responses((status = 200, body = Vec<ChannelDto>), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn notification_channels(
    State(state): State<AppState>,
    Extension(_session): Extension<AuthenticatedSession>,
) -> Response {
    let mut channels: Vec<ChannelDto> = Vec::new();
    if let Some(channel) = channel_dto(state.channels()) {
        channels.push(channel);
    }
    Json(channels).into_response()
}

/// One configured channel: policy, redacted destination, redacted provider
/// reference.
#[utoipa::path(
    get,
    path = "/api/admin/v1/notifications/channels/{channel_id}",
    tag = "admin",
    params(("channel_id" = String, Path, description = "Channel ID (telegram)")),
    responses((status = 200, body = ChannelDto), (status = 404, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn notification_channel_detail(
    State(state): State<AppState>,
    Path(channel_id): Path<String>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    if channel_id != "telegram" {
        return mutation_error(
            &request_id.0,
            StatusCode::NOT_FOUND,
            "channel_not_configured",
            "unknown notification channel",
        );
    }
    match channel_dto(state.channels()) {
        Some(channel) => Json(channel).into_response(),
        None => mutation_error(
            &request_id.0,
            StatusCode::NOT_FOUND,
            "channel_not_configured",
            "this notification channel is not configured",
        ),
    }
}

/// Send a controlled test notification through a channel. Test Notifications
/// are clearly separate from business Incidents (event kind `test`). The
/// Owner supplies an opaque request id: the Server records the Notification
/// Event, Delivery, Audit Event, and request association together before any
/// external handoff, so replaying the id reconciles to the same Server command
/// instead of sending again, a reused id with a different intent is refused
/// (409), and a second test inside the configured cooldown is refused (429
/// with `Retry-After`). This is Server request-level dedup, never a Telegram
/// exactly-once promise; the Delivery state carries the real provider outcome.
/// Provider tokens never enter the request, response, Audit body, or logs.
#[utoipa::path(
    post,
    path = "/api/admin/v1/notifications/channels/{channel_id}/test",
    tag = "admin",
    params(("channel_id" = String, Path, description = "Channel ID (telegram)")),
    request_body = RequestIdBody,
    responses((status = 200, body = ChannelTestResponse), (status = 400, body = crate::http::ApiErrorBody), (status = 403, body = crate::http::ApiErrorBody), (status = 404, body = crate::http::ApiErrorBody), (status = 409, body = crate::http::ApiErrorBody), (status = 429, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn test_notification_channel(
    State(state): State<AppState>,
    Path(channel_id): Path<String>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: Bytes,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, true) {
        return response;
    }
    if channel_id != "telegram" {
        return mutation_error(
            &request_id.0,
            StatusCode::NOT_FOUND,
            "channel_not_configured",
            "unknown notification channel",
        );
    }
    let Ok(payload) = serde_json::from_slice::<RequestIdBody>(&body) else {
        return request_id_invalid(&request_id.0);
    };
    if !crate::notifications::validate_request_id(&payload.request_id) {
        return request_id_invalid(&request_id.0);
    }
    let summary = format!("Test notification via {channel_id}");
    let outcome = match send_test_delivery(
        &state,
        &*state.delivery_provider(),
        "info",
        &summary,
        &payload.request_id,
        &principal.0.user_id,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(TestSendError::NotConfigured) => {
            return mutation_error(
                &request_id.0,
                StatusCode::NOT_FOUND,
                "channel_not_configured",
                "this notification channel is not configured",
            );
        }
        Err(TestSendError::Disabled) => {
            return (
                StatusCode::CONFLICT,
                Json(crate::http::ApiErrorBody::with_fields(
                    "channel_disabled",
                    "this notification channel is disabled",
                    &request_id.0,
                    vec!["channelId".to_owned()],
                )),
            )
                .into_response();
        }
        Err(TestSendError::InvalidRequestId) => return request_id_invalid(&request_id.0),
        Err(TestSendError::RequestConflict) => return request_id_conflict(&request_id.0),
        Err(TestSendError::CooldownActive {
            retry_after_seconds,
        }) => {
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(crate::http::ApiErrorBody::with_message(
                    "test_cooldown_active",
                    format!(
                        "a test notification was sent recently; retry after {} seconds",
                        retry_after_seconds.max(0)
                    ),
                    &request_id.0,
                )),
            )
                .into_response();
            if let Ok(value) = HeaderValue::from_str(&retry_after_seconds.max(0).to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
            return response;
        }
        Err(TestSendError::Database(error)) => {
            return storage_failure(&state, &request_id.0, &error);
        }
        Err(TestSendError::MissingRecord) => return unavailable_error(&request_id.0),
    };
    if !outcome.deduplicated {
        state
            .admin_realtime()
            .publish(AdminResource::Notifications, None::<String>);
    }
    Json(ChannelTestResponse {
        event_id: outcome.event_id,
        delivery: outcome.delivery,
        audit_event_id: outcome.audit_event_id,
        request_id: payload.request_id,
        deduplicated: outcome.deduplicated,
    })
    .into_response()
}

/// Look up the durable Server result of one test/retry command by its opaque
/// request id. This is how the browser reconciles an HTTP timeout or lost
/// response without re-sending: it reports the Server's recorded command
/// association and the Delivery's provider outcome, and never triggers a new
/// external action. An unknown or expired request id is reported as unknown.
#[utoipa::path(
    get,
    path = "/api/admin/v1/notifications/requests/{request_id}",
    tag = "admin",
    params(("request_id" = String, Path, description = "Owner-supplied opaque request ID")),
    responses((status = 200, body = NotificationRequestResult), (status = 404, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn notification_request_result(
    State(state): State<AppState>,
    Path(request_id): Path<String>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(extension_request_id): Extension<RequestId>,
) -> Response {
    let now = now_utc();
    let mut conn = match state.db().pool().acquire().await {
        Ok(conn) => conn,
        Err(error) => return storage_failure(&state, &extension_request_id.0, &error),
    };
    let row = match load_notification_request(&mut conn, &request_id, now).await {
        Ok(row) => row,
        Err(error) => return storage_failure(&state, &extension_request_id.0, &error),
    };
    let Some(row) = row else {
        return mutation_error(
            &extension_request_id.0,
            StatusCode::NOT_FOUND,
            "notification_request_not_found",
            "unknown or expired notification request",
        );
    };
    let delivery = match load_delivery(&mut conn, &row.delivery_id).await {
        Ok(Some(delivery)) => delivery,
        Ok(None) => return unavailable_error(&extension_request_id.0),
        Err(error) => return storage_failure(&state, &extension_request_id.0, &error),
    };
    Json(NotificationRequestResult {
        request_id: row.request_id,
        command_kind: row.command_kind,
        event_id: row.event_id,
        delivery,
        audit_event_id: row.audit_event_id,
        created_at: row.created_at,
        expires_at: row.expires_at,
    })
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct NotificationEventsQuery {
    pub event_kind: Option<String>,
    pub before: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct NotificationDeliveriesQuery {
    pub state: Option<String>,
    pub channel: Option<String>,
    pub before: Option<String>,
    pub limit: Option<i64>,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/notifications/events", get(notification_events))
        .route(
            "/notifications/events/{event_id}",
            get(notification_event_detail),
        )
        .route("/notifications/deliveries", get(notification_deliveries))
        .route(
            "/notifications/deliveries/{delivery_id}",
            get(notification_delivery_detail),
        )
        .route(
            "/notifications/deliveries/{delivery_id}/retry",
            axum::routing::post(retry_delivery),
        )
        .route("/notifications/channels", get(notification_channels))
        .route(
            "/notifications/channels/{channel_id}",
            get(notification_channel_detail),
        )
        .route(
            "/notifications/channels/{channel_id}/test",
            axum::routing::post(test_notification_channel),
        )
        .route(
            "/notifications/requests/{request_id}",
            get(notification_request_result),
        )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::extract::Extension;
    use axum::http::header;
    use serde_json::Value;
    use tempfile::tempdir;
    use time::OffsetDateTime;
    use time::macros::datetime;

    fn base_time() -> OffsetDateTime {
        datetime!(2026-03-01 00:00:00 UTC)
    }

    struct FakeProvider {
        results: std::sync::Mutex<Vec<Result<(), crate::notifications::SendError>>>,
        texts: std::sync::Mutex<Vec<String>>,
    }

    impl FakeProvider {
        fn new(results: Vec<Result<(), crate::notifications::SendError>>) -> Self {
            Self {
                results: std::sync::Mutex::new(results),
                texts: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::notifications::DeliveryProvider for FakeProvider {
        async fn send(
            &self,
            channel: &crate::config::TelegramChannel,
            text: &str,
        ) -> Result<(), crate::notifications::SendError> {
            let _ = channel;
            self.texts.lock().expect("texts").push(text.to_owned());
            let mut results = self.results.lock().expect("results");
            if results.is_empty() {
                return Ok(());
            }
            results.remove(0)
        }
    }

    async fn test_state() -> (tempfile::TempDir, AppState, std::sync::Arc<FakeProvider>) {
        test_state_with_channels(crate::config::NotificationChannels {
            telegram: Some(crate::config::TelegramChannel {
                enabled: true,
                token_file: tempfile::tempdir().unwrap().path().join("telegram-token"),
                chat_id: "123456789".to_owned(),
                max_attempts: 3,
                retry_base_seconds: 60,
            }),
            ..Default::default()
        })
        .await
    }

    async fn test_state_with_channels(
        channels: crate::config::NotificationChannels,
    ) -> (tempfile::TempDir, AppState, std::sync::Arc<FakeProvider>) {
        let dir = tempdir().unwrap();
        let database = crate::test_support::test_database_in(dir.path()).await;
        let pepper_path = dir.path().join("pepper");
        crate::secrets::create_pepper_file(&pepper_path).unwrap();
        let auth = crate::auth::AuthConfig::development(
            crate::secrets::load_pepper_file(&pepper_path).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        );
        std::fs::write(dir.path().join("telegram-token"), "fake-token\n").unwrap();
        let provider = std::sync::Arc::new(FakeProvider::new(vec![Err(
            crate::notifications::SendError::Api {
                code: 429,
                retry_after: Some(5),
            },
        )]));
        let state =
            AppState::new_with_proxy_policy(database, None, auth, Vec::new(), None, channels)
                .with_delivery_provider(provider.clone());
        sqlx::query("INSERT INTO users (user_id, username, role, password_hash, created_at, updated_at) VALUES ('owner', 'owner', 'owner', 'hash', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')").execute(state.db().pool()).await.unwrap();
        (dir, state, provider)
    }

    fn session() -> AuthenticatedSession {
        AuthenticatedSession(crate::auth::SessionInfo {
            session_id: "session".to_owned(),
            user_id: "owner".to_owned(),
            username: "owner".to_owned(),
            role: "owner".to_owned(),
            created_at: OffsetDateTime::now_utc(),
            last_seen_at: OffsetDateTime::now_utc(),
            expires_at: OffsetDateTime::now_utc(),
            csrf_token: "csrf".to_owned(),
        })
    }

    fn mutation_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            "application/json; charset=utf-8".parse().unwrap(),
        );
        headers.insert(header::ORIGIN, "http://127.0.0.1:8080".parse().unwrap());
        headers.insert("x-csrf-token", "csrf".parse().unwrap());
        headers
    }

    fn request_id() -> RequestId {
        RequestId(std::sync::Arc::from("req-123"))
    }

    /// A mutation body carrying the Owner's opaque request id.
    fn json_body(request_id: &str) -> Bytes {
        Bytes::from(serde_json::json!({ "requestId": request_id }).to_string())
    }

    async fn body_json(response: Response) -> Value {
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    async fn seed_event(pool: &sqlx::AnyPool) -> String {
        sqlx::query("INSERT INTO alert_incidents (incident_id, rule_key, rule_version, subject_kind, subject_key, severity, state, sequence, opened_at, opened_evidence_json) VALUES ('inc-1', 'node.rpc_unreachable', 1, 'node', 'node-a', 'critical', 'open', 1, '2026-03-01T00:00:00Z', '{}') ON CONFLICT(incident_id) DO NOTHING")
            .execute(pool)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let channels = crate::config::NotificationChannels {
            telegram: Some(crate::config::TelegramChannel {
                enabled: true,
                token_file: "unused".into(),
                chat_id: "123456789".to_owned(),
                max_attempts: 3,
                retry_base_seconds: 60,
            }),
            ..Default::default()
        };
        crate::notifications::record_notification_event(
            &mut conn,
            crate::notifications::NotificationEventInput {
                kind: "incident",
                incident_id: Some("inc-1"),
                rule_key: Some("node.rpc_unreachable"),
                subject: Some((crate::alerts::SubjectKind::Node, "node-a")),
                severity: "critical",
                summary: "Incident opened: node.rpc_unreachable on node node-a",
            },
            &channels,
            base_time(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn events_list_and_detail_are_durable_and_group_deliveries() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;

        let response = notification_events(
            State(state.clone()),
            Query(NotificationEventsQuery {
                event_kind: None,
                before: None,
                limit: None,
            }),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = body_json(response).await;
        let items = value["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["eventId"], event_id);
        assert_eq!(items[0]["eventKind"], "incident");
        assert_eq!(items[0]["deliveries"][0]["state"], "pending");
        assert_eq!(items[0]["deliveries"][0]["destination"], "****6789");

        let response = notification_event_detail(
            State(state.clone()),
            Path(event_id.clone()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = body_json(response).await;
        assert_eq!(value["eventId"], event_id);
        assert_eq!(value["deliveries"].as_array().unwrap().len(), 1);
        assert!(!value.to_string().contains("123456789"));
        assert!(value.to_string().contains("****6789"));
    }

    #[tokio::test]
    async fn events_list_validates_event_kind_filter() {
        let (_dir, state, _provider) = test_state().await;
        let response = notification_events(
            State(state),
            Query(NotificationEventsQuery {
                event_kind: Some("bogus".to_owned()),
                before: None,
                limit: None,
            }),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn deliveries_list_filters_states_and_redacts_destinations() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::deliveries_for_event(&mut conn, &event_id)
                .await
                .unwrap()[0]
                .delivery_id
                .clone()
        };
        sqlx::query("UPDATE notification_deliveries SET state = 'dead_letter', attempt_count = 3, last_result = 'telegram_api_error 429' WHERE delivery_id = $1")
            .bind(&delivery_id)
            .execute(state.db().pool())
            .await
            .unwrap();

        let response = notification_deliveries(
            State(state.clone()),
            Query(NotificationDeliveriesQuery {
                state: Some("dead_letter".to_owned()),
                channel: None,
                before: None,
                limit: None,
            }),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = body_json(response).await;
        let items = value["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["deliveryId"], delivery_id);
        assert_eq!(items[0]["state"], "dead_letter");
        assert_eq!(items[0]["lastResult"], "telegram_api_error 429");
        assert!(!value.to_string().contains("123456789"));

        let response = notification_deliveries(
            State(state),
            Query(NotificationDeliveriesQuery {
                state: Some("succeeded".to_owned()),
                channel: None,
                before: None,
                limit: None,
            }),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        let value = body_json(response).await;
        assert!(value["items"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deliveries_list_rejects_unknown_state() {
        let (_dir, state, _provider) = test_state().await;
        let response = notification_deliveries(
            State(state),
            Query(NotificationDeliveriesQuery {
                state: Some("bogus".to_owned()),
                channel: None,
                before: None,
                limit: None,
            }),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        assert_eq!(value["error"]["fields"][0], "bogus");
    }

    #[tokio::test]
    async fn delivery_detail_shows_attempts_and_redacted_destination() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::deliveries_for_event(&mut conn, &event_id)
                .await
                .unwrap()[0]
                .delivery_id
                .clone()
        };
        sqlx::query(
            "INSERT INTO delivery_attempts (attempt_id, delivery_id, attempt_number, attempted_at, outcome, provider_result, error_kind, duration_ms, retry_after_seconds) VALUES ('att-1', $1, 1, '2026-03-01T00:00:05Z', 'failed', 'telegram_api_error 429', 'telegram_api', 120, 5)",
        )
        .bind(&delivery_id)
        .execute(state.db().pool())
        .await
        .unwrap();

        let response = notification_delivery_detail(
            State(state),
            Path(delivery_id),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = body_json(response).await;
        assert_eq!(
            value["attempts"][0]["providerResult"],
            "telegram_api_error 429"
        );
        assert_eq!(value["attempts"][0]["retryAfterSeconds"], 5);
        assert_eq!(
            value["event"]["summary"],
            "Incident opened: node.rpc_unreachable on node node-a"
        );
        assert!(!value.to_string().contains("123456789"));
    }

    #[tokio::test]
    async fn manual_retry_rearms_without_duplicating_and_audits() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::deliveries_for_event(&mut conn, &event_id)
                .await
                .unwrap()[0]
                .delivery_id
                .clone()
        };
        sqlx::query("UPDATE notification_deliveries SET state = 'dead_letter', attempt_count = 3 WHERE delivery_id = $1")
            .bind(&delivery_id)
            .execute(state.db().pool())
            .await
            .unwrap();

        let response = retry_delivery(
            State(state.clone()),
            Path(delivery_id.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body("req-1"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = body_json(response).await;
        assert_eq!(value["deliveryId"], delivery_id);
        assert_eq!(value["state"], "pending");
        assert!(value["auditEventId"].as_i64().unwrap() > 0);
        assert_eq!(value["requestId"], "req-1");
        assert_eq!(value["deduplicated"], false);

        // The Event count is unchanged: retry never duplicates the Event.
        let events = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notification_events")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(events, 1);
        let deliveries =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notification_deliveries")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(deliveries, 1);

        // Audit row exists with redacted body (no token, no chat id).
        let audit = sqlx::query_scalar::<_, String>(
            "SELECT after_json FROM audit_events WHERE event_kind = 'notification_delivery_retried'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert!(!audit.contains("123456789"));
        assert!(audit.contains("deliveryId"));
    }

    /// Story 30 (issue #207): a manual retry re-arms work on the same
    /// Delivery row; it never overwrites the recorded attempts. The next
    /// worker pass appends attempt N+1 with its own evidence, and the earlier
    /// failures stay readable as the reason the retry happened.
    #[tokio::test]
    async fn a_manual_retry_keeps_earlier_attempts_and_appends_the_next_one() {
        let (_dir, state, provider) = test_state().await;
        provider.results.lock().unwrap().clear();
        for _ in 0..3 {
            provider
                .results
                .lock()
                .unwrap()
                .push(Err(crate::notifications::SendError::Api {
                    code: 400,
                    retry_after: None,
                }));
        }
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = only_delivery_id(&state, &event_id).await;

        // Three real failed attempts drive the Delivery to dead_letter.
        for _ in 0..3 {
            sqlx::query(
                "UPDATE notification_deliveries SET next_attempt_at = '2020-01-01T00:00:00Z' WHERE delivery_id = $1",
            )
            .bind(&delivery_id)
            .execute(state.db().pool())
            .await
            .unwrap();
            assert_eq!(
                crate::notifications::process_due_deliveries(&state, &*provider)
                    .await
                    .unwrap(),
                1
            );
        }
        let dead = load_test_delivery(&state, &delivery_id).await;
        assert_eq!(dead.state, "dead_letter");
        assert_eq!(dead.attempt_count, 3);
        let before = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::attempts_for_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
        };
        assert_eq!(before.len(), 3);

        // The Owner's explicit retry only re-arms the row.
        let response = retry_command(&state, &delivery_id, "req-append").await;
        assert_eq!(response.status(), StatusCode::OK);
        let rearmed = load_test_delivery(&state, &delivery_id).await;
        assert_eq!(rearmed.state, "pending");
        assert_eq!(
            rearmed.attempt_count, 3,
            "a retry must not consume or reset an attempt"
        );
        assert_eq!(
            rearmed.last_result.as_deref(),
            Some("telegram_api_error 400"),
            "the failure evidence that motivated the retry is still on the row"
        );
        assert_eq!(rearmed.last_error_kind.as_deref(), Some("telegram_api"));
        let still_three = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::attempts_for_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
        };
        assert_eq!(
            serde_json::to_value(&still_three).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "re-arming rewrites no attempt row, not even its evidence"
        );

        // The provider succeeds now, so the next pass appends attempt 4.
        assert_eq!(
            crate::notifications::process_due_deliveries(&state, &*provider)
                .await
                .unwrap(),
            1
        );
        let after = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::attempts_for_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
        };
        assert_eq!(after.len(), 4, "the retry appends one new attempt");
        assert_eq!(
            serde_json::to_value(&after[..3]).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "the earlier attempts survive in full, including timestamps, error kinds, durations, and Retry-After values"
        );
        assert_eq!(after[3].attempt_number, 4);
        assert_eq!(after[3].outcome, "succeeded");
        assert_eq!(after[3].provider_result, "ok");
        let done = load_test_delivery(&state, &delivery_id).await;
        assert_eq!(done.state, "succeeded");
        assert_eq!(done.attempt_count, 4);
        // Still one Event and one Delivery: a retry re-sends, it does not
        // create new business facts.
        let events = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notification_events")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(events, 1);
        let deliveries =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notification_deliveries")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(deliveries, 1);
    }

    #[tokio::test]
    async fn duplicate_parallel_retries_are_refused() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::deliveries_for_event(&mut conn, &event_id)
                .await
                .unwrap()[0]
                .delivery_id
                .clone()
        };
        // pending = already queued → 409 even before any worker pass.
        let response = retry_delivery(
            State(state.clone()),
            Path(delivery_id.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body("req-1"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let value = body_json(response).await;
        assert_eq!(value["error"]["code"], "delivery_already_queued");
        assert_eq!(value["error"]["fields"][0], "deliveryId");

        // suppressed is not retryable.
        sqlx::query(
            "UPDATE notification_deliveries SET state = 'suppressed' WHERE delivery_id = $1",
        )
        .bind(&delivery_id)
        .execute(state.db().pool())
        .await
        .unwrap();
        let response = retry_delivery(
            State(state),
            Path(delivery_id),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body("req-1"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let value = body_json(response).await;
        assert_eq!(value["error"]["code"], "delivery_not_retryable");
        assert_eq!(value["error"]["fields"][1], "state");
    }

    #[tokio::test]
    async fn test_notification_is_separate_from_incidents_and_audited() {
        let (_dir, state, provider) = test_state().await;
        let response = test_notification_channel(
            State(state.clone()),
            Path("telegram".to_owned()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body("req-1"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = body_json(response).await;
        assert_eq!(value["state"], "failed");
        assert_eq!(value["lastResult"], "telegram_api_error 429");
        assert_eq!(value["lastErrorKind"], "telegram_api");
        assert_eq!(value["retryAfterSeconds"], 5);
        assert_eq!(value["requestId"], "req-1");
        assert_eq!(value["deduplicated"], false);
        let event_id = value["eventId"].as_str().unwrap().to_owned();

        let event = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::load_event(&mut conn, &event_id)
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(event.event_kind, "test");
        assert_eq!(event.incident_id, None);
        // No Incident was created by the test action.
        let incidents = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM alert_incidents")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(incidents, 0);
        // The provider saw exactly one test message.
        assert_eq!(provider.texts.lock().unwrap().len(), 1);
        assert!(provider.texts.lock().unwrap()[0].contains("TEST"));
        assert!(!provider.texts.lock().unwrap()[0].contains("fake-token"));

        let audit = sqlx::query_scalar::<_, String>(
            "SELECT after_json FROM audit_events WHERE event_kind = 'notification_test_sent'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert!(!audit.contains("fake-token"));
        assert!(!audit.contains("123456789"));
        assert!(audit.contains("\"requestId\""));
        assert!(audit.contains("\"eventId\""));
    }

    #[tokio::test]
    async fn test_notification_disabled_channel_is_conflict() {
        let (_dir, state, _provider) =
            test_state_with_channels(crate::config::NotificationChannels {
                telegram: Some(crate::config::TelegramChannel {
                    enabled: false,
                    token_file: "/unused".into(),
                    chat_id: "123456789".to_owned(),
                    max_attempts: 3,
                    retry_base_seconds: 60,
                }),
                ..Default::default()
            })
            .await;
        let response = test_notification_channel(
            State(state.clone()),
            Path("telegram".to_owned()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body("req-1"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let value = body_json(response).await;
        assert_eq!(value["error"]["code"], "channel_disabled");
        let events = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notification_events")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(events, 0);
    }

    #[tokio::test]
    async fn channels_list_and_detail_redact_provider_references() {
        let (_dir, state, _provider) = test_state().await;
        let response = notification_channels(State(state.clone()), Extension(session())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = body_json(response).await;
        let channels = value.as_array().unwrap();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0]["channelId"], "telegram");
        assert_eq!(channels[0]["destination"], "****6789");
        assert_eq!(channels[0]["providerRef"], "telegram-token");
        assert_eq!(channels[0]["maxAttempts"], 3);
        assert_eq!(channels[0]["retryBaseSeconds"], 60);
        assert!(!value.to_string().contains("fake-token"));

        let response = notification_channel_detail(
            State(state),
            Path("telegram".to_owned()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    // ---- Owner request ledger: dedup, conflict, cooldown, lookup --------

    async fn delivery_id_for(state: &AppState, event_id: &str) -> String {
        let mut conn = state.db().pool().acquire().await.unwrap();
        crate::notifications::deliveries_for_event(&mut conn, event_id)
            .await
            .unwrap()[0]
            .delivery_id
            .clone()
    }

    async fn test_command(state: &AppState, command_id: &str) -> Response {
        test_notification_channel(
            State(state.clone()),
            Path("telegram".to_owned()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(command_id),
        )
        .await
    }

    async fn retry_command(state: &AppState, delivery_id: &str, command_id: &str) -> Response {
        retry_delivery(
            State(state.clone()),
            Path(delivery_id.to_owned()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(command_id),
        )
        .await
    }

    #[tokio::test]
    async fn a_failed_test_notification_ledger_read_is_a_storage_failure() {
        let (_dir, state, _provider) = test_state().await;
        sqlx::query("ALTER TABLE notification_requests RENAME TO notification_requests_unreadable")
            .execute(state.db().pool())
            .await
            .unwrap();

        let response = test_command(&state, "req-db-failure").await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let value = body_json(response).await;
        assert_eq!(value["error"]["code"], "unavailable", "{value}");
        assert_eq!(value["error"]["message"], "Server database is unavailable");
    }

    #[tokio::test]
    async fn replayed_test_request_returns_the_same_server_result() {
        let (_dir, state, provider) = test_state().await;
        let first = test_command(&state, "req-replay").await;
        assert_eq!(first.status(), StatusCode::OK);
        let first_value = body_json(first).await;
        assert_eq!(first_value["deduplicated"], false);
        let event_id = first_value["eventId"].as_str().unwrap().to_owned();
        let delivery_id = first_value["deliveryId"].as_str().unwrap().to_owned();
        let audit_event_id = first_value["auditEventId"].as_i64().unwrap();

        let second = test_command(&state, "req-replay").await;
        assert_eq!(second.status(), StatusCode::OK);
        let second_value = body_json(second).await;
        assert_eq!(second_value["deduplicated"], true);
        assert_eq!(second_value["eventId"].as_str().unwrap(), event_id);
        assert_eq!(second_value["deliveryId"].as_str().unwrap(), delivery_id);
        assert_eq!(
            second_value["auditEventId"].as_i64().unwrap(),
            audit_event_id
        );
        assert_eq!(second_value["lastResult"], first_value["lastResult"]);

        // Exactly one Server command and one external handoff.
        assert_eq!(provider.texts.lock().unwrap().len(), 1);
        let events = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notification_events")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(events, 1);
        let requests = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notification_requests")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(requests, 1);
    }

    #[tokio::test]
    async fn a_request_id_reused_for_another_command_is_refused() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = delivery_id_for(&state, &event_id).await;
        assert_eq!(
            test_command(&state, "req-shared").await.status(),
            StatusCode::OK
        );

        let response = retry_command(&state, &delivery_id, "req-shared").await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let value = body_json(response).await;
        assert_eq!(value["error"]["code"], "notification_request_id_conflict");
    }

    /// Story 31 (issue #207): two Owner tabs that press Retry for the same
    /// Delivery at the same instant with the same request id collapse into one
    /// Server command -- one re-arm, one Audit row, one ledger entry.
    #[tokio::test]
    async fn concurrent_identical_retries_produce_one_command() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = delivery_id_for(&state, &event_id).await;
        sqlx::query("UPDATE notification_deliveries SET state = 'dead_letter', attempt_count = 3 WHERE delivery_id = $1")
            .bind(&delivery_id)
            .execute(state.db().pool())
            .await
            .unwrap();

        let (first, second) = tokio::join!(
            retry_command(&state, &delivery_id, "req-retry-concurrent"),
            retry_command(&state, &delivery_id, "req-retry-concurrent"),
        );
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(second.status(), StatusCode::OK);
        let first_value = body_json(first).await;
        let second_value = body_json(second).await;
        let deduplicated = [
            first_value["deduplicated"].clone(),
            second_value["deduplicated"].clone(),
        ];
        assert!(deduplicated.contains(&Value::Bool(false)));
        assert!(deduplicated.contains(&Value::Bool(true)));
        // Both tabs are told about the same durable command.
        assert_eq!(first_value["auditEventId"], second_value["auditEventId"]);

        let audits = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM audit_events WHERE event_kind = 'notification_delivery_retried'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(audits, 1, "one intent, one durable Audit row");
        let requests = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM notification_requests WHERE request_id = 'req-retry-concurrent'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(requests, 1);
        let rearmed = load_test_delivery(&state, &delivery_id).await;
        assert_eq!(rearmed.state, "pending");
        assert_eq!(rearmed.attempt_count, 3, "re-arming costs no attempt");
    }

    /// Story 32 (issue #207): a retry request id is bound to one intent --
    /// retrying a *different* Delivery with it is a changed intent, and the
    /// Server refuses instead of silently re-arming the wrong row.
    #[tokio::test]
    async fn a_retry_request_id_reused_for_another_delivery_is_refused() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let first = delivery_id_for(&state, &event_id).await;
        // A second, independent Event with its own dead-lettered Delivery.
        sqlx::query(
            "INSERT INTO notification_events (event_id, event_kind, incident_id, rule_key, subject_kind, subject_key, severity, summary, created_at) VALUES ('evt-other', 'test', NULL, NULL, NULL, NULL, 'info', 'other', '2026-03-01T00:00:00Z')",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO notification_deliveries (delivery_id, event_id, channel_kind, destination, state, created_at, updated_at) VALUES ('dl-other', 'evt-other', 'telegram', '****6789', 'dead_letter', '2026-03-01T00:00:00Z', '2026-03-01T00:00:00Z')",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE notification_deliveries SET state = 'dead_letter' WHERE delivery_id = $1",
        )
        .bind(&first)
        .execute(state.db().pool())
        .await
        .unwrap();

        assert_eq!(
            retry_command(&state, &first, "req-two-deliveries")
                .await
                .status(),
            StatusCode::OK
        );

        let second = retry_command(&state, "dl-other", "req-two-deliveries").await;
        assert_eq!(second.status(), StatusCode::CONFLICT);
        assert_eq!(
            body_json(second).await["error"]["code"],
            "notification_request_id_conflict"
        );
        // The refused command changed nothing about the other Delivery.
        assert_eq!(
            load_test_delivery(&state, "dl-other").await.state,
            "dead_letter"
        );
    }

    /// Story 32 (issue #207): a retry request id stays reconcilable for the
    /// same window as any other command, and an expired one reports Unknown
    /// rather than replaying a guess.
    #[tokio::test]
    async fn an_expired_retry_request_result_is_reported_as_unknown() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = delivery_id_for(&state, &event_id).await;
        let mut conn = state.db().pool().acquire().await.unwrap();
        crate::notifications::insert_notification_request(
            &mut conn,
            "req-expired-retry",
            "retry",
            &format!("retry:{delivery_id}"),
            Some(&event_id),
            &delivery_id,
            0,
            now_utc() - time::Duration::seconds(120),
            60,
        )
        .await
        .unwrap();
        drop(conn);

        let lookup = notification_request_result(
            State(state),
            Path("req-expired-retry".to_owned()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(lookup.status(), StatusCode::NOT_FOUND);
    }

    /// A retry the Owner just asked for is still subject to the pre-handoff
    /// policy check: a Silence that became effective after the re-arm
    /// suppresses the message instead of blindly resending it.
    #[tokio::test]
    async fn worker_suppresses_a_manually_rearmed_delivery_before_handoff() {
        let (_dir, state, provider) = test_state().await;
        provider.results.lock().unwrap().clear();
        for _ in 0..3 {
            provider
                .results
                .lock()
                .unwrap()
                .push(Err(crate::notifications::SendError::Api {
                    code: 400,
                    retry_after: None,
                }));
        }
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = only_delivery_id(&state, &event_id).await;

        // The Delivery is dead-lettered by three *real* failed handoffs, so
        // the history the Owner is retrying after actually exists.
        for _ in 0..3 {
            sqlx::query(
                "UPDATE notification_deliveries SET next_attempt_at = '2020-01-01T00:00:00Z' WHERE delivery_id = $1",
            )
            .bind(&delivery_id)
            .execute(state.db().pool())
            .await
            .unwrap();
            assert_eq!(
                crate::notifications::process_due_deliveries(&state, &*provider)
                    .await
                    .unwrap(),
                1
            );
        }
        assert_eq!(
            load_test_delivery(&state, &delivery_id).await.state,
            "dead_letter"
        );
        let before = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::attempts_for_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
        };
        assert_eq!(before.len(), 3);
        let handoffs_before = provider.texts.lock().unwrap().len();

        assert_eq!(
            retry_command(&state, &delivery_id, "req-rearmed-silence")
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            load_test_delivery(&state, &delivery_id).await.state,
            "pending"
        );

        // The Silence only becomes effective after the Owner's retry.
        insert_active_silence(state.db().pool(), "sil-rearmed").await;
        assert_eq!(
            crate::notifications::process_due_deliveries(&state, &*provider)
                .await
                .unwrap(),
            1
        );
        let delivery = load_test_delivery(&state, &delivery_id).await;
        assert_eq!(delivery.state, "suppressed");
        assert_eq!(
            delivery.last_result.as_deref(),
            Some("suppressed_by_silence:sil-rearmed")
        );
        // The re-armed work is never handed off, no fourth attempt is
        // recorded, and the three failures that motivated the retry are left
        // exactly as they were - a suppression is not a rewrite either.
        assert_eq!(delivery.attempt_count, 3);
        assert_eq!(
            provider.texts.lock().unwrap().len(),
            handoffs_before,
            "the re-armed Delivery is suppressed before handoff, so the provider is never called again"
        );
        let attempts = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::attempts_for_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
        };
        assert_eq!(
            serde_json::to_value(&attempts).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "suppressing a re-armed Delivery records no attempt and rewrites none"
        );
    }

    #[tokio::test]
    async fn a_second_test_inside_the_cooldown_is_refused_with_retry_after() {
        let (_dir, state, provider) = test_state().await;
        assert_eq!(
            test_command(&state, "req-cooldown-1").await.status(),
            StatusCode::OK
        );

        let second = test_command(&state, "req-cooldown-2").await;
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after = second
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap();
        assert!(retry_after > 0 && retry_after <= 30);
        let value = body_json(second).await;
        assert_eq!(value["error"]["code"], "test_cooldown_active");
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("seconds")
        );

        // The refused command never reached the provider or created an Event.
        assert_eq!(provider.texts.lock().unwrap().len(), 1);
        let events = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notification_events")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(events, 1);
    }

    #[tokio::test]
    async fn the_configured_cooldown_expires() {
        let (_dir, state, _provider) =
            test_state_with_channels(crate::config::NotificationChannels {
                telegram: Some(crate::config::TelegramChannel {
                    enabled: true,
                    token_file: tempfile::tempdir().unwrap().path().join("telegram-token"),
                    chat_id: "123456789".to_owned(),
                    max_attempts: 3,
                    retry_base_seconds: 60,
                }),
                test_cooldown_seconds: 1,
                dedup_retention_seconds: 60,
            })
            .await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = delivery_id_for(&state, &event_id).await;
        let mut conn = state.db().pool().acquire().await.unwrap();
        crate::notifications::insert_notification_request(
            &mut conn,
            "req-old",
            "test",
            "test:telegram",
            Some(&event_id),
            &delivery_id,
            0,
            now_utc() - time::Duration::seconds(30),
            60,
        )
        .await
        .unwrap();
        drop(conn);

        let response = test_command(&state, "req-new").await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = body_json(response).await;
        assert_eq!(value["deduplicated"], false);
    }

    #[tokio::test]
    async fn replayed_retry_request_does_not_rearm_again() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = delivery_id_for(&state, &event_id).await;
        sqlx::query("UPDATE notification_deliveries SET state = 'dead_letter', attempt_count = 3 WHERE delivery_id = $1")
            .bind(&delivery_id)
            .execute(state.db().pool())
            .await
            .unwrap();

        let first = retry_command(&state, &delivery_id, "req-retry").await;
        assert_eq!(first.status(), StatusCode::OK);
        let first_value = body_json(first).await;
        assert_eq!(first_value["deduplicated"], false);
        assert_eq!(first_value["state"], "pending");

        let second = retry_command(&state, &delivery_id, "req-retry").await;
        assert_eq!(second.status(), StatusCode::OK);
        let second_value = body_json(second).await;
        assert_eq!(second_value["deduplicated"], true);
        assert_eq!(second_value["state"], "pending");

        let retries = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM audit_events WHERE event_kind = 'notification_delivery_retried'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(retries, 1);
        let audit = sqlx::query_scalar::<_, String>(
            "SELECT after_json FROM audit_events WHERE event_kind = 'notification_delivery_retried'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert!(audit.contains("req-retry"));
    }

    #[tokio::test]
    async fn request_result_lookup_returns_the_recorded_command() {
        let (_dir, state, _provider) = test_state().await;
        let response = test_command(&state, "req-lookup").await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = body_json(response).await;
        let event_id = value["eventId"].as_str().unwrap().to_owned();
        let delivery_id = value["deliveryId"].as_str().unwrap().to_owned();
        let audit_event_id = value["auditEventId"].as_i64().unwrap();

        let lookup = notification_request_result(
            State(state.clone()),
            Path("req-lookup".to_owned()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(lookup.status(), StatusCode::OK);
        let body = body_json(lookup).await;
        assert_eq!(body["requestId"], "req-lookup");
        assert_eq!(body["commandKind"], "test");
        assert_eq!(body["eventId"].as_str().unwrap(), event_id);
        assert_eq!(
            body["delivery"]["deliveryId"].as_str().unwrap(),
            delivery_id
        );
        assert_eq!(body["auditEventId"].as_i64().unwrap(), audit_event_id);
        assert!(body["expiresAt"].as_str().unwrap() > body["createdAt"].as_str().unwrap());

        let unknown = notification_request_result(
            State(state),
            Path("req-unknown".to_owned()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        let body = body_json(unknown).await;
        assert_eq!(body["error"]["code"], "notification_request_not_found");
    }

    #[tokio::test]
    async fn an_expired_request_result_is_reported_as_unknown() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = delivery_id_for(&state, &event_id).await;
        let mut conn = state.db().pool().acquire().await.unwrap();
        crate::notifications::insert_notification_request(
            &mut conn,
            "req-expired",
            "test",
            "test:telegram",
            Some(&event_id),
            &delivery_id,
            0,
            now_utc() - time::Duration::seconds(120),
            60,
        )
        .await
        .unwrap();
        drop(conn);

        let lookup = notification_request_result(
            State(state),
            Path("req-expired".to_owned()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(lookup.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_missing_or_blank_request_id_is_rejected() {
        let (_dir, state, _provider) = test_state().await;
        let bodies = [
            Bytes::from_static(b"{}"),
            json_body(""),
            json_body("   "),
            json_body(&"a".repeat(129)),
        ];
        for body in bodies {
            let response = test_notification_channel(
                State(state.clone()),
                Path("telegram".to_owned()),
                mutation_headers(),
                Extension(session()),
                Extension(request_id()),
                body,
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let value = body_json(response).await;
            assert_eq!(value["error"]["code"], "notification_request_id_invalid");
        }
        let events = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notification_events")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(events, 0);
    }

    /// The durable cooldown clock must not count a command's own recorded
    /// attempt: a duplicate of a concurrent request is reconciled by the
    /// ledger's unique key, and PostgreSQL's READ COMMITTED snapshot can show
    /// this transaction the twin row committed after our own ledger read, so
    /// counting it would answer the duplicate 429 instead of replaying it.
    #[tokio::test]
    async fn a_request_id_is_not_its_own_cooldown_clock() {
        let (_dir, state, _provider) = test_state().await;
        let first = test_command(&state, "req-own-clock").await;
        assert_eq!(first.status(), StatusCode::OK);
        let mut conn = state.db().pool().acquire().await.unwrap();
        let other =
            crate::notifications::last_test_request_created_at(&mut conn, "req-other-clock")
                .await
                .unwrap();
        assert!(
            other.is_some(),
            "a different request id still sees the accepted test"
        );
        let own = crate::notifications::last_test_request_created_at(&mut conn, "req-own-clock")
            .await
            .unwrap();
        assert_eq!(
            own, None,
            "the request's own accepted test is not its cooldown"
        );
    }

    #[tokio::test]
    async fn concurrent_identical_requests_produce_one_command() {
        let (_dir, state, provider) = test_state().await;
        let (first, second) = tokio::join!(
            test_command(&state, "req-concurrent"),
            test_command(&state, "req-concurrent"),
        );
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(second.status(), StatusCode::OK);
        let first_value = body_json(first).await;
        let second_value = body_json(second).await;
        let deduplicated = [
            first_value["deduplicated"].clone(),
            second_value["deduplicated"].clone(),
        ];
        assert!(deduplicated.contains(&Value::Bool(false)));
        assert!(deduplicated.contains(&Value::Bool(true)));
        assert_eq!(first_value["eventId"], second_value["eventId"]);
        assert_eq!(provider.texts.lock().unwrap().len(), 1);
    }

    /// Two test commands with different request ids racing the cooldown must
    /// produce exactly one send and one refusal (issue #280). On the
    /// PostgreSQL work connections both once read "no test inside the
    /// cooldown" before either wrote its ledger row, and both reached the
    /// provider. Each round runs the two commands truly in parallel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn different_request_ids_racing_the_cooldown_send_exactly_once() {
        for round in 0..6 {
            let (_dir, state, provider) = test_state().await;
            let commands = ["a", "b"].map(|suffix| {
                let state = state.clone();
                let command_id = format!("req-race-{round}-{suffix}");
                tokio::spawn(async move { test_command(&state, &command_id).await.status() })
            });
            let mut statuses = Vec::new();
            for command in commands {
                statuses.push(command.await.unwrap());
            }
            statuses.sort();
            assert_eq!(
                statuses,
                vec![StatusCode::OK, StatusCode::TOO_MANY_REQUESTS],
                "round {round}: one command sends, the other is inside its cooldown"
            );
            assert_eq!(provider.texts.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn worker_processes_retry_schedule_until_dead_letter() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        // One provider failure per attempt: 3 attempts → dead letter.
        _provider.results.lock().unwrap().clear();
        for _ in 0..3 {
            _provider
                .results
                .lock()
                .unwrap()
                .push(Err(crate::notifications::SendError::Api {
                    code: 400,
                    retry_after: None,
                }));
        }
        let delivery_id = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::deliveries_for_event(&mut conn, &event_id)
                .await
                .unwrap()[0]
                .delivery_id
                .clone()
        };

        let processed = crate::notifications::process_due_deliveries(&state, &*_provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        let delivery = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::load_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(delivery.state, "retry_scheduled");
        assert_eq!(delivery.attempt_count, 1);
        assert!(delivery.next_attempt_at.is_some());

        // Force the retry due and process again.
        sqlx::query("UPDATE notification_deliveries SET next_attempt_at = '2020-01-01T00:00:00Z' WHERE delivery_id = $1")
            .bind(&delivery_id)
            .execute(state.db().pool())
            .await
            .unwrap();
        let processed = crate::notifications::process_due_deliveries(&state, &*_provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        sqlx::query("UPDATE notification_deliveries SET next_attempt_at = '2020-01-01T00:00:00Z' WHERE delivery_id = $1")
            .bind(&delivery_id)
            .execute(state.db().pool())
            .await
            .unwrap();
        let processed = crate::notifications::process_due_deliveries(&state, &*_provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        let delivery = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::load_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(delivery.state, "dead_letter");
        assert_eq!(delivery.attempt_count, 3);
        let attempts = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::attempts_for_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
        };
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[2].provider_result, "telegram_api_error 400");
    }

    #[tokio::test]
    async fn worker_repairs_stale_in_flight_deliveries() {
        let (_dir, state, provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::deliveries_for_event(&mut conn, &event_id)
                .await
                .unwrap()[0]
                .delivery_id
                .clone()
        };
        let stale_at = crate::auth::format_rfc3339(
            now_utc()
                - time::Duration::seconds(
                    crate::notifications::IN_FLIGHT_LEASE.as_secs() as i64 + 1,
                ),
        );
        sqlx::query(
            "UPDATE notification_deliveries SET state = 'in_flight', updated_at = $1 WHERE delivery_id = $2",
        )
        .bind(&stale_at)
        .bind(&delivery_id)
        .execute(state.db().pool())
        .await
        .unwrap();
        provider.results.lock().unwrap().clear();
        provider.results.lock().unwrap().push(Ok(()));
        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        let delivery = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::load_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(delivery.state, "succeeded");
        assert_eq!(delivery.attempt_count, 1);
    }

    #[tokio::test]
    async fn worker_marks_missing_channel_as_failed_config() {
        let (_dir, state, _provider) =
            test_state_with_channels(crate::config::NotificationChannels::default()).await;
        let mut conn = state.db().pool().acquire().await.unwrap();
        let event_id = crate::notifications::record_notification_event(
            &mut conn,
            crate::notifications::NotificationEventInput {
                kind: "incident",
                incident_id: None,
                rule_key: None,
                subject: None,
                severity: "info",
                summary: "summary",
            },
            &crate::config::NotificationChannels::default(),
            base_time(),
        )
        .await
        .unwrap();
        drop(conn);
        // Insert a delivery row directly for a channel that is no longer
        // configured: the worker must fail it terminally without retrying.
        sqlx::query(
            "INSERT INTO notification_deliveries (delivery_id, event_id, channel_kind, destination, state, created_at, updated_at) VALUES ('dl-orphan', $1, 'telegram', '****6789', 'pending', '2026-03-01T00:00:00Z', '2026-03-01T00:00:00Z')",
        )
        .bind(&event_id)
        .execute(state.db().pool())
        .await
        .unwrap();
        let processed = crate::notifications::process_due_deliveries(&state, &*_provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        let delivery = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::load_delivery(&mut conn, "dl-orphan")
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(delivery.state, "failed");
        assert_eq!(delivery.last_error_kind.as_deref(), Some("config"));
        assert_eq!(delivery.attempt_count, 0);
    }

    #[tokio::test]
    async fn worker_never_sends_on_a_disabled_channel() {
        let (_dir, state, provider) =
            test_state_with_channels(crate::config::NotificationChannels {
                telegram: Some(crate::config::TelegramChannel {
                    enabled: false,
                    token_file: "/unused".into(),
                    chat_id: "123456789".to_owned(),
                    max_attempts: 3,
                    retry_base_seconds: 60,
                }),
                ..Default::default()
            })
            .await;
        let mut conn = state.db().pool().acquire().await.unwrap();
        let event_id = crate::notifications::record_notification_event(
            &mut conn,
            crate::notifications::NotificationEventInput {
                kind: "incident",
                incident_id: None,
                rule_key: None,
                subject: None,
                severity: "info",
                summary: "summary",
            },
            state.channels(),
            base_time(),
        )
        .await
        .unwrap();
        drop(conn);

        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        let delivery = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            let delivery_id = crate::notifications::deliveries_for_event(&mut conn, &event_id)
                .await
                .unwrap()[0]
                .delivery_id
                .clone();
            crate::notifications::load_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
                .unwrap()
        };
        // Disabled = terminal config failure: never sent, no attempt
        // recorded, and no automatic retry.
        assert_eq!(delivery.state, "failed");
        assert_eq!(delivery.last_error_kind.as_deref(), Some("config"));
        assert_eq!(delivery.attempt_count, 0);
        // The provider was never invoked.
        assert_eq!(provider.texts.lock().unwrap().len(), 0);
    }

    /// Insert a Silence whose window covers the current instant. The test
    /// fixtures are created at the fixed `base_time()`; the worker's own
    /// `now_utc()` clock decides effectiveness, so the window is anchored
    /// to the real clock.
    async fn insert_active_silence(pool: &sqlx::AnyPool, silence_id: &str) {
        let now = time::OffsetDateTime::now_utc();
        sqlx::query("INSERT INTO silences (silence_id, matcher_kind, matcher_value, reason, starts_at, ends_at, created_by, created_at) VALUES ($1, 'node', 'node-a', 'planned', $2, $3, 'owner', $4)")
            .bind(silence_id)
            .bind(crate::auth::format_rfc3339(now - time::Duration::hours(1)))
            .bind(crate::auth::format_rfc3339(now + time::Duration::hours(1)))
            .bind(crate::auth::format_rfc3339(now))
            .execute(pool)
            .await
            .unwrap();
    }

    /// Insert a Maintenance Window for `node-a` covering the current
    /// instant, expecting `node.rpc_unreachable`.
    async fn insert_active_maintenance(pool: &sqlx::AnyPool, window_id: &str) {
        let now = time::OffsetDateTime::now_utc();
        sqlx::query("INSERT INTO maintenance_windows (window_id, scope_kind, scope_value, expected_rule_keys, reason, starts_at, ends_at, created_by, created_at) VALUES ($1, 'node', 'node-a', '[\"node.rpc_unreachable\"]', 'planned', $2, $3, 'owner', $4)")
            .bind(window_id)
            .bind(crate::auth::format_rfc3339(now - time::Duration::hours(1)))
            .bind(crate::auth::format_rfc3339(now + time::Duration::hours(1)))
            .bind(crate::auth::format_rfc3339(now))
            .execute(pool)
            .await
            .unwrap();
    }

    async fn only_delivery_id(state: &AppState, event_id: &str) -> String {
        let mut conn = state.db().pool().acquire().await.unwrap();
        crate::notifications::deliveries_for_event(&mut conn, event_id)
            .await
            .unwrap()[0]
            .delivery_id
            .clone()
    }

    async fn load_test_delivery(
        state: &AppState,
        delivery_id: &str,
    ) -> crate::notifications::DeliveryRow {
        let mut conn = state.db().pool().acquire().await.unwrap();
        crate::notifications::load_delivery(&mut conn, delivery_id)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn worker_rechecks_suppression_before_handoff() {
        let (_dir, state, provider) = test_state().await;
        provider.results.lock().unwrap().clear();
        provider.results.lock().unwrap().push(Ok(()));
        let event_id = seed_event(state.db().pool()).await;
        // The Delivery was queued with no active policy; this Silence only
        // becomes effective afterwards.
        insert_active_silence(state.db().pool(), "sil-handoff").await;
        let delivery_id = only_delivery_id(&state, &event_id).await;

        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        let delivery = load_test_delivery(&state, &delivery_id).await;
        assert_eq!(delivery.state, "suppressed");
        assert_eq!(
            delivery.last_result.as_deref(),
            Some("suppressed_by_silence:sil-handoff")
        );
        // No attempt was made: the message was never handed off.
        assert_eq!(delivery.attempt_count, 0);
        assert!(provider.texts.lock().unwrap().is_empty());
        let attempts = {
            let mut conn = state.db().pool().acquire().await.unwrap();
            crate::notifications::attempts_for_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
        };
        assert!(attempts.is_empty());
    }

    #[tokio::test]
    async fn worker_suppresses_a_scheduled_retry_before_its_next_attempt() {
        let (_dir, state, provider) = test_state().await;
        provider.results.lock().unwrap().clear();
        provider
            .results
            .lock()
            .unwrap()
            .push(Err(crate::notifications::SendError::Api {
                code: 429,
                retry_after: Some(5),
            }));
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = only_delivery_id(&state, &event_id).await;

        // First pass really hands the message off and schedules a retry.
        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        assert_eq!(
            load_test_delivery(&state, &delivery_id).await.state,
            "retry_scheduled"
        );
        assert_eq!(provider.texts.lock().unwrap().len(), 1);

        // A Maintenance Window becomes effective before the retry is due.
        insert_active_maintenance(state.db().pool(), "mnt-handoff").await;
        sqlx::query("UPDATE notification_deliveries SET next_attempt_at = '2020-01-01T00:00:00Z' WHERE delivery_id = $1")
            .bind(&delivery_id)
            .execute(state.db().pool())
            .await
            .unwrap();

        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        let delivery = load_test_delivery(&state, &delivery_id).await;
        assert_eq!(delivery.state, "suppressed");
        assert_eq!(
            delivery.last_result.as_deref(),
            Some("suppressed_by_maintenance:mnt-handoff")
        );
        // The retry was never handed off a second time; the first, already
        // handed-off message is not recalled.
        assert_eq!(provider.texts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn window_expiry_does_not_replay_a_suppressed_delivery() {
        let (_dir, state, provider) = test_state().await;
        provider.results.lock().unwrap().clear();
        provider.results.lock().unwrap().push(Ok(()));
        let event_id = seed_event(state.db().pool()).await;
        insert_active_silence(state.db().pool(), "sil-expiring").await;
        let delivery_id = only_delivery_id(&state, &event_id).await;

        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        assert_eq!(
            load_test_delivery(&state, &delivery_id).await.state,
            "suppressed"
        );

        // The window ends. `suppressed` is terminal: the next pass must
        // neither replay it nor invent a reminder.
        sqlx::query("UPDATE silences SET starts_at = '2020-01-01T00:00:00Z', ends_at = '2020-01-02T00:00:00Z' WHERE silence_id = 'sil-expiring'")
            .execute(state.db().pool())
            .await
            .unwrap();
        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 0);
        let delivery = load_test_delivery(&state, &delivery_id).await;
        assert_eq!(delivery.state, "suppressed");
        assert!(provider.texts.lock().unwrap().is_empty());
        // Exactly one Event and one Delivery: no replay, no new reminder.
        let event_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notification_events")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(event_count, 1);
        let delivery_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM notification_deliveries")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(delivery_count, 1);
    }

    /// A provider that makes a matching Silence effective while the message is
    /// being handed to the channel. The attempt has already passed the
    /// pre-handoff re-check, so it must complete and stay non-retractable.
    struct WindowOpeningProvider {
        pool: sqlx::AnyPool,
        texts: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl crate::notifications::DeliveryProvider for WindowOpeningProvider {
        async fn send(
            &self,
            channel: &crate::config::TelegramChannel,
            text: &str,
        ) -> Result<(), crate::notifications::SendError> {
            let _ = channel;
            self.texts.lock().expect("texts").push(text.to_owned());
            insert_active_silence(&self.pool, "sil-mid-flight").await;
            Ok(())
        }
    }

    async fn incident_facts(state: &AppState) -> (String, i64) {
        sqlx::query_as::<_, (String, i64)>(
            "SELECT state, sequence FROM alert_incidents WHERE incident_id = 'inc-1'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap()
    }

    async fn notification_totals(state: &AppState) -> (i64, i64) {
        let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notification_events")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        let deliveries: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notification_deliveries")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        (events, deliveries)
    }

    /// A matching Silence becoming effective while the provider is mid-send
    /// must not retract the message: the handoff already happened.
    #[tokio::test]
    async fn a_window_effective_during_handoff_does_not_retract_the_delivered_message() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = only_delivery_id(&state, &event_id).await;
        let provider = WindowOpeningProvider {
            pool: state.db().pool().clone(),
            texts: std::sync::Mutex::new(Vec::new()),
        };

        let processed = crate::notifications::process_due_deliveries(&state, &provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        // The Silence became effective during the send, after the re-check, so
        // the message completed and is non-retractable.
        let delivery = load_test_delivery(&state, &delivery_id).await;
        assert_eq!(delivery.state, "succeeded");
        assert_eq!(delivery.attempt_count, 1);
        assert_eq!(provider.texts.lock().unwrap().len(), 1);

        // The Silence is now effective, but the terminal success is not rewound
        // and a later pass sends nothing.
        let processed = crate::notifications::process_due_deliveries(&state, &provider)
            .await
            .unwrap();
        assert_eq!(processed, 0);
        assert_eq!(
            load_test_delivery(&state, &delivery_id).await.state,
            "succeeded"
        );
        assert_eq!(provider.texts.lock().unwrap().len(), 1);
    }

    /// An explicit, audited end of the matching Silence must not revive the
    /// terminal `suppressed` Delivery, and evaluation must not invent a
    /// reminder for the still-open Incident.
    #[tokio::test]
    async fn explicit_end_does_not_revive_a_suppressed_delivery_or_invent_a_reminder() {
        let (_dir, state, provider) = test_state().await;
        provider.results.lock().unwrap().clear();
        provider.results.lock().unwrap().push(Ok(()));
        let event_id = seed_event(state.db().pool()).await;
        insert_active_silence(state.db().pool(), "sil-ending").await;
        let delivery_id = only_delivery_id(&state, &event_id).await;

        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        assert_eq!(
            load_test_delivery(&state, &delivery_id).await.state,
            "suppressed"
        );
        let facts_before = incident_facts(&state).await;

        // The Owner explicitly ends the Silence through the audited cancellation.
        sqlx::query(
            "UPDATE silences SET cancelled_at = $1, cancelled_by = 'owner' WHERE silence_id = 'sil-ending'",
        )
        .bind(crate::auth::format_rfc3339(time::OffsetDateTime::now_utc()))
        .execute(state.db().pool())
        .await
        .unwrap();

        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 0);
        assert_eq!(
            load_test_delivery(&state, &delivery_id).await.state,
            "suppressed"
        );
        assert!(provider.texts.lock().unwrap().is_empty());

        // Evaluation is Incident-owned: it neither reruns suppression nor opens
        // a reminder because the Silence ended.
        let mut conn = state.db().pool().acquire().await.unwrap();
        crate::alerts::evaluate_rule(
            &mut conn,
            "node.rpc_unreachable",
            crate::alerts::SubjectKind::Node,
            "node-a",
            time::OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
        drop(conn);

        assert_eq!(incident_facts(&state).await, facts_before);
        assert_eq!(notification_totals(&state).await, (1, 1));
    }

    /// A Maintenance Window that expires after suppressing a Delivery must not
    /// replay it or create a new reminder.
    #[tokio::test]
    async fn maintenance_expiry_does_not_replay_a_suppressed_delivery() {
        let (_dir, state, provider) = test_state().await;
        provider.results.lock().unwrap().clear();
        provider.results.lock().unwrap().push(Ok(()));
        let event_id = seed_event(state.db().pool()).await;
        insert_active_maintenance(state.db().pool(), "mnt-expiring").await;
        let delivery_id = only_delivery_id(&state, &event_id).await;
        let facts_before = incident_facts(&state).await;

        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);
        let delivery = load_test_delivery(&state, &delivery_id).await;
        assert_eq!(delivery.state, "suppressed");
        assert_eq!(
            delivery.last_result.as_deref(),
            Some("suppressed_by_maintenance:mnt-expiring")
        );

        // The Window expires.
        sqlx::query(
            "UPDATE maintenance_windows SET starts_at = '2020-01-01T00:00:00Z', ends_at = '2020-01-02T00:00:00Z' WHERE window_id = 'mnt-expiring'",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 0);
        assert_eq!(
            load_test_delivery(&state, &delivery_id).await.state,
            "suppressed"
        );
        assert!(provider.texts.lock().unwrap().is_empty());
        assert_eq!(incident_facts(&state).await, facts_before);
        assert_eq!(notification_totals(&state).await, (1, 1));
    }

    #[tokio::test]
    async fn retry_delivery_rejects_invalid_request_id() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = delivery_id_for(&state, &event_id).await;
        sqlx::query("UPDATE notification_deliveries SET state = 'failed' WHERE delivery_id = $1")
            .bind(&delivery_id)
            .execute(state.db().pool())
            .await
            .unwrap();

        for bad_id in ["", "   ", &"a".repeat(129)] {
            let response = retry_command(&state, &delivery_id, bad_id).await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "invalid requestId {bad_id:?} must return 400"
            );
            let value = body_json(response).await;
            assert_eq!(value["error"]["code"], "notification_request_id_invalid");
        }
    }

    #[tokio::test]
    async fn concurrent_retry_delivery_with_distinct_request_ids_rearms_once() {
        let (_dir, state, _provider) = test_state().await;
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = delivery_id_for(&state, &event_id).await;

        for round in 0..20 {
            sqlx::query(
                "UPDATE notification_deliveries SET state = 'failed', next_attempt_at = NULL WHERE delivery_id = $1",
            )
            .bind(&delivery_id)
            .execute(state.db().pool())
            .await
            .unwrap();
            sqlx::query(
                "DELETE FROM audit_events WHERE event_kind = 'notification_delivery_retried'",
            )
            .execute(state.db().pool())
            .await
            .unwrap();

            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
            let r1 = tokio::spawn({
                let state = state.clone();
                let delivery_id = delivery_id.clone();
                let b = std::sync::Arc::clone(&barrier);
                async move {
                    b.wait().await;
                    retry_command(&state, &delivery_id, &format!("retry-a-{round}")).await
                }
            });
            let r2 = tokio::spawn({
                let state = state.clone();
                let delivery_id = delivery_id.clone();
                let b = std::sync::Arc::clone(&barrier);
                async move {
                    b.wait().await;
                    retry_command(&state, &delivery_id, &format!("retry-b-{round}")).await
                }
            });

            let (res1, res2) = tokio::join!(r1, r2);
            let (res1, res2) = (res1.unwrap(), res2.unwrap());
            let mut statuses = [res1.status(), res2.status()];
            statuses.sort_by_key(|s| s.as_u16());
            assert_eq!(
                statuses,
                [StatusCode::OK, StatusCode::CONFLICT],
                "round {round}: concurrent distinct retries must yield one 200 and one 409"
            );
            let conflict_body = if res1.status() == StatusCode::CONFLICT {
                body_json(res1).await
            } else {
                body_json(res2).await
            };
            assert_eq!(conflict_body["error"]["code"], "delivery_already_queued");

            let audits: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM audit_events WHERE event_kind = 'notification_delivery_retried'",
            )
            .fetch_one(state.db().pool())
            .await
            .unwrap();
            assert_eq!(
                audits, 1,
                "round {round}: only winning retry may write audit"
            );
        }
    }

    #[tokio::test]
    async fn worker_does_not_hijack_active_test_delivery() {
        struct SlowTestProvider {
            started: std::sync::Arc<tokio::sync::Notify>,
            release: std::sync::Arc<tokio::sync::Notify>,
            calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl crate::notifications::DeliveryProvider for SlowTestProvider {
            async fn send(
                &self,
                _channel: &crate::config::TelegramChannel,
                _text: &str,
            ) -> Result<(), crate::notifications::SendError> {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    self.started.notify_one();
                    self.release.notified().await;
                }
                Ok(())
            }
        }

        let (_dir, state, _provider) = test_state().await;
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let slow_provider = std::sync::Arc::new(SlowTestProvider {
            started: std::sync::Arc::clone(&started),
            release: std::sync::Arc::clone(&release),
            calls: std::sync::Arc::clone(&calls),
        });

        let test_state = state.clone();
        let test_provider = std::sync::Arc::clone(&slow_provider);
        let test_handle = tokio::spawn(async move {
            crate::notifications::send_test_delivery(
                &test_state,
                &*test_provider,
                "info",
                "active test",
                "req-active-test",
                "owner",
            )
            .await
        });

        started.notified().await;

        let worker_processed =
            crate::notifications::process_due_deliveries(&state, &*slow_provider)
                .await
                .unwrap();
        assert_eq!(
            worker_processed, 0,
            "worker must not hijack an active in-flight test delivery"
        );

        release.notify_one();
        let outcome = test_handle
            .await
            .unwrap()
            .expect("test delivery must finish cleanly without duplicate-attempt 503");
        assert_eq!(outcome.delivery.state, "succeeded");
        assert_eq!(outcome.delivery.attempt_count, 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let mut conn = state.db().pool().acquire().await.unwrap();
        let attempts =
            crate::notifications::attempts_for_delivery(&mut conn, &outcome.delivery.delivery_id)
                .await
                .unwrap();
        assert_eq!(attempts.len(), 1);
    }

    #[tokio::test]
    async fn worker_renews_heartbeat_during_delivery_batch() {
        struct HeartbeatCheckingProvider {
            state: AppState,
            calls: std::sync::atomic::AtomicUsize,
        }

        #[async_trait::async_trait]
        impl crate::notifications::DeliveryProvider for HeartbeatCheckingProvider {
            async fn send(
                &self,
                _channel: &crate::config::TelegramChannel,
                _text: &str,
            ) -> Result<(), crate::notifications::SendError> {
                let idx = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if idx == 0 {
                    // Simulate a slow send making the notification worker's
                    // pre-pass heartbeat stale before the next item.
                    self.state.set_critical_worker_heartbeat_for_test(
                        crate::http::NOTIFICATION_WORKER_HEARTBEAT_INDEX,
                        1,
                    );
                }
                Ok(())
            }
        }

        let (_dir, state, _provider) = test_state().await;
        state.mark_critical_worker_heartbeat(crate::http::ALERT_WORKER_HEARTBEAT_INDEX);
        state.mark_critical_worker_heartbeat(crate::http::NOTIFICATION_WORKER_HEARTBEAT_INDEX);
        state.mark_critical_worker_heartbeat(crate::http::OPERATION_WORKER_HEARTBEAT_INDEX);

        let _ev1 = seed_event(state.db().pool()).await;
        let _ev2 = seed_event(state.db().pool()).await;

        let provider = HeartbeatCheckingProvider {
            state: state.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let processed = crate::notifications::process_due_deliveries(&state, &provider)
            .await
            .unwrap();
        assert_eq!(processed, 2);
        assert!(
            state.critical_workers_healthy(),
            "per-delivery heartbeat renewal must keep critical workers healthy across a batch"
        );
    }

    #[tokio::test]
    async fn worker_survives_overflowing_retry_after() {
        let (_dir, state, provider) = test_state().await;
        provider.results.lock().unwrap().clear();
        provider
            .results
            .lock()
            .unwrap()
            .push(Err(crate::notifications::SendError::Api {
                code: 429,
                retry_after: Some(i64::MAX),
            }));
        let event_id = seed_event(state.db().pool()).await;
        let delivery_id = only_delivery_id(&state, &event_id).await;

        let processed = crate::notifications::process_due_deliveries(&state, &*provider)
            .await
            .unwrap();
        assert_eq!(processed, 1);

        let delivery = load_test_delivery(&state, &delivery_id).await;
        assert_eq!(delivery.state, "retry_scheduled");
        assert_eq!(delivery.retry_after_seconds, Some(86_400));
        assert!(crate::auth::parse_rfc3339(delivery.next_attempt_at.as_deref().unwrap()).is_some());
    }
}
