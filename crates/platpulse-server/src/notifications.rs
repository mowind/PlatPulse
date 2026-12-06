//! Notification Events and Delivery (issue #49).
//!
//! Notification Events are durable business records of an Incident
//! transition (or an Owner test action); Notification Deliveries are the
//! per-channel/destination attempts of one Event. Delivery is
//! at-least-once, never exactly-once: an Event and its Outbox rows are
//! written in the same transaction as the Incident transition, automatic
//! retries are bounded with exponential backoff and provider Retry-After,
//! exhausted Deliveries reach DeadLetter, and a manual Owner retry
//! re-arms the same Delivery row -- it never creates a duplicate Event or
//! business transition. Provider tokens live in dedicated secret files and
//! never enter the database, DTOs, logs, or Audit rows; destinations and
//! provider results are redacted by construction.

use crate::http::realtime::AdminResource;
use std::path::Path;
use std::time::Duration;

use crate::alerts::{SubjectKind, suppressions_for_subject};
use crate::auth::{format_rfc3339, insert_audit_event, now_utc, parse_rfc3339};
use crate::config::{NotificationChannels, TelegramChannel};
use async_trait::async_trait;
use serde::Serialize;
use sqlx::AnyConnection;
use sqlx::FromRow;
use time::OffsetDateTime;
use utoipa::ToSchema;

/// Delivery worker poll cadence (the worker survives
/// restarts; a crash mid-send is repaired on the next pass).
pub const DELIVERY_INTERVAL: Duration = Duration::from_secs(5);

/// Upper bound for one exponential backoff step.
const MAX_BACKOFF_SECS: i64 = 3600;

/// Upper bound for provider `Retry-After` delays (24 hours) so extreme
/// values cannot overflow timestamp arithmetic or wedge retries.
const MAX_RETRY_AFTER_SECS: i64 = 86_400;

/// Lease duration for an `in_flight` Delivery before background crash recovery
/// may re-queue it. Must remain well above the outbound provider timeout so
/// active sends are never hijacked.
pub const IN_FLIGHT_LEASE: Duration = Duration::from_secs(60);

const TELEGRAM_API_BASE_URL: &str = "https://api.telegram.org";
const TELEGRAM_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TELEGRAM_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_TOKEN_FILE_BYTES: u64 = 4096;

/// Per-pass batch bound so one pass never monopolizes the single
/// SQLite connection.
const BATCH_LIMIT: i64 = 20;

pub const DELIVERY_STATES: &[&str] = &[
    "pending",
    "in_flight",
    "retry_scheduled",
    "succeeded",
    "failed",
    "dead_letter",
    "suppressed",
    "cancelled",
];

/// Redacted, fixed-vocabulary Delivery result recorded when a subject's
/// deletion cancels a not-yet-sent Delivery (design §15.7, issue #175).
pub const CANCELLED_SUBJECT_DELETED: &str = "cancelled_subject_deleted";

/// One Notification Delivery row (redacted by construction: `destination`
/// is a masked summary and `last_result` is a fixed provider vocabulary,
/// never raw provider output).
#[derive(Debug, Clone, Serialize, ToSchema, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryRow {
    pub delivery_id: String,
    pub event_id: String,
    pub channel_kind: String,
    pub destination: String,
    pub state: String,
    pub attempt_count: i64,
    pub next_attempt_at: Option<String>,
    pub last_attempt_at: Option<String>,
    pub last_result: Option<String>,
    pub last_error_kind: Option<String>,
    pub retry_after_seconds: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

/// One recorded provider attempt (redacted provider result).
#[derive(Debug, Clone, Serialize, ToSchema, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct AttemptRow {
    pub attempt_id: String,
    pub delivery_id: String,
    pub attempt_number: i64,
    pub attempted_at: String,
    pub outcome: String,
    pub provider_result: String,
    pub error_kind: Option<String>,
    pub duration_ms: Option<i64>,
    pub retry_after_seconds: Option<i64>,
}

/// One Notification Event.
#[derive(Debug, Clone, Serialize, ToSchema, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct EventRow {
    pub event_id: String,
    pub event_kind: String,
    pub incident_id: Option<String>,
    pub rule_key: Option<String>,
    pub subject_kind: Option<String>,
    pub subject_key: Option<String>,
    pub severity: String,
    pub summary: String,
    pub created_at: String,
}

/// The provider outcome of one send. The error vocabulary is fixed so
/// provider output is never persisted raw: `provider_result` strings are
/// derived from these variants only.
#[derive(Debug)]
pub enum SendError {
    /// The provider returned a business error (Telegram `error_code`).
    /// `retry_after` carries the provider's 429 Retry-After when present.
    Api { code: i64, retry_after: Option<i64> },
    /// Transport-level failure (DNS, connect, TLS, reset).
    Network,
    /// The provider did not answer within the client timeout.
    Timeout,
    /// The channel cannot be used right now (missing token file, disabled
    /// channel). Retrying automatically cannot help.
    Config { reason: String },
}

impl SendError {
    pub fn error_kind(&self) -> &'static str {
        match self {
            SendError::Api { .. } => "telegram_api",
            SendError::Network => "network",
            SendError::Timeout => "timeout",
            SendError::Config { .. } => "config",
        }
    }

    /// Redacted, fixed-vocabulary provider result for storage and DTOs.
    pub fn provider_result(&self) -> String {
        match self {
            SendError::Api { code, .. } => format!("telegram_api_error {code}"),
            SendError::Network => "telegram_network_error".to_owned(),
            SendError::Timeout => "telegram_timeout".to_owned(),
            SendError::Config { reason } => format!("channel_config_error: {reason}"),
        }
    }

    pub fn retry_after_seconds(&self) -> Option<i64> {
        match self {
            SendError::Api { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// Deterministic delivery double used in development mode (e2e and local
/// development): every send fails with a fixed API error, so delivery
/// state machines, bounded retry, and DeadLetter behavior are fully
/// observable without touching a real provider or the network. Production
/// always uses `TelegramProvider`; tests inject their own doubles.
pub struct DevNullProvider;

#[async_trait]
impl DeliveryProvider for DevNullProvider {
    async fn send(&self, _channel: &TelegramChannel, _text: &str) -> Result<(), SendError> {
        Err(SendError::Api {
            code: 401,
            retry_after: None,
        })
    }
}

/// The real external adapter seam for notification channels.
/// The Server's only production implementation is Telegram; tests inject
/// deterministic doubles through the same seam.
#[async_trait]
pub trait DeliveryProvider: Send + Sync {
    async fn send(&self, channel: &TelegramChannel, text: &str) -> Result<(), SendError>;
}

fn clamp_retry_after(secs: i64) -> Option<i64> {
    (secs > 0).then(|| secs.min(MAX_RETRY_AFTER_SECS))
}

fn compute_retry_schedule(
    now: OffsetDateTime,
    backoff_base: i64,
    attempt_number: i64,
    retry_after: Option<i64>,
) -> (OffsetDateTime, Option<i64>) {
    let shift = attempt_number.saturating_sub(1).clamp(0, 62) as u32;
    let backoff = backoff_base
        .max(1)
        .saturating_mul(1i64 << shift)
        .min(MAX_BACKOFF_SECS);
    let bounded_retry_after = retry_after.and_then(clamp_retry_after);
    let wait = bounded_retry_after
        .map(|secs| secs.max(backoff))
        .unwrap_or(backoff)
        .clamp(1, MAX_RETRY_AFTER_SECS);
    let next = now
        .checked_add(time::Duration::seconds(wait))
        .unwrap_or(now);
    (next, bounded_retry_after)
}

/// Parse a Telegram Bot API response into the fixed provider vocabulary.
/// Telegram reports failures as `{ok:false, error_code, description}` —
/// normally on a non-2xx HTTP status but occasionally on 200 — and the
/// 429 Retry-After lives under `parameters.retry_after`. Only the code and
/// the explicit Retry-After survive; descriptions are never stored or
/// logged.
fn parse_telegram_response(status: u16, body: &serde_json::Value) -> Result<(), SendError> {
    let ok = body.get("ok").and_then(|value| value.as_bool()) == Some(true);
    let code = body
        .get("error_code")
        .and_then(|value| value.as_i64())
        .unwrap_or(i64::from(status));
    let retry_after = body
        .get("parameters")
        .and_then(|parameters| parameters.get("retry_after"))
        .and_then(|value| value.as_i64())
        .or_else(|| body.get("retry_after").and_then(|value| value.as_i64()))
        .and_then(clamp_retry_after);
    if ok && (200..300).contains(&status) {
        return Ok(());
    }
    Err(SendError::Api { code, retry_after })
}

fn read_token_file(path: &Path) -> Result<String, SendError> {
    use std::io::Read;
    let file = crate::file_security::open_readonly(path).map_err(|_| SendError::Config {
        reason: "token file unreadable".to_owned(),
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_TOKEN_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| SendError::Config {
            reason: "token file unreadable".to_owned(),
        })?;
    if bytes.len() as u64 > MAX_TOKEN_FILE_BYTES {
        return Err(SendError::Config {
            reason: "token file exceeds size limit".to_owned(),
        });
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| SendError::Config {
        reason: "token file is not valid UTF-8".to_owned(),
    })?;
    let token = text.trim().to_owned();
    if token.is_empty() {
        return Err(SendError::Config {
            reason: "token file empty".to_owned(),
        });
    }
    Ok(token)
}

/// Telegram Bot API sender (the approved Phase 2 delivery path). The bot
/// token is read from the configured secret file for every send, so
/// rotation takes effect without a restart and the token never lives in
/// the process beyond one send.
pub struct TelegramProvider {
    http: reqwest::Client,
    api_base_url: String,
}

impl Default for TelegramProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl TelegramProvider {
    pub fn new() -> Self {
        Self::with_base_url(TELEGRAM_API_BASE_URL, TELEGRAM_REQUEST_TIMEOUT)
    }

    fn with_base_url(base_url: &str, timeout: Duration) -> Self {
        let http = crate::outbound_http::client_builder(timeout)
            .build()
            .expect("reqwest client builds");
        Self {
            http,
            api_base_url: base_url.trim_end_matches('/').to_owned(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_tests(base_url: &str, timeout: Duration) -> Self {
        Self::with_base_url(base_url, timeout)
    }

    async fn send_inner(&self, token: &str, chat_id: &str, text: &str) -> Result<(), SendError> {
        let url = format!("{}/bot{token}/sendMessage", self.api_base_url);
        // The URL embeds the token; it is never logged. Errors below are
        // mapped onto the fixed vocabulary, never the raw body.
        let response = self
            .http
            .post(&url)
            .json(&serde_json::json!({
                "chat_id": chat_id,
                "text": text,
                "disable_web_page_preview": true,
            }))
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    SendError::Timeout
                } else {
                    SendError::Network
                }
            })?;
        let status = response.status();
        if status.is_redirection() {
            return Err(SendError::Api {
                code: i64::from(status.as_u16()),
                retry_after: None,
            });
        }
        let body_bytes =
            crate::outbound_http::read_bounded_body(response, MAX_TELEGRAM_RESPONSE_BYTES)
                .await
                .map_err(|error| match error {
                    crate::outbound_http::BoundedBodyError::Timeout => SendError::Timeout,
                    crate::outbound_http::BoundedBodyError::TooLarge
                    | crate::outbound_http::BoundedBodyError::Read(_) => SendError::Network,
                })?;
        let body: serde_json::Value = match serde_json::from_slice(&body_bytes) {
            Ok(body) => body,
            Err(_) => {
                return Err(SendError::Api {
                    code: i64::from(status.as_u16()),
                    retry_after: None,
                });
            }
        };
        parse_telegram_response(status.as_u16(), &body)
    }
}

#[async_trait]
impl DeliveryProvider for TelegramProvider {
    async fn send(&self, channel: &TelegramChannel, text: &str) -> Result<(), SendError> {
        let token_path = channel.token_file.clone();
        let token = tokio::task::spawn_blocking(move || read_token_file(&token_path))
            .await
            .map_err(|_| SendError::Config {
                reason: "token file unreadable".to_owned(),
            })??;
        self.send_inner(&token, &channel.chat_id, text).await
    }
}

/// Mask a destination for storage and display: only the last four
/// characters survive (`****1234`); shorter values are fully masked. The
/// full destination never enters DTOs, Audit bodies, or logs.
pub fn redact_destination(chat_id: &str) -> String {
    let char_count = chat_id.chars().count();
    if char_count <= 4 {
        "****".to_owned()
    } else {
        let suffix: String = chat_id.chars().skip(char_count - 4).collect();
        format!("****{suffix}")
    }
}

/// Redacted provider reference for a configured channel: only the secret
/// file base name is exposed, never the directory or the token.
pub fn provider_reference(token_file: &Path) -> String {
    token_file
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("secret")
        .to_owned()
}

/// Compose the message text sent to a channel for one Event. Content is
/// Server-owned and bounded (Telegram's limit is 4096 characters).
pub fn message_text(event: &EventRow) -> String {
    let tag = match event.event_kind.as_str() {
        "test" => "TEST",
        _ => "ALERT",
    };
    match (&event.rule_key, &event.subject_kind, &event.subject_key) {
        (Some(rule), Some(kind), Some(subject)) => format!(
            "[PlatPulse {tag}] {severity} {rule}\n{kind} {subject}\n{summary}",
            severity = event.severity.to_uppercase(),
            summary = event.summary,
        ),
        _ => format!("[PlatPulse {tag}] {summary}", summary = event.summary),
    }
}

// ---------------------------------------------------------------------------
// Event + Outbox creation (design §8.3: same transaction as the Incident
// transition)
// ---------------------------------------------------------------------------

/// One Notification Event to record. Test events carry no
/// Incident/subject context.
pub struct NotificationEventInput<'a> {
    pub kind: &'a str,
    pub incident_id: Option<&'a str>,
    pub rule_key: Option<&'a str>,
    pub subject: Option<(SubjectKind, &'a str)>,
    pub severity: &'a str,
    pub summary: &'a str,
}

/// Create one durable Notification Event plus one Delivery per configured
/// channel inside the caller's transaction. Active Silence/Maintenance
/// policies suppress Delivery at creation time: suppressed
/// Deliveries are never sent and are not retryable. Returns the Event id.
pub async fn record_notification_event(
    executor: &mut AnyConnection,
    input: NotificationEventInput<'_>,
    channels: &NotificationChannels,
    now: OffsetDateTime,
) -> Result<String, sqlx::Error> {
    let event_id = uuid::Uuid::new_v4().to_string();
    let created_at = format_rfc3339(now);
    sqlx::query(
        "INSERT INTO notification_events (event_id, event_kind, incident_id, rule_key, subject_kind, subject_key, severity, summary, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(&event_id)
    .bind(input.kind)
    .bind(input.incident_id)
    .bind(input.rule_key)
    .bind(input.subject.as_ref().map(|(kind, _)| kind.as_str()))
    .bind(input.subject.as_ref().map(|(_, key)| *key))
    .bind(input.severity)
    .bind(input.summary)
    .bind(&created_at)
    .execute(&mut *executor)
    .await?;

    let suppressed = match (input.kind, input.rule_key, input.subject) {
        ("incident", Some(rule_key), Some((subject_kind, subject_key))) => {
            let matches =
                suppressions_for_subject(executor, rule_key, subject_kind, subject_key, now)
                    .await?;
            matches
                .first()
                .map(|matched| format!("suppressed_by_{}:{}", matched.kind, matched.id))
        }
        _ => None,
    };

    if let Some(telegram) = channels.telegram() {
        let delivery_id = uuid::Uuid::new_v4().to_string();
        let (state, last_result) = match &suppressed {
            Some(reason) => ("suppressed", Some(reason.as_str())),
            None => ("pending", None),
        };
        sqlx::query(
            "INSERT INTO notification_deliveries (delivery_id, event_id, channel_kind, destination, state, attempt_count, next_attempt_at, last_attempt_at, last_result, last_error_kind, retry_after_seconds, created_at, updated_at) VALUES ($1, $2, 'telegram', $3, $4, 0, NULL, NULL, $5, NULL, NULL, $6, $7)",
        )
        .bind(&delivery_id)
        .bind(&event_id)
        .bind(redact_destination(&telegram.chat_id))
        .bind(state)
        .bind(last_result)
        .bind(&created_at)
        .bind(&created_at)
        .execute(&mut *executor)
        .await?;
    }
    Ok(event_id)
}

/// A test Notification Event (event_kind `test`): created by the Owner
/// action, never derived from an Incident transition, and always audited
/// by the caller. Test Deliveries are never suppressed.
pub async fn record_test_event(
    executor: &mut AnyConnection,
    severity: &str,
    summary: &str,
    channels: &NotificationChannels,
    now: OffsetDateTime,
) -> Result<String, sqlx::Error> {
    record_notification_event(
        executor,
        NotificationEventInput {
            kind: "test",
            incident_id: None,
            rule_key: None,
            subject: None,
            severity,
            summary,
        },
        channels,
        now,
    )
    .await
}

// ---------------------------------------------------------------------------
// Delivery state machine
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum RetryError {
    NotFound,
    AlreadyQueued,
    NotRetryable {
        state: String,
    },
    /// The Delivery read or re-arm failed in storage.
    Database(sqlx::Error),
}

/// Manual Owner retry: re-arms an existing Delivery for the worker. It
/// never creates a new Event, Incident, or Delivery row; the next worker
/// pass records a fresh attempt on the same row. Duplicate parallel
/// retries are refused by the Server (pending/in_flight rows are already
/// queued). Suppressed and succeeded Deliveries are not retryable.
pub async fn rearm_delivery(
    executor: &mut AnyConnection,
    delivery_id: &str,
    now: OffsetDateTime,
) -> Result<DeliveryRow, RetryError> {
    let updated_at = format_rfc3339(now);
    for attempt in 0..2 {
        let current: Option<String> =
            sqlx::query_scalar("SELECT state FROM notification_deliveries WHERE delivery_id = $1")
                .bind(delivery_id)
                .fetch_optional(&mut *executor)
                .await
                .map_err(RetryError::Database)?;
        let Some(state) = current else {
            return Err(RetryError::NotFound);
        };
        if matches!(state.as_str(), "pending" | "in_flight") {
            return Err(RetryError::AlreadyQueued);
        }
        if !matches!(state.as_str(), "retry_scheduled" | "failed" | "dead_letter") {
            return Err(RetryError::NotRetryable { state });
        }
        let updated = sqlx::query(
            "UPDATE notification_deliveries SET state = 'pending', next_attempt_at = NULL, updated_at = $1 WHERE delivery_id = $2 AND state = $3",
        )
        .bind(&updated_at)
        .bind(delivery_id)
        .bind(&state)
        .execute(&mut *executor)
        .await
        .map_err(RetryError::Database)?;
        if updated.rows_affected() > 0 {
            return load_delivery(executor, delivery_id)
                .await
                .map_err(RetryError::Database)?
                .ok_or(RetryError::NotFound);
        }
        if attempt == 1 {
            return Err(RetryError::AlreadyQueued);
        }
    }
    unreachable!("loop returns within two attempts")
}

pub async fn load_delivery(
    executor: &mut AnyConnection,
    delivery_id: &str,
) -> Result<Option<DeliveryRow>, sqlx::Error> {
    let row = sqlx::query_as::<_, DeliveryRow>(
        "SELECT delivery_id, event_id, channel_kind, destination, state, attempt_count, next_attempt_at, last_attempt_at, last_result, last_error_kind, retry_after_seconds, created_at, updated_at FROM notification_deliveries WHERE delivery_id = $1",
    )
    .bind(delivery_id)
    .fetch_optional(&mut *executor)
    .await?;
    Ok(row)
}

pub async fn load_event(
    executor: &mut AnyConnection,
    event_id: &str,
) -> Result<Option<EventRow>, sqlx::Error> {
    let row = sqlx::query_as::<_, EventRow>(
        "SELECT event_id, event_kind, incident_id, rule_key, subject_kind, subject_key, severity, summary, created_at FROM notification_events WHERE event_id = $1",
    )
    .bind(event_id)
    .fetch_optional(&mut *executor)
    .await?;
    Ok(row)
}

pub async fn deliveries_for_event(
    executor: &mut AnyConnection,
    event_id: &str,
) -> Result<Vec<DeliveryRow>, sqlx::Error> {
    let rows = sqlx::query_as::<_, DeliveryRow>(
        "SELECT delivery_id, event_id, channel_kind, destination, state, attempt_count, next_attempt_at, last_attempt_at, last_result, last_error_kind, retry_after_seconds, created_at, updated_at FROM notification_deliveries WHERE event_id = $1 ORDER BY created_at",
    )
    .bind(event_id)
    .fetch_all(&mut *executor)
    .await?;
    Ok(rows)
}

pub async fn attempts_for_delivery(
    executor: &mut AnyConnection,
    delivery_id: &str,
) -> Result<Vec<AttemptRow>, sqlx::Error> {
    let rows = sqlx::query_as::<_, AttemptRow>(
        "SELECT attempt_id, delivery_id, attempt_number, attempted_at, outcome, provider_result, error_kind, duration_ms, retry_after_seconds FROM delivery_attempts WHERE delivery_id = $1 ORDER BY attempt_number",
    )
    .bind(delivery_id)
    .fetch_all(&mut *executor)
    .await?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// Owner command request ledger (issue #206, design §15.7)
// ---------------------------------------------------------------------------

/// Longest accepted Owner-supplied request id; mirrors the ledger CHECK.
pub const REQUEST_ID_MAX_LEN: usize = 128;

/// One durable Server command/result association created by an Owner test or
/// manual retry. The Server uses it for request-level dedup and the Audit
/// link; the referenced Delivery remains the authoritative provider outcome.
/// It is never a claim that the external provider delivered exactly once.
#[derive(Debug, Clone, Serialize, ToSchema, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct NotificationRequestRow {
    pub request_id: String,
    pub command_kind: String,
    pub intent_fingerprint: String,
    pub event_id: Option<String>,
    pub delivery_id: String,
    pub audit_event_id: i64,
    pub created_at: String,
    pub expires_at: String,
}

/// The intent a request id is pinned to: a test targets a channel, a retry
/// targets one exact Delivery. Reusing a request id for a different intent is
/// a conflict, never a silent second external action.
pub fn request_intent_fingerprint(command_kind: &str, target: &str) -> String {
    format!("{command_kind}:{target}")
}

/// An Owner-supplied request id is opaque to the Server; only its shape is
/// validated so ledger keys stay bounded. A blank id is not a usable identity,
/// and the bound is counted in characters so a non-ASCII id of the documented
/// length is not rejected on bytes alone.
pub fn validate_request_id(request_id: &str) -> bool {
    !request_id.trim().is_empty() && request_id.chars().count() <= REQUEST_ID_MAX_LEN
}

/// Delete request rows whose result is no longer queryable. Called inside an
/// accepted command's transaction, so pruning never races a lookup.
pub async fn prune_expired_notification_requests(
    executor: &mut AnyConnection,
    now: OffsetDateTime,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM notification_requests WHERE expires_at <= $1")
        .bind(format_rfc3339(now))
        .execute(&mut *executor)
        .await?;
    Ok(result.rows_affected())
}

/// Load a still-queryable request row. An expired row reads as absent, so a
/// read-only result lookup never has to write.
pub async fn load_notification_request(
    executor: &mut AnyConnection,
    request_id: &str,
    now: OffsetDateTime,
) -> Result<Option<NotificationRequestRow>, sqlx::Error> {
    sqlx::query_as::<_, NotificationRequestRow>(
        "SELECT request_id, command_kind, intent_fingerprint, event_id, delivery_id, audit_event_id, created_at, expires_at FROM notification_requests WHERE request_id = $1 AND expires_at > $2",
    )
    .bind(request_id)
    .bind(format_rfc3339(now))
    .fetch_optional(&mut *executor)
    .await
}

/// Insert one request row inside the caller's transaction.
///
/// `Ok(false)` means a concurrent transaction already recorded the same
/// request id: the unique key, not the caller's earlier read, is the arbiter
/// of a replay, so the caller rolls back and answers with the recorded result.
#[allow(clippy::too_many_arguments)]
pub async fn insert_notification_request(
    executor: &mut AnyConnection,
    request_id: &str,
    command_kind: &str,
    intent_fingerprint: &str,
    event_id: Option<&str>,
    delivery_id: &str,
    audit_event_id: i64,
    now: OffsetDateTime,
    retention_seconds: i64,
) -> Result<bool, sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO notification_requests (request_id, command_kind, intent_fingerprint, event_id, delivery_id, audit_event_id, created_at, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (request_id) DO NOTHING",
    )
    .bind(request_id)
    .bind(command_kind)
    .bind(intent_fingerprint)
    .bind(event_id)
    .bind(delivery_id)
    .bind(audit_event_id)
    .bind(format_rfc3339(now))
    .bind(format_rfc3339(now + Duration::from_secs(retention_seconds.max(0) as u64)))
    .execute(&mut *executor)
    .await?;
    Ok(inserted.rows_affected() > 0)
}

/// The most recent accepted test command time (the durable cooldown clock),
/// ignoring one request id.
/// `created_at` is RFC3339 UTC, so the lexical maximum is chronological.
///
/// A request id is excluded because a *duplicate* of a concurrent command must
/// reach the ledger's unique-key replay, not a cooldown refusal: PostgreSQL's
/// READ COMMITTED snapshot can show this transaction the row a twin committed
/// after our own ledger read, and counting that row would make a command refuse
/// itself 429. Excluding it never admits a second send — the excluded id is
/// already recorded, so its own insert is what conflicts and replays.
pub async fn last_test_request_created_at(
    executor: &mut AnyConnection,
    except_request_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT MAX(created_at) FROM notification_requests WHERE command_kind = 'test' AND request_id <> $1",
    )
    .bind(except_request_id)
    .fetch_one(&mut *executor)
    .await
}

/// Remaining cooldown, in whole seconds, before another test may be sent.
/// Returns `None` when the cooldown has elapsed or no test is recorded.
pub fn cooldown_remaining_seconds(
    last_test_created_at: Option<&str>,
    now: OffsetDateTime,
    cooldown_seconds: u32,
) -> Option<i64> {
    let last = parse_rfc3339(last_test_created_at?)?;
    let elapsed = (now - last).whole_seconds().max(0);
    let remaining = i64::from(cooldown_seconds) - elapsed;
    (remaining > 0).then_some(remaining)
}

/// Cancel every not-yet-sent Delivery of one deleted subject inside the
/// caller's deletion transaction (design §15.7, issue #175). Matching is by
/// the Event's subject, so resolution Events that carry no incident_id are
/// covered. `pending` and `retry_scheduled` rows are unsent by definition; an
/// `in_flight` row may already have been handed to the provider and is
/// deliberately left untouched, as is every already-delivered or other-subject
/// fact. The worker's own pre-send check cancels the row it just claimed
/// before handing it off, which is a different situation from a row already in
/// flight when the deletion commits.
pub async fn cancel_unsent_for_subject(
    executor: &mut AnyConnection,
    subject_kind: SubjectKind,
    subject_key: &str,
    cancelled_at: &str,
) -> Result<i64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE notification_deliveries
            SET state = 'cancelled', next_attempt_at = NULL,
                last_result = $1, last_error_kind = NULL,
                updated_at = $2
          WHERE state IN ('pending', 'retry_scheduled')
            AND event_id IN (
                SELECT event_id FROM notification_events
                 WHERE subject_kind = $3 AND subject_key = $4
            )",
    )
    .bind(CANCELLED_SUBJECT_DELETED)
    .bind(cancelled_at)
    .bind(subject_kind.as_str())
    .bind(subject_key)
    .execute(&mut *executor)
    .await?;
    Ok(result.rows_affected() as i64)
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

async fn recover_stale_in_flight(
    executor: &mut AnyConnection,
    now: OffsetDateTime,
) -> Result<u64, sqlx::Error> {
    let now_text = format_rfc3339(now);
    let lease_cutoff =
        format_rfc3339(now - time::Duration::seconds(IN_FLIGHT_LEASE.as_secs() as i64));
    let result = sqlx::query(
        "UPDATE notification_deliveries SET state = 'pending', next_attempt_at = NULL, updated_at = $1 WHERE state = 'in_flight' AND updated_at <= $2",
    )
    .bind(&now_text)
    .bind(&lease_cutoff)
    .execute(&mut *executor)
    .await?;
    Ok(result.rows_affected())
}

/// One pass of the delivery worker:
/// 1. repair expired `in_flight` rows whose lease has elapsed (crash recovery,
///    at-least-once);
/// 2. claim due Deliveries, re-check Silence/Maintenance suppression and
///    subject deletion, then send the survivors through the provider;
/// 3. record one attempt row and the resulting state per Delivery;
/// 4. publish an Admin invalidation when anything changed.
///
/// The single connection pool serializes all writes; claims are atomic
/// `UPDATE ... WHERE state = 'pending'` so a parallel manual test send
/// can never double-send. Returns the number of processed Deliveries.
pub async fn process_due_deliveries(
    state: &crate::http::AppState,
    provider: &dyn DeliveryProvider,
) -> Result<usize, sqlx::Error> {
    // Like the evaluation sweep, one pass is a bounded critical unit: the
    // ingestion guard makes graceful shutdown drain the current pass
    // (including an in-flight provider send) before the WAL checkpoint and
    // database close (sends complete or return to
    // RetryScheduled; a Delivery left in_flight past its lease is repaired).
    // Take the crash-recovery transaction and the due read before the
    // ingestion guard. On the SQLite Backend the single pool connection can
    // be busy behind a retention sweep; holding the guard across that wait
    // would make graceful shutdown drain a pass that has not begun its
    // critical section. Crash recovery and the due read are
    // idempotent setup; if shutdown starts before the guard, the pass returns
    // without claiming any Delivery.
    let now = now_utc();
    let mut recovery = crate::database::begin(state.db().pool()).await?;

    // Crash recovery: only an `in_flight` Delivery whose lease has expired was
    // abandoned by a dead process; active sends inside their lease (such as a
    // concurrent manual test send) must never be hijacked.
    recover_stale_in_flight(&mut recovery, now).await?;
    recovery.commit().await?;

    let now_text = format_rfc3339(now);
    let due: Vec<DeliveryRow> = {
        let mut conn = state.db().pool().acquire().await?;
        sqlx::query_as::<_, DeliveryRow>(
            "SELECT delivery_id, event_id, channel_kind, destination, state, attempt_count, next_attempt_at, last_attempt_at, last_result, last_error_kind, retry_after_seconds, created_at, updated_at FROM notification_deliveries WHERE state IN ('pending', 'retry_scheduled') AND (next_attempt_at IS NULL OR next_attempt_at <= $1) ORDER BY created_at LIMIT $2",
        )
        .bind(&now_text)
        .bind(BATCH_LIMIT)
        .fetch_all(&mut *conn)
        .await?
    };

    let Some(_guard) = state.ingestion_guard() else {
        return Ok(0);
    };
    let mut processed = 0usize;

    for delivery in due {
        if state.is_shutting_down() {
            break;
        }
        state.mark_critical_worker_heartbeat(crate::http::NOTIFICATION_WORKER_HEARTBEAT_INDEX);
        // Claim atomically with a fresh per-row lease timestamp so later items
        // in a batch do not inherit an aged pass-start timestamp.
        let claimed_at = format_rfc3339(now_utc());
        let claimed = {
            let mut tx = crate::database::begin(state.db().pool()).await?;
            let result = sqlx::query(
                "UPDATE notification_deliveries SET state = 'in_flight', updated_at = $1 WHERE delivery_id = $2 AND state IN ('pending', 'retry_scheduled')",
            )
            .bind(&claimed_at)
            .bind(&delivery.delivery_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            result.rows_affected() > 0
        };
        if !claimed {
            continue;
        }

        let event = {
            let mut conn = state.db().pool().acquire().await?;
            load_event(&mut conn, &delivery.event_id).await?
        };
        // Pre-send deletion check (design §15.7): the deletion transaction
        // cancels queued Deliveries, but a Delivery can still become due after
        // the deletion (crash requeue, or a send that failed mid-deletion).
        // Never hand a deleted subject's message to a provider. The row was
        // claimed (in_flight) by this pass but not yet sent, so cancelling it
        // records an unsent fact rather than recalling a delivered one.
        if let Some(event) = event.as_ref() {
            let subject = event
                .subject_kind
                .as_deref()
                .and_then(crate::alerts::SubjectKind::parse_str)
                .zip(event.subject_key.as_deref());
            if let Some((subject_kind, subject_key)) = subject {
                let deleted = {
                    let mut conn = state.db().pool().acquire().await?;
                    crate::subject_deletion::subject_is_deleted(
                        &mut conn,
                        subject_kind,
                        subject_key,
                    )
                    .await?
                };
                if deleted {
                    let mut tx = crate::database::begin(state.db().pool()).await?;
                    let cancelled = sqlx::query(
                        "UPDATE notification_deliveries SET state = 'cancelled', next_attempt_at = NULL, last_result = $1, last_error_kind = NULL, updated_at = $2 WHERE delivery_id = $3 AND state = 'in_flight' AND updated_at = $4",
                    )
                    .bind(CANCELLED_SUBJECT_DELETED)
                    .bind(format_rfc3339(now_utc()))
                    .bind(&delivery.delivery_id)
                    .bind(&claimed_at)
                    .execute(&mut *tx)
                    .await?;
                    if cancelled.rows_affected() > 0 {
                        tx.commit().await?;
                        processed += 1;
                    } else {
                        let _ = tx.rollback().await;
                    }
                    continue;
                }
            }
        }
        // Pre-handoff suppression re-check (issue #205): a
        // Silence or Maintenance Window can become effective after this
        // Delivery was queued at Incident-transition time. Re-evaluate the
        // same matchers before handing the message to the channel, so a
        // not-yet-sent Delivery is suppressed instead of sent. The row was
        // claimed (in_flight) but not yet handed off, so this records an
        // unsent fact; `suppressed` is terminal and a later window expiry
        // never revives it. A message already handed to the provider cannot
        // be recalled.
        let suppression_subject = event.as_ref().and_then(|event| {
            if event.event_kind != "incident" {
                return None;
            }
            let rule_key = event.rule_key.as_deref()?;
            let subject_kind = event
                .subject_kind
                .as_deref()
                .and_then(crate::alerts::SubjectKind::parse_str)?;
            let subject_key = event.subject_key.as_deref()?;
            Some((rule_key, subject_kind, subject_key))
        });
        if let Some((rule_key, subject_kind, subject_key)) = suppression_subject {
            let matched = {
                let mut conn = state.db().pool().acquire().await?;
                suppressions_for_subject(&mut conn, rule_key, subject_kind, subject_key, now_utc())
                    .await?
                    .into_iter()
                    .next()
            };
            if let Some(matched) = matched {
                let mut tx = crate::database::begin(state.db().pool()).await?;
                let suppressed = sqlx::query(
                    "UPDATE notification_deliveries SET state = 'suppressed', next_attempt_at = NULL, last_result = $1, last_error_kind = NULL, updated_at = $2 WHERE delivery_id = $3 AND state = 'in_flight' AND updated_at = $4",
                )
                .bind(format!("suppressed_by_{}:{}", matched.kind, matched.id))
                .bind(format_rfc3339(now_utc()))
                .bind(&delivery.delivery_id)
                .bind(&claimed_at)
                .execute(&mut *tx)
                .await?;
                if suppressed.rows_affected() > 0 {
                    tx.commit().await?;
                    processed += 1;
                } else {
                    let _ = tx.rollback().await;
                }
                continue;
            }
        }
        let channel = state.channels().telegram();
        let send_result = match (event.as_ref(), channel) {
            (Some(event), Some(channel)) if channel.enabled => {
                provider.send(channel, &message_text(event)).await
            }
            (None, _) => Err(SendError::Config {
                reason: "event missing".to_owned(),
            }),
            (Some(_), Some(_)) => Err(SendError::Config {
                reason: "channel disabled".to_owned(),
            }),
            (Some(_), None) => Err(SendError::Config {
                reason: "channel not configured".to_owned(),
            }),
        };
        if !state.is_shutting_down() {
            state.mark_critical_worker_heartbeat(crate::http::NOTIFICATION_WORKER_HEARTBEAT_INDEX);
        }

        let attempt_time = now_utc();
        let attempted_at = format_rfc3339(attempt_time);
        let attempt_number = delivery.attempt_count + 1;
        let max_attempts = channel
            .map(|channel| channel.max_attempts as i64)
            .unwrap_or(1);
        let backoff_base = channel
            .map(|channel| channel.retry_base_seconds as i64)
            .unwrap_or(60);
        // Config-level failures are terminal and never consume an attempt:
        // retrying cannot help until deployment config changes, and the
        // attempt history stays a record of real provider sends.
        let is_config_error = matches!(&send_result, Err(SendError::Config { .. }));
        // Redacted, fixed-vocabulary result shared by the state arms.
        let (result_kind, provider_result, error_kind, retry_after) = match &send_result {
            Ok(()) => ("succeeded", "ok".to_owned(), None, None),
            Err(error) => (
                "failed",
                error.provider_result(),
                Some(error.error_kind().to_owned()),
                error.retry_after_seconds().and_then(clamp_retry_after),
            ),
        };
        let (next_state, next_attempt_at, last_result, last_error_kind, retry_after) =
            if is_config_error {
                // Config-level failures are terminal and never consume an
                // attempt: retrying cannot help until deployment config
                // changes, and the attempt history stays a record of real
                // provider sends.
                (
                    Some("failed"),
                    None,
                    Some(provider_result),
                    Some("config".to_owned()),
                    None,
                )
            } else if result_kind == "succeeded" {
                (Some("succeeded"), None, Some(provider_result), None, None)
            } else if attempt_number >= max_attempts {
                (
                    Some("dead_letter"),
                    None,
                    Some(provider_result),
                    error_kind,
                    retry_after,
                )
            } else {
                let (next, bounded_retry_after) =
                    compute_retry_schedule(attempt_time, backoff_base, attempt_number, retry_after);
                (
                    Some("retry_scheduled"),
                    Some(format_rfc3339(next)),
                    Some(provider_result),
                    error_kind,
                    bounded_retry_after,
                )
            };

        let mut tx = crate::database::begin(state.db().pool()).await?;
        let updated_attempt_count = if is_config_error {
            delivery.attempt_count
        } else {
            attempt_number
        };
        let updated = sqlx::query(
            "UPDATE notification_deliveries SET state = $1, attempt_count = $2, next_attempt_at = $3, last_attempt_at = $4, last_result = $5, last_error_kind = $6, retry_after_seconds = $7, updated_at = $8 WHERE delivery_id = $9 AND state = 'in_flight' AND updated_at = $10",
        )
        .bind(next_state)
        .bind(updated_attempt_count)
        .bind(next_attempt_at)
        .bind(&attempted_at)
        .bind(last_result)
        .bind(last_error_kind)
        .bind(retry_after)
        .bind(&attempted_at)
        .bind(&delivery.delivery_id)
        .bind(&claimed_at)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            let _ = tx.rollback().await;
            continue;
        }
        if !is_config_error {
            if let Err(error) = &send_result {
                sqlx::query(
                    "INSERT INTO delivery_attempts (attempt_id, delivery_id, attempt_number, attempted_at, outcome, provider_result, error_kind, duration_ms, retry_after_seconds) VALUES ($1, $2, $3, $4, 'failed', $5, $6, NULL, $7)",
                )
                .bind(uuid::Uuid::new_v4().to_string())
                .bind(&delivery.delivery_id)
                .bind(attempt_number)
                .bind(&attempted_at)
                .bind(error.provider_result())
                .bind(error.error_kind())
                .bind(retry_after)
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query(
                    "INSERT INTO delivery_attempts (attempt_id, delivery_id, attempt_number, attempted_at, outcome, provider_result, error_kind, duration_ms, retry_after_seconds) VALUES ($1, $2, $3, $4, 'succeeded', 'ok', NULL, NULL, NULL)",
                )
                .bind(uuid::Uuid::new_v4().to_string())
                .bind(&delivery.delivery_id)
                .bind(attempt_number)
                .bind(&attempted_at)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        processed += 1;
    }

    if processed > 0 {
        state
            .admin_realtime()
            .publish(AdminResource::Notifications, None::<String>);
    }
    Ok(processed)
}

/// Outcome of one Owner test command, including the request-ledger identity
/// so a replay can return the same Server result.
#[derive(Debug)]
pub struct TestSendOutcome {
    pub event_id: String,
    pub delivery: DeliveryRow,
    pub audit_event_id: i64,
    /// True when this call reconciled to an existing Server command result and
    /// performed no further external handoff.
    pub deduplicated: bool,
}

/// Answer a test command whose request id a concurrent transaction recorded
/// after this call's own read: the same request-replay result a sequential
/// duplicate receives, with no second Event, Delivery, or Audit row.
async fn replay_recorded_test_request(
    state: &crate::http::AppState,
    request_id: &str,
    fingerprint: &str,
    now: OffsetDateTime,
) -> Result<TestSendOutcome, TestSendError> {
    let mut tx = crate::database::begin_read(state.db().pool())
        .await
        .map_err(TestSendError::Database)?;
    let existing = load_notification_request(&mut tx, request_id, now)
        .await
        .map_err(TestSendError::Database)?
        .ok_or(TestSendError::MissingRecord)?;
    if existing.intent_fingerprint != fingerprint {
        let _ = tx.rollback().await;
        return Err(TestSendError::RequestConflict);
    }
    let delivery = load_delivery(&mut tx, &existing.delivery_id)
        .await
        .map_err(TestSendError::Database)?
        .ok_or(TestSendError::MissingRecord)?;
    let event_id = existing.event_id.ok_or(TestSendError::MissingRecord)?;
    let _ = tx.rollback().await;
    Ok(TestSendOutcome {
        event_id,
        delivery,
        audit_event_id: existing.audit_event_id,
        deduplicated: true,
    })
}

/// Synchronous send path used by the Owner test action. The test Event,
/// Delivery, Audit row, and request-ledger row are committed together BEFORE
/// any external handoff, so a lost response or restart reconciles to the same
/// Server command; the Delivery remains the authoritative provider outcome
/// (at-least-once, never exactly-once). A replayed request id returns the
/// stored result without resending; a fresh test inside the configured
/// cooldown is refused with the remaining seconds.
pub async fn send_test_delivery(
    state: &crate::http::AppState,
    provider: &dyn DeliveryProvider,
    severity: &str,
    summary: &str,
    request_id: &str,
    actor_user_id: &str,
) -> Result<TestSendOutcome, TestSendError> {
    if !validate_request_id(request_id) {
        return Err(TestSendError::InvalidRequestId);
    }
    // The cooldown is read from the request ledger and restarted by the
    // ledger row this command writes; two commands with different request ids
    // must not both read "no recent test" and both send (issue #280). The
    // channel fence covers exactly that read-to-commit span, and `now` is
    // taken inside it so a waiter judges the cooldown at the moment it
    // actually decides.
    let channel_fence = state
        .write_fences()
        .notification_channels
        .hold("telegram")
        .await;
    let now = now_utc();
    let channels = state.channels();
    let Some(telegram) = channels.telegram() else {
        return Err(TestSendError::NotConfigured);
    };
    if !telegram.enabled {
        return Err(TestSendError::Disabled);
    }
    let fingerprint = request_intent_fingerprint("test", "telegram");
    let mut tx = crate::database::begin(state.db().pool())
        .await
        .map_err(TestSendError::Database)?;
    prune_expired_notification_requests(&mut tx, now)
        .await
        .map_err(TestSendError::Database)?;
    // Same request id: same Server command result, or an explicit conflict.
    if load_notification_request(&mut tx, request_id, now)
        .await
        .map_err(TestSendError::Database)?
        .is_some()
    {
        let _ = tx.rollback().await;
        return replay_recorded_test_request(state, request_id, &fingerprint, now).await;
    }
    let last_test = last_test_request_created_at(&mut tx, request_id)
        .await
        .map_err(TestSendError::Database)?;
    if let Some(retry_after_seconds) =
        cooldown_remaining_seconds(last_test.as_deref(), now, channels.test_cooldown_seconds)
    {
        let _ = tx.rollback().await;
        return Err(TestSendError::CooldownActive {
            retry_after_seconds,
        });
    }
    let event_id = record_test_event(&mut tx, severity, summary, channels, now)
        .await
        .map_err(TestSendError::Database)?;
    let delivery_id: String =
        sqlx::query_scalar("SELECT delivery_id FROM notification_deliveries WHERE event_id = $1")
            .bind(&event_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(TestSendError::Database)?;
    // Audit acceptance in the same transaction as the Event and the ledger,
    // so an Audit-persistence failure fails the command before any send.
    let audit_event_id = match insert_audit_event(
        &mut *tx,
        Some(actor_user_id),
        "notification_test_sent",
        "notification_event",
        &event_id,
        Some(&serde_json::json!({
            "channel": "telegram",
            "eventId": event_id,
            "deliveryId": delivery_id,
            "requestId": request_id,
        })),
    )
    .await
    {
        Ok(id) => id,
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(TestSendError::Database(error));
        }
    };
    match insert_notification_request(
        &mut tx,
        request_id,
        "test",
        &fingerprint,
        Some(&event_id),
        &delivery_id,
        audit_event_id,
        now,
        i64::from(channels.dedup_retention_seconds),
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            let _ = tx.rollback().await;
            return replay_recorded_test_request(state, request_id, &fingerprint, now).await;
        }
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(TestSendError::Database(error));
        }
    }
    tx.commit().await.map_err(TestSendError::Database)?;
    // The next command now sees this one's ledger row; the external send that
    // follows needs no serialization of its own.
    drop(channel_fence);

    // Claim and send synchronously. If the worker already claimed the
    // Delivery, return it as-is (the worker finishes it; no double send).
    let claimed_at = format_rfc3339(now_utc());
    let claimed = {
        let mut conn = state
            .db()
            .pool()
            .acquire()
            .await
            .map_err(TestSendError::Database)?;
        let result = sqlx::query(
            "UPDATE notification_deliveries SET state = 'in_flight', updated_at = $1 WHERE delivery_id = $2 AND state = 'pending'",
        )
        .bind(&claimed_at)
        .bind(&delivery_id)
        .execute(&mut *conn)
        .await
        .map_err(TestSendError::Database)?;
        result.rows_affected() > 0
    };
    if claimed {
        let event = {
            let mut conn = state
                .db()
                .pool()
                .acquire()
                .await
                .map_err(TestSendError::Database)?;
            load_event(&mut conn, &event_id)
                .await
                .map_err(TestSendError::Database)?
        }
        .expect("test event exists");
        let send_result = provider.send(telegram, &message_text(&event)).await;
        let attempted_at = format_rfc3339(now_utc());
        let mut tx = crate::database::begin(state.db().pool())
            .await
            .map_err(TestSendError::Database)?;
        // Claim ownership first via state + claimed_at lease match so a
        // lease-expired takeover by the worker cannot collide on
        // UNIQUE(delivery_id, attempt_number).
        let updated = match &send_result {
            Ok(()) => sqlx::query(
                "UPDATE notification_deliveries SET state = 'succeeded', attempt_count = 1, next_attempt_at = NULL, last_attempt_at = $1, last_result = 'ok', last_error_kind = NULL, retry_after_seconds = NULL, updated_at = $2 WHERE delivery_id = $3 AND state = 'in_flight' AND updated_at = $4",
            )
            .bind(&attempted_at)
            .bind(&attempted_at)
            .bind(&delivery_id)
            .bind(&claimed_at)
            .execute(&mut *tx)
            .await
            .map_err(TestSendError::Database)?,
            Err(error) => {
                let bounded_retry_after = error.retry_after_seconds().and_then(clamp_retry_after);
                sqlx::query(
                    "UPDATE notification_deliveries SET state = 'failed', attempt_count = 1, next_attempt_at = NULL, last_attempt_at = $1, last_result = $2, last_error_kind = $3, retry_after_seconds = $4, updated_at = $5 WHERE delivery_id = $6 AND state = 'in_flight' AND updated_at = $7",
                )
                .bind(&attempted_at)
                .bind(error.provider_result())
                .bind(error.error_kind())
                .bind(bounded_retry_after)
                .bind(&attempted_at)
                .bind(&delivery_id)
                .bind(&claimed_at)
                .execute(&mut *tx)
                .await
                .map_err(TestSendError::Database)?
            }
        };
        if updated.rows_affected() > 0 {
            match &send_result {
                Ok(()) => {
                    sqlx::query(
                        "INSERT INTO delivery_attempts (attempt_id, delivery_id, attempt_number, attempted_at, outcome, provider_result, error_kind, duration_ms, retry_after_seconds) VALUES ($1, $2, 1, $3, 'succeeded', 'ok', NULL, NULL, NULL)",
                    )
                    .bind(uuid::Uuid::new_v4().to_string())
                    .bind(&delivery_id)
                    .bind(&attempted_at)
                    .execute(&mut *tx)
                    .await
                    .map_err(TestSendError::Database)?;
                }
                Err(error) => {
                    let bounded_retry_after =
                        error.retry_after_seconds().and_then(clamp_retry_after);
                    sqlx::query(
                        "INSERT INTO delivery_attempts (attempt_id, delivery_id, attempt_number, attempted_at, outcome, provider_result, error_kind, duration_ms, retry_after_seconds) VALUES ($1, $2, 1, $3, 'failed', $4, $5, NULL, $6)",
                    )
                    .bind(uuid::Uuid::new_v4().to_string())
                    .bind(&delivery_id)
                    .bind(&attempted_at)
                    .bind(error.provider_result())
                    .bind(error.error_kind())
                    .bind(bounded_retry_after)
                    .execute(&mut *tx)
                    .await
                    .map_err(TestSendError::Database)?;
                }
            }
            tx.commit().await.map_err(TestSendError::Database)?;
            state
                .admin_realtime()
                .publish(AdminResource::Notifications, None::<String>);
        } else {
            let _ = tx.rollback().await;
        }
    }
    let mut conn = state
        .db()
        .pool()
        .acquire()
        .await
        .map_err(TestSendError::Database)?;
    let delivery = load_delivery(&mut conn, &delivery_id)
        .await
        .map_err(TestSendError::Database)?
        .expect("delivery exists");
    Ok(TestSendOutcome {
        event_id,
        delivery,
        audit_event_id,
        deduplicated: false,
    })
}

#[derive(Debug)]
pub enum TestSendError {
    NotConfigured,
    Disabled,
    /// A database operation behind the test send failed.
    Database(sqlx::Error),
    /// The request ledger held no row for the recorded request id.
    MissingRecord,
    /// The Owner-supplied request id was missing or out of bounds.
    InvalidRequestId,
    /// The same request id was reused for a different command intent.
    RequestConflict,
    /// Another test was accepted recently; retry after the remaining seconds.
    CooldownActive {
        retry_after_seconds: i64,
    },
}

impl TestSendError {
    /// The Retry-After hint for a cooldown refusal, in whole seconds.
    pub fn retry_after_seconds(&self) -> Option<i64> {
        match self {
            Self::CooldownActive {
                retry_after_seconds,
            } => Some(*retry_after_seconds),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[test]
    fn a_request_id_is_bounded_in_characters_and_never_blank() {
        assert!(validate_request_id("req-1"));
        assert!(validate_request_id(&"a".repeat(REQUEST_ID_MAX_LEN)));
        // 128 multi-byte characters are within the documented bound even
        // though they need 384 bytes.
        assert!(validate_request_id(&"验".repeat(REQUEST_ID_MAX_LEN)));
        assert!(!validate_request_id(""));
        assert!(!validate_request_id("   "));
        assert!(!validate_request_id(&"a".repeat(REQUEST_ID_MAX_LEN + 1)));
    }

    use super::*;
    use crate::auth::format_rfc3339;
    use crate::config::TelegramChannel;
    use sqlx::AnyPool;
    use tempfile::tempdir;
    use time::OffsetDateTime;
    use time::macros::datetime;

    fn base_time() -> OffsetDateTime {
        datetime!(2026-03-01 00:00:00 UTC)
    }

    async fn test_pool() -> (tempfile::TempDir, AnyPool) {
        let dir = tempdir().unwrap();
        let database = crate::test_support::test_database_in(dir.path()).await;
        let pool = database.pool().clone();
        (dir, pool)
    }

    /// `notification_events.incident_id` references `alert_incidents`;
    /// tests that attach an Event to an Incident seed the Incident first.
    async fn seed_incident(pool: &AnyPool) {
        sqlx::query("INSERT INTO alert_incidents (incident_id, rule_key, rule_version, subject_kind, subject_key, severity, state, sequence, opened_at, opened_evidence_json) VALUES ('inc-1', 'node.rpc_unreachable', 1, 'node', 'node-a', 'critical', 'open', 1, '2026-03-01T00:00:00Z', '{}') ON CONFLICT(incident_id) DO NOTHING")
            .execute(pool)
            .await
            .unwrap();
    }

    fn telegram_channel(enabled: bool) -> TelegramChannel {
        TelegramChannel {
            enabled,
            token_file: Path::new("/etc/platpulse/secrets/telegram-token").to_owned(),
            chat_id: "123456789".to_owned(),
            max_attempts: 3,
            retry_base_seconds: 60,
        }
    }

    fn channels(telegram: Option<TelegramChannel>) -> NotificationChannels {
        NotificationChannels {
            telegram,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn event_and_deliveries_are_created_in_one_record() {
        let (_dir, pool) = test_pool().await;
        seed_incident(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        let event_id = record_notification_event(
            &mut conn,
            NotificationEventInput {
                kind: "incident",
                incident_id: Some("inc-1"),
                rule_key: Some("node.rpc_unreachable"),
                subject: Some((SubjectKind::Node, "node-a")),
                severity: "critical",
                summary: "Incident opened: node.rpc_unreachable on node node-a",
            },
            &channels(Some(telegram_channel(true))),
            base_time(),
        )
        .await
        .unwrap();
        let event = load_event(&mut conn, &event_id).await.unwrap().unwrap();
        assert_eq!(event.event_kind, "incident");
        assert_eq!(event.incident_id.as_deref(), Some("inc-1"));
        let deliveries = deliveries_for_event(&mut conn, &event_id).await.unwrap();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].state, "pending");
        assert_eq!(deliveries[0].channel_kind, "telegram");
        assert_eq!(deliveries[0].destination, "****6789");
        assert_eq!(deliveries[0].attempt_count, 0);
        // The same Event never produces a second Delivery row.
        let second = record_notification_event(
            &mut conn,
            NotificationEventInput {
                kind: "incident",
                incident_id: Some("inc-1"),
                rule_key: Some("node.rpc_unreachable"),
                subject: Some((SubjectKind::Node, "node-a")),
                severity: "critical",
                summary: "Incident opened: node.rpc_unreachable on node node-a",
            },
            &channels(Some(telegram_channel(true))),
            base_time(),
        )
        .await
        .unwrap();
        assert_ne!(second, event_id);
    }

    #[tokio::test]
    async fn unconfigured_channels_create_events_without_deliveries() {
        let (_dir, pool) = test_pool().await;
        seed_incident(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        let event_id = record_notification_event(
            &mut conn,
            NotificationEventInput {
                kind: "incident",
                incident_id: Some("inc-1"),
                rule_key: Some("node.rpc_unreachable"),
                subject: Some((SubjectKind::Node, "node-a")),
                severity: "warning",
                summary: "Incident opened",
            },
            &channels(None),
            base_time(),
        )
        .await
        .unwrap();
        let deliveries = deliveries_for_event(&mut conn, &event_id).await.unwrap();
        assert!(deliveries.is_empty());
    }

    #[tokio::test]
    async fn active_silence_suppresses_the_delivery_but_keeps_the_event() {
        let (_dir, pool) = test_pool().await;
        seed_incident(&pool).await;
        sqlx::query("INSERT INTO users (user_id, username, role, password_hash, created_at, updated_at) VALUES ('owner', 'owner', 'owner', 'hash', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO silences (silence_id, matcher_kind, matcher_value, reason, starts_at, ends_at, created_by, created_at) VALUES ('sil-1', 'node', 'node-a', 'on purpose', '2026-03-01T00:00:00Z', '2026-03-02T00:00:00Z', 'owner', '2026-03-01T00:00:00Z')")
            .execute(&pool).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let event_id = record_notification_event(
            &mut conn,
            NotificationEventInput {
                kind: "incident",
                incident_id: Some("inc-1"),
                rule_key: Some("node.rpc_unreachable"),
                subject: Some((SubjectKind::Node, "node-a")),
                severity: "warning",
                summary: "Incident opened",
            },
            &channels(Some(telegram_channel(true))),
            base_time(),
        )
        .await
        .unwrap();
        let deliveries = deliveries_for_event(&mut conn, &event_id).await.unwrap();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].state, "suppressed");
        assert_eq!(
            deliveries[0].last_result.as_deref(),
            Some("suppressed_by_silence:sil-1")
        );
    }

    #[tokio::test]
    async fn manual_retry_rearms_only_retryable_states() {
        let (_dir, pool) = test_pool().await;
        seed_incident(&pool).await;
        let now = base_time();
        let mut conn = pool.acquire().await.unwrap();
        let event_id = record_notification_event(
            &mut conn,
            NotificationEventInput {
                kind: "incident",
                incident_id: None,
                rule_key: None,
                subject: None,
                severity: "info",
                summary: "summary",
            },
            &channels(Some(telegram_channel(true))),
            now,
        )
        .await
        .unwrap();
        let delivery_id = deliveries_for_event(&mut conn, &event_id).await.unwrap()[0]
            .delivery_id
            .clone();
        let retry = rearm_delivery(&mut conn, &delivery_id, now)
            .await
            .unwrap_err();
        assert!(matches!(retry, RetryError::AlreadyQueued));

        for (state, expected) in [
            (
                "succeeded",
                RetryError::NotRetryable {
                    state: "succeeded".into(),
                },
            ),
            (
                "suppressed",
                RetryError::NotRetryable {
                    state: "suppressed".into(),
                },
            ),
            // A deleted subject's Delivery is terminal: re-sending it would
            // resurrect a message for a subject that no longer exists.
            (
                "cancelled",
                RetryError::NotRetryable {
                    state: "cancelled".into(),
                },
            ),
            ("in_flight", RetryError::AlreadyQueued),
            ("pending", RetryError::AlreadyQueued),
        ] {
            sqlx::query("UPDATE notification_deliveries SET state = $1 WHERE delivery_id = $2")
                .bind(state)
                .bind(&delivery_id)
                .execute(&mut *conn)
                .await
                .unwrap();
            let outcome = rearm_delivery(&mut conn, &delivery_id, now)
                .await
                .unwrap_err();
            assert!(
                matches!(outcome, RetryError::NotRetryable { .. })
                    == matches!(expected, RetryError::NotRetryable { .. })
            );
            assert!(
                matches!(outcome, RetryError::AlreadyQueued)
                    == matches!(expected, RetryError::AlreadyQueued)
            );
        }

        for state in ["retry_scheduled", "failed", "dead_letter"] {
            sqlx::query("UPDATE notification_deliveries SET state = $1 WHERE delivery_id = $2")
                .bind(state)
                .bind(&delivery_id)
                .execute(&mut *conn)
                .await
                .unwrap();
            let delivery = rearm_delivery(&mut conn, &delivery_id, now).await.unwrap();
            assert_eq!(delivery.state, "pending");
            assert_eq!(delivery.next_attempt_at, None);
            // The same Delivery row is reused: no duplicate Event/Delivery.
            assert_eq!(delivery.delivery_id, delivery_id);
        }
    }

    #[tokio::test]
    async fn redaction_masks_short_and_long_destinations() {
        assert_eq!(redact_destination("123456789"), "****6789");
        assert_eq!(redact_destination("12"), "****");
        assert_eq!(
            provider_reference(Path::new("/etc/platpulse/secrets/telegram-token")),
            "telegram-token"
        );
        assert_eq!(
            provider_reference(Path::new("/var/lib/platpulse/pepper")),
            "pepper"
        );
    }

    #[test]
    fn telegram_response_parsing_honors_ok_flag_and_parameters_retry_after() {
        // Success: 2xx plus `ok: true`.
        assert!(matches!(
            parse_telegram_response(200, &serde_json::json!({"ok": true})),
            Ok(())
        ));
        // A JSON-level failure riding on a 2xx status must not look like
        // a success (Telegram occasionally reports failures this way).
        assert!(matches!(
            parse_telegram_response(200, &serde_json::json!({"ok": false, "error_code": 400})),
            Err(SendError::Api {
                code: 400,
                retry_after: None
            })
        ));
        // The 429 Retry-After lives under `parameters` in the Telegram
        // body; only the code and the explicit Retry-After survive.
        assert!(matches!(
            parse_telegram_response(
                429,
                &serde_json::json!({
                    "ok": false,
                    "error_code": 429,
                    "description": "Too Many Requests: retry after 7",
                    "parameters": {"retry_after": 7}
                })
            ),
            Err(SendError::Api {
                code: 429,
                retry_after: Some(7)
            })
        ));
        // Defensive fallback: a root-level retry_after is honored too.
        assert!(matches!(
            parse_telegram_response(
                429,
                &serde_json::json!({"ok": false, "error_code": 429, "retry_after": 9})
            ),
            Err(SendError::Api {
                code: 429,
                retry_after: Some(9)
            })
        ));
        // Non-2xx with an unparseable body still carries the HTTP code.
        assert!(matches!(
            parse_telegram_response(500, &serde_json::json!({})),
            Err(SendError::Api {
                code: 500,
                retry_after: None
            })
        ));
        // Descriptions never leak into the fixed vocabulary.
        let error = parse_telegram_response(
            400,
            &serde_json::json!({"ok": false, "error_code": 400, "description": "chat not found"}),
        )
        .unwrap_err();
        assert_eq!(error.provider_result(), "telegram_api_error 400");
        assert!(!error.provider_result().contains("chat"));
    }

    #[tokio::test]
    async fn message_text_contains_only_server_owned_fields() {
        let event = EventRow {
            event_id: "e".into(),
            event_kind: "incident".into(),
            incident_id: Some("inc-1".into()),
            rule_key: Some("node.rpc_unreachable".into()),
            subject_kind: Some("node".into()),
            subject_key: Some("node-a".into()),
            severity: "critical".into(),
            summary: "Incident opened: node.rpc_unreachable on node node-a".into(),
            created_at: format_rfc3339(base_time()),
        };
        let text = message_text(&event);
        assert!(text.contains("node.rpc_unreachable"));
        assert!(text.contains("CRITICAL"));
        assert!(!text.contains("inc-1"));
        let test = EventRow {
            event_kind: "test".into(),
            ..event
        };
        assert!(message_text(&test).contains("TEST"));
    }

    #[test]
    fn parse_telegram_response_rejects_missing_or_non_bool_ok_and_clamps_retry_after() {
        assert!(matches!(
            parse_telegram_response(200, &serde_json::json!({})),
            Err(SendError::Api {
                code: 200,
                retry_after: None
            })
        ));
        assert!(matches!(
            parse_telegram_response(200, &serde_json::json!({"ok": "true"})),
            Err(SendError::Api {
                code: 200,
                retry_after: None
            })
        ));
        assert!(matches!(
            parse_telegram_response(
                429,
                &serde_json::json!({"ok": false, "error_code": 429, "parameters": {"retry_after": i64::MAX}})
            ),
            Err(SendError::Api {
                code: 429,
                retry_after: Some(86_400)
            })
        ));
        assert!(matches!(
            parse_telegram_response(
                429,
                &serde_json::json!({"ok": false, "error_code": 429, "parameters": {"retry_after": -5}})
            ),
            Err(SendError::Api {
                code: 429,
                retry_after: None
            })
        ));
    }

    #[test]
    fn redaction_handles_multibyte_utf8_chat_ids_without_panicking() {
        assert_eq!(redact_destination("频道"), "****");
        assert_eq!(redact_destination("频道测试"), "****");
        assert_eq!(redact_destination("我的测试频道名称"), "****频道名称");
        assert_eq!(redact_destination("abc🔥🎉"), "****bc🔥🎉");
    }

    #[test]
    fn compute_retry_schedule_clamps_extreme_values_without_panic() {
        let now = base_time();
        let (next, retry_after) = compute_retry_schedule(now, 60, 1, Some(i64::MAX));
        assert_eq!(retry_after, Some(MAX_RETRY_AFTER_SECS));
        assert_eq!(next, now + time::Duration::seconds(MAX_RETRY_AFTER_SECS));

        let (next_neg, retry_after_neg) = compute_retry_schedule(now, 60, 100, Some(-10));
        assert_eq!(retry_after_neg, None);
        assert_eq!(next_neg, now + time::Duration::seconds(MAX_BACKOFF_SECS));

        let (next_zero, retry_after_zero) = compute_retry_schedule(now, 60, 1, Some(0));
        assert_eq!(retry_after_zero, None);
        assert_eq!(next_zero, now + time::Duration::seconds(60));
    }

    #[tokio::test]
    async fn recover_stale_in_flight_respects_lease_boundary() {
        let (_dir, pool) = test_pool().await;
        seed_incident(&pool).await;
        let now = base_time();
        let mut conn = pool.acquire().await.unwrap();
        let event_id = record_notification_event(
            &mut conn,
            NotificationEventInput {
                kind: "incident",
                incident_id: Some("inc-1"),
                rule_key: Some("node.rpc_unreachable"),
                subject: Some((SubjectKind::Node, "node-a")),
                severity: "critical",
                summary: "lease boundary",
            },
            &channels(Some(telegram_channel(true))),
            now,
        )
        .await
        .unwrap();
        let delivery_id = deliveries_for_event(&mut conn, &event_id).await.unwrap()[0]
            .delivery_id
            .clone();

        // Active inside the lease (1 second shy of expiry): must remain in_flight.
        let still_active =
            format_rfc3339(now - time::Duration::seconds(IN_FLIGHT_LEASE.as_secs() as i64 - 1));
        sqlx::query(
            "UPDATE notification_deliveries SET state = 'in_flight', updated_at = $1 WHERE delivery_id = $2",
        )
        .bind(&still_active)
        .bind(&delivery_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        assert_eq!(recover_stale_in_flight(&mut conn, now).await.unwrap(), 0);
        assert_eq!(
            load_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            "in_flight"
        );

        // At the exact lease cutoff: must be recovered to pending.
        let expired =
            format_rfc3339(now - time::Duration::seconds(IN_FLIGHT_LEASE.as_secs() as i64));
        sqlx::query("UPDATE notification_deliveries SET updated_at = $1 WHERE delivery_id = $2")
            .bind(&expired)
            .bind(&delivery_id)
            .execute(&mut *conn)
            .await
            .unwrap();
        assert_eq!(recover_stale_in_flight(&mut conn, now).await.unwrap(), 1);
        assert_eq!(
            load_delivery(&mut conn, &delivery_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            "pending"
        );
    }

    #[tokio::test]
    async fn telegram_provider_enforces_json_ok_no_redirects_bounded_body_and_token_security() {
        use std::convert::Infallible;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempdir().unwrap();
        let token_path = dir.path().join("telegram-token");
        std::fs::write(&token_path, "secret-bot-token\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let leak_hits = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&leak_hits);
        let mode = Arc::new(std::sync::Mutex::new("html_200"));
        let current_mode = Arc::clone(&mode);

        let app = axum::Router::new()
            .route(
                "/botsecret-bot-token/sendMessage",
                axum::routing::post(move || {
                    let mode = Arc::clone(&current_mode);
                    async move {
                        let choice = *mode.lock().unwrap();
                        match choice {
                            "html_200" => axum::response::Response::builder()
                                .status(200)
                                .header(axum::http::header::CONTENT_TYPE, "text/html")
                                .body(axum::body::Body::from("<html>502 Bad Gateway</html>"))
                                .unwrap(),
                            "empty_json_200" => axum::response::Response::builder()
                                .status(200)
                                .header(axum::http::header::CONTENT_TYPE, "application/json")
                                .body(axum::body::Body::from("{}"))
                                .unwrap(),
                            "ok_json_200" => axum::response::Response::builder()
                                .status(200)
                                .header(axum::http::header::CONTENT_TYPE, "application/json")
                                .body(axum::body::Body::from(r#"{"ok":true}"#))
                                .unwrap(),
                            "redirect_302" => axum::response::Response::builder()
                                .status(302)
                                .header(axum::http::header::LOCATION, "/leak")
                                .body(axum::body::Body::empty())
                                .unwrap(),
                            "oversized_stream" => {
                                let (tx, rx) =
                                    tokio::sync::mpsc::channel::<Result<Vec<u8>, Infallible>>(4);
                                tokio::spawn(async move {
                                    for _ in 0..20 {
                                        if tx.send(Ok(vec![b'a'; 8 * 1024])).await.is_err() {
                                            return;
                                        }
                                    }
                                    std::future::pending::<()>().await;
                                    drop(tx);
                                });
                                axum::response::Response::builder()
                                    .status(200)
                                    .body(axum::body::Body::from_stream(
                                        tokio_stream::wrappers::ReceiverStream::new(rx),
                                    ))
                                    .unwrap()
                            }
                            _ => unreachable!(),
                        }
                    }
                }),
            )
            .route(
                "/leak",
                axum::routing::any(move || {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "leaked"
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let provider =
            TelegramProvider::for_tests(&format!("http://{addr}"), Duration::from_secs(5));
        let channel = TelegramChannel {
            enabled: true,
            token_file: token_path.clone(),
            chat_id: "123456789".to_owned(),
            max_attempts: 3,
            retry_base_seconds: 60,
        };

        assert!(matches!(
            provider.send(&channel, "hello").await,
            Err(SendError::Api {
                code: 200,
                retry_after: None
            })
        ));

        *mode.lock().unwrap() = "empty_json_200";
        assert!(matches!(
            provider.send(&channel, "hello").await,
            Err(SendError::Api {
                code: 200,
                retry_after: None
            })
        ));

        *mode.lock().unwrap() = "redirect_302";
        assert!(matches!(
            provider.send(&channel, "hello").await,
            Err(SendError::Api {
                code: 302,
                retry_after: None
            })
        ));
        assert_eq!(leak_hits.load(Ordering::SeqCst), 0);

        *mode.lock().unwrap() = "oversized_stream";
        assert!(matches!(
            provider.send(&channel, "hello").await,
            Err(SendError::Network)
        ));

        *mode.lock().unwrap() = "ok_json_200";
        provider.send(&channel, "hello").await.unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let link_path = dir.path().join("token-link");
            std::os::unix::fs::symlink(&token_path, &link_path).unwrap();
            let symlink_channel = TelegramChannel {
                token_file: link_path,
                ..channel.clone()
            };
            assert!(matches!(
                provider.send(&symlink_channel, "hello").await,
                Err(SendError::Config { .. })
            ));

            std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o640)).unwrap();
            assert!(matches!(
                provider.send(&channel, "hello").await,
                Err(SendError::Config { .. })
            ));
        }

        handle.abort();
    }
}
