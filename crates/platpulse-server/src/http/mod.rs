//! HTTP surface: route groups, health, and Web asset hosting.
//!
//! Phase 0 established the three route groups (`/api/public/v1`,
//! `/api/admin/v1`, `/api/agent/v1`) with independent middleware and DTO
//! namespaces, minimal `/health/*` routes, and the SPA asset pipeline with
//! `/api/*` kept out of the SPA fallback.
//!
//! P1-01 adds human authentication: public routes (except login) require a
//! valid human Session because Guest access is disabled by default, Admin
//! additionally requires the Owner role, and the Agent group is refused
//! with `setup_required` until the first Owner exists (design §13.3).

pub(crate) mod access;
pub(crate) mod admin;
pub(crate) mod agent;
pub(crate) mod alerts_admin;
pub(crate) mod health;
pub(crate) mod notifications_admin;
pub(crate) mod operations_admin;
pub(crate) mod public;
pub(crate) mod realtime;
pub(crate) mod report_ingestion;
pub(crate) mod validators_admin;
pub(crate) mod write_fence;

use crate::http::realtime::{AdminResource, PublicResource};
use ipnet::IpNet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, Request, State};
use axum::http::HeaderMap;
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderName, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use tower_http::services::fs::{ServeDir, ServeFile};
use tower_http::set_header::SetResponseHeaderLayer;

use crate::auth::{
    AuthConfig, LOGIN_IP_MAX_ATTEMPTS, LOGIN_MAX_ATTEMPTS, LOGIN_RATE_LIMIT_WINDOW,
    LoginAuditThrottle, RateLimiter, SessionError, SessionInfo, authenticate_token, cookie_value,
};
use crate::database::ServerDatabase;
use crate::enrollment::{ENROLL_MAX_ATTEMPTS, ENROLL_RATE_LIMIT_WINDOW};
use crate::http::realtime::RealtimeHub;
use crate::http::write_fence::WriteFences;

pub(crate) const PUBLIC_REALTIME_CURSOR_HEADER: HeaderName =
    HeaderName::from_static("x-platpulse-public-realtime-cursor");
pub(crate) const ADMIN_REALTIME_CURSOR_HEADER: HeaderName =
    HeaderName::from_static("x-platpulse-admin-realtime-cursor");

/// Response header every route group middleware sets so the group namespace
/// is observable on the wire.
pub(crate) const ROUTE_GROUP_HEADER: HeaderName =
    HeaderName::from_static("x-platpulse-route-group");

const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// Unified API error envelope: clients depend only on `code`;
/// `message` never leaks SQL, RPC URLs, credentials, or stacks; `requestId`
/// correlates a response with its request log; `fields` carries per-field
/// validation details when a later ticket adds them.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ApiErrorBody {
    error: ApiError,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ApiError {
    code: &'static str,
    #[schema(value_type = String)]
    message: std::borrow::Cow<'static, str>,
    #[serde(rename = "requestId")]
    request_id: String,
    fields: Vec<String>,
}

impl ApiErrorBody {
    fn not_found(request_id: &str) -> Self {
        Self::new("not_found", "route not found", request_id)
    }

    pub(crate) fn new(code: &'static str, message: &'static str, request_id: &str) -> Self {
        Self {
            error: ApiError {
                code,
                message: std::borrow::Cow::Borrowed(message),
                request_id: request_id.to_owned(),
                fields: Vec::new(),
            },
        }
    }

    /// Error envelope carrying a validated, non-sensitive dynamic message
    /// (used for typed alert validation failures).
    pub(crate) fn with_message(code: &'static str, message: String, request_id: &str) -> Self {
        let message = crate::redaction::redact_sensitive(&message);
        Self {
            error: ApiError {
                code,
                message: std::borrow::Cow::Owned(message),
                request_id: request_id.to_owned(),
                fields: Vec::new(),
            },
        }
    }

    /// Error envelope with audit/field references (issue #46: confirmation
    /// and mutation errors carry request and audit references).
    pub(crate) fn with_fields(
        code: &'static str,
        message: &'static str,
        request_id: &str,
        fields: Vec<String>,
    ) -> Self {
        let fields = fields
            .into_iter()
            .map(|field| crate::redaction::redact_sensitive(&field))
            .collect();
        Self {
            error: ApiError {
                code,
                message: std::borrow::Cow::Borrowed(message),
                request_id: request_id.to_owned(),
                fields,
            },
        }
    }

    /// Error envelope with a validated dynamic message and field
    /// references (used for retention safety-bound failures).
    pub(crate) fn with_fields_message(
        code: &'static str,
        message: String,
        request_id: &str,
        fields: Vec<String>,
    ) -> Self {
        let message = crate::redaction::redact_sensitive(&message);
        let fields = fields
            .into_iter()
            .map(|field| crate::redaction::redact_sensitive(&field))
            .collect();
        Self {
            error: ApiError {
                code,
                message: std::borrow::Cow::Owned(message),
                request_id: request_id.to_owned(),
                fields,
            },
        }
    }
}

/// Request correlation id inserted by `request_id_middleware` and echoed in
/// API error envelopes and the `x-request-id` response header.
#[derive(Clone)]
pub(crate) struct RequestId(Arc<str>);

#[cfg(test)]
impl RequestId {
    /// The fixed id a test hands a handler it calls directly.
    pub(crate) fn for_test() -> Self {
        Self(Arc::from("test"))
    }
}

async fn request_metrics_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let response = next.run(request).await;
    let status = response.status().as_u16();
    state.metrics.observe_http_response(&path, status);
    if path == platpulse_core::protocol::AGENT_API_REPORTS_PATH
        || path == platpulse_core::protocol::AGENT_API_REPORTS_PATH_V2
    {
        let outcome = response
            .extensions()
            .get::<platpulse_core::ReceiptDisposition>()
            .map(|disposition| match disposition {
                platpulse_core::ReceiptDisposition::Accepted => "accepted",
                platpulse_core::ReceiptDisposition::PartiallyAccepted => "partially_accepted",
                platpulse_core::ReceiptDisposition::Rejected => "rejected",
            })
            .unwrap_or("unknown");
        state.metrics.observe_report(outcome);
        if response
            .extensions()
            .get::<platpulse_core::ReceiptDisposition>()
            .is_some()
        {
            state.metrics.observe_receipt(outcome);
        }
    }
    response
}

async fn request_id_middleware(mut request: Request, next: Next) -> Response {
    use tracing::Instrument as _;

    let id = uuid::Uuid::new_v4().to_string();
    let path = request.uri().path().to_owned();
    let route_group = route_group(&path);
    // The span is error-level so it stays attached to warnings even when the
    // operator lowers the level; the identity fields are filled in by the
    // Agent handlers once they are authenticated and validated (issue #250).
    let span = tracing::error_span!(
        "request",
        request_id = %id,
        route_group,
        route = %path,
        agent_id = tracing::field::Empty,
        boot_id = tracing::field::Empty,
        report_id = tracing::field::Empty,
        report_sequence = tracing::field::Empty,
    );
    request
        .extensions_mut()
        .insert(RequestId(Arc::from(id.as_str())));
    let started = std::time::Instant::now();
    let mut response = next.run(request).instrument(span.clone()).await;
    match response.headers_mut().get_mut(&X_REQUEST_ID) {
        Some(value) => *value = HeaderValue::from_str(&id).expect("uuid is a valid header value"),
        None => {
            response.headers_mut().insert(
                X_REQUEST_ID,
                HeaderValue::from_str(&id).expect("uuid is a valid header value"),
            );
        }
    }
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    span.in_scope(|| log_request_completion(&path, &response, duration_ms));
    response
}

/// Coarse route group for log filtering; never derived from user input beyond
/// the fixed prefixes.
fn route_group(path: &str) -> &'static str {
    if path.starts_with("/api/agent/") {
        "agent"
    } else if path.starts_with("/api/admin/") {
        "admin"
    } else if path.starts_with("/api/public/") {
        "public"
    } else if path.starts_with("/health/") {
        "health"
    } else if path.starts_with("/api/") {
        "api"
    } else {
        "web"
    }
}

/// One completion line per request. A report's receipt is the interesting
/// fact: an accepted report is routine (debug, so a collection interval does
/// not flood the journal), a partial acceptance is info and a whole-report
/// rejection is a warning. Any other request is debug unless the Server failed
/// it (5xx = warn).
fn log_request_completion(path: &str, response: &Response, duration_ms: u64) {
    let status = response.status().as_u16();
    let disposition = response
        .extensions()
        .get::<platpulse_core::ReceiptDisposition>()
        .copied();
    if let Some(disposition) = disposition
        && (path == platpulse_core::protocol::AGENT_API_REPORTS_PATH
            || path == platpulse_core::protocol::AGENT_API_REPORTS_PATH_V2)
    {
        match disposition {
            platpulse_core::ReceiptDisposition::Accepted => {
                tracing::debug!(status, duration_ms, outcome = "accepted", "report ingested");
            }
            platpulse_core::ReceiptDisposition::PartiallyAccepted => tracing::info!(
                status,
                duration_ms,
                outcome = "partially_accepted",
                "report ingested"
            ),
            platpulse_core::ReceiptDisposition::Rejected => {
                tracing::warn!(status, duration_ms, outcome = "rejected", "report ingested");
            }
        }
        return;
    }
    if response.status().is_server_error() {
        tracing::warn!(status, duration_ms, "request failed");
    } else {
        tracing::debug!(status, duration_ms, "request completed");
    }
}

/// Capture the route group's realtime cursor before a REST handler reads its
/// projection. The browser uses the response cursor as the lower bound for
/// its first SSE connection, closing the REST/SSE interleaving gap.
async fn realtime_cursor_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let (header_name, cursor) = match request.uri().path() {
        path if path.starts_with("/api/public/v1/") => (
            Some(PUBLIC_REALTIME_CURSOR_HEADER),
            Some(state.public_realtime().current_id()),
        ),
        path if path.starts_with("/api/admin/v1/") => (
            Some(ADMIN_REALTIME_CURSOR_HEADER),
            Some(state.admin_realtime().current_id()),
        ),
        _ => (None, None),
    };
    let mut response = next.run(request).await;
    if let (Some(header_name), Some(cursor)) = (header_name, cursor) {
        response.headers_mut().insert(
            header_name,
            HeaderValue::from_str(&cursor.to_string()).expect("cursor is a valid header"),
        );
    }
    response
}

/// The authenticated human session carried by a request that passed the
/// session guard.
#[derive(Clone)]
pub(crate) struct AuthenticatedSession(pub SessionInfo);

pub(crate) const ALERT_WORKER_HEARTBEAT_INDEX: usize = 0;
pub(crate) const NOTIFICATION_WORKER_HEARTBEAT_INDEX: usize = 1;
pub(crate) const OPERATION_WORKER_HEARTBEAT_INDEX: usize = 2;
const CRITICAL_WORKER_COUNT: usize = 3;
const CRITICAL_WORKER_HEARTBEAT_STALE_AFTER_MS: u64 = 120_000;

#[derive(Debug)]
pub(crate) struct ServerRuntime {
    accepting: AtomicBool,
    shutting_down: AtomicBool,
    corrupt: AtomicBool,
    critical_workers: AtomicBool,
    critical_worker_heartbeats_ms: [AtomicU64; CRITICAL_WORKER_COUNT],
    critical_worker_enabled: AtomicBool,
    in_flight_ingestion: AtomicUsize,
    drained: Notify,
}

impl ServerRuntime {
    fn new() -> Self {
        Self {
            accepting: AtomicBool::new(true),
            shutting_down: AtomicBool::new(false),
            corrupt: AtomicBool::new(false),
            critical_workers: AtomicBool::new(true),
            critical_worker_heartbeats_ms: std::array::from_fn(|_| AtomicU64::new(0)),
            critical_worker_enabled: AtomicBool::new(true),
            in_flight_ingestion: AtomicUsize::new(0),
            drained: Notify::new(),
        }
    }

    fn begin_ingestion(&self) -> bool {
        if !self.accepting.load(Ordering::Acquire) {
            return false;
        }
        self.in_flight_ingestion.fetch_add(1, Ordering::AcqRel);
        if !self.accepting.load(Ordering::Acquire) {
            self.finish_ingestion();
            return false;
        }
        true
    }

    fn finish_ingestion(&self) {
        if self.in_flight_ingestion.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.drained.notify_waiters();
        }
    }

    fn mark_worker_heartbeat_for(&self, worker_index: usize) {
        let heartbeat = now_millis();
        if let Some(slot) = self.critical_worker_heartbeats_ms.get(worker_index) {
            slot.store(heartbeat, Ordering::Release);
            self.critical_workers.store(true, Ordering::Release);
        }
    }

    #[cfg(test)]
    fn mark_worker_heartbeat(&self) {
        for worker_index in 0..CRITICAL_WORKER_COUNT {
            self.mark_worker_heartbeat_for(worker_index);
        }
    }

    #[cfg(test)]
    fn fail_critical_worker(&self) {
        self.critical_worker_enabled.store(false, Ordering::Release);
    }

    #[cfg(test)]
    fn recover_critical_worker(&self) {
        self.critical_worker_enabled.store(true, Ordering::Release);
        self.mark_worker_heartbeat();
    }

    fn critical_workers_healthy(&self) -> bool {
        if self.shutting_down.load(Ordering::Acquire) {
            return false;
        }
        let now = now_millis();
        self.critical_workers.load(Ordering::Acquire)
            && self.critical_worker_enabled.load(Ordering::Acquire)
            && self.critical_worker_heartbeats_ms.iter().all(|heartbeat| {
                let heartbeat = heartbeat.load(Ordering::Acquire);
                heartbeat != 0
                    && now.saturating_sub(heartbeat) <= CRITICAL_WORKER_HEARTBEAT_STALE_AFTER_MS
            })
    }

    fn begin_shutdown(&self) {
        self.accepting.store(false, Ordering::Release);
        self.shutting_down.store(true, Ordering::Release);
        self.critical_workers.store(false, Ordering::Release);
    }

    async fn wait_for_ingestion(&self, deadline: tokio::time::Instant) -> bool {
        loop {
            // Register for the wakeup before reading the count. `notify_waiters`
            // reaches only a `Notified` that already exists (created, not
            // necessarily polled), so the last ingestion finishing between the
            // read and the registration would be missed and the drain would sit
            // out its whole deadline.
            let finished = self.drained.notified();
            if self.in_flight_ingestion.load(Ordering::Acquire) == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, finished).await.is_err() {
                return false;
            }
        }
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
pub(crate) struct IngestionGuard<'a> {
    runtime: &'a ServerRuntime,
}
impl Drop for IngestionGuard<'_> {
    fn drop(&mut self) {
        self.runtime.finish_ingestion();
    }
}

/// the SPA entry is immutable for the process lifetime and is served with
/// `Cache-Control: no-cache` so clients revalidate.
#[derive(Clone)]
pub struct AppState {
    db: Arc<ServerDatabase>,
    auth: Arc<AuthConfig>,
    login_limiter: Arc<RateLimiter>,
    login_ip_limiter: Arc<RateLimiter>,
    login_audit_throttle: Arc<LoginAuditThrottle>,
    enroll_limiter: Arc<RateLimiter>,
    recover_limiter: Arc<RateLimiter>,
    web_assets: Option<PathBuf>,
    web_index: Option<Bytes>,
    web_assets_ready: bool,
    runtime: Arc<ServerRuntime>,
    shutdown: Arc<Notify>,
    pub(crate) proxy_policy: ProxyTrustPolicy,
    channels: crate::config::NotificationChannels,
    delivery_provider: Arc<dyn crate::notifications::DeliveryProvider>,
    validator_provider: crate::validator::SharedValidatorProvider,
    /// Seconds after which a last-good Validator observation is stale.
    /// Derived from the configured refresh interval (two intervals).
    validator_freshness_seconds: i64,
    /// Configured IANA timezone the Validator daily and calendar-month buckets
    /// are formed in (#219). Trend reads answer in this calendar instead of
    /// silently re-bucketing stored samples into UTC.
    validator_timezone: String,
    backup_dir: Option<PathBuf>,
    geo: Arc<crate::geo::GeoLoader>,
    geo_config: Arc<std::sync::RwLock<crate::geo::GeoConfig>>,
    geo_config_changed: Arc<Notify>,
    geo_wake: Arc<Notify>,
    external_geo: crate::geo_external::ExternalGeoPaths,
    geo_refresh: crate::geo_refresh::GeoRefreshRegistry,
    pub(crate) public_realtime: RealtimeHub<PublicResource>,
    pub(crate) admin_realtime: RealtimeHub<AdminResource>,
    public_networks_cache: Arc<crate::public_projection::PublicNetworksCache>,
    public_metrics_cache: Arc<crate::public_projection::PublicMetricsCache>,
    metrics: crate::metrics::MetricsRegistry,
    capacity: Arc<crate::capacity::CapacityProtection>,
    /// Serializes the read-then-write invariants that share a subject per
    /// Agent, Node and notification channel (ADR 0007, ADR 0013); see
    /// `http::write_fence`.
    write_fences: Arc<WriteFences>,
    /// Leader-follower durable group commit coordinator for SQLite Report
    /// Ingestion.
    report_group_commit: Arc<crate::http::report_ingestion::SqliteGroupCommit>,
    /// Transactional write-through cache for per-Node Peer and RPC projections.
    ingestion_cache: Arc<crate::http::report_ingestion::IngestionStateCache>,
}

impl AppState {
    /// Build application state with the given authentication policy. The
    /// Web assets directory is optional: the Server must start without Web
    /// assets (design §12) and report `web_assets_missing` from
    /// `/health/ready` instead. Readiness requires both `index.html` and
    /// the hashed `assets/` directory: an incomplete build must not report
    /// ready.
    pub fn new(db: ServerDatabase, web_assets: Option<PathBuf>, auth: AuthConfig) -> Self {
        Self::new_with_proxy_policy(
            db,
            web_assets,
            auth,
            Vec::new(),
            None,
            crate::config::NotificationChannels::default(),
        )
    }

    /// Override the delivery provider (test doubles use this seam).
    pub fn with_delivery_provider(
        mut self,
        provider: Arc<dyn crate::notifications::DeliveryProvider>,
    ) -> Self {
        self.delivery_provider = provider;
        self
    }

    /// Configure the optional server-side GeoLite Country loader. The
    /// loader's path is deployment configuration: it is recorded in the Geo
    /// configuration so the Admin surface can report whether Local MMDB is
    /// selectable, but it is never writable through the Admin API.
    pub fn with_geo_loader(mut self, geo: Arc<crate::geo::GeoLoader>) -> Self {
        let mut config = self
            .geo_config
            .write()
            .expect("Geo configuration lock poisoned");
        config.mmdb_path = geo.path().map(PathBuf::from);
        drop(config);
        self.geo = geo;
        self
    }

    /// Apply a provider selection. Startup passes the persisted selection;
    /// tests use it to select a provider explicitly.
    pub fn with_geo_provider(self, selection: crate::geo::GeoSelection) -> Self {
        self.apply_geo_provider(selection);
        self
    }

    /// Override one External Geo Provider's outbound boundary. Deterministic
    /// tests point it at a loopback stub; the production default is the fixed
    /// endpoint and is never reachable from configuration or an API.
    pub fn with_external_geo_client(
        mut self,
        provider: crate::geo::GeoProvider,
        client: Arc<crate::geo_external::ExternalGeoClient>,
    ) -> Self {
        self.external_geo.set(provider, client);
        self
    }

    pub fn with_validator_provider(
        mut self,
        provider: crate::validator::SharedValidatorProvider,
    ) -> Self {
        self.validator_provider = provider;
        self
    }

    /// Set the Validator freshness window (two configured refresh intervals).
    pub fn with_validator_freshness_seconds(mut self, seconds: i64) -> Self {
        self.validator_freshness_seconds = seconds.max(1);
        self
    }

    pub(crate) fn validator_freshness_seconds(&self) -> i64 {
        self.validator_freshness_seconds
    }

    /// Set the configured Validator analytics timezone (IANA). The Server
    /// validates it at configuration load, so an invalid value here would only
    /// come from a caller that bypassed configuration.
    pub fn with_validator_timezone(mut self, timezone: String) -> Self {
        self.validator_timezone = timezone;
        self
    }

    /// The configured Validator analytics timezone. Stored Validator buckets
    /// are only served under this calendar (#219): a stored bucket keeps the
    /// calendar it was formed in instead of being silently re-bucketed.
    pub(crate) fn validator_timezone(&self) -> &str {
        &self.validator_timezone
    }

    /// Point backup Operations at a dedicated backup directory
    /// (never inside the Server state directory). `None` keeps the
    /// backup surface honestly NotConfigured.
    pub fn with_backup_dir(mut self, backup_dir: Option<PathBuf>) -> Self {
        self.backup_dir = backup_dir;
        self
    }

    /// Build state with the listener's explicit trusted-proxy policy. Proxy
    /// headers are accepted only from a matching peer and only when the
    /// configured asserted scheme is HTTPS. `channels` carries the resolved
    /// notification channel policy.
    pub fn new_with_proxy_policy(
        db: ServerDatabase,
        web_assets: Option<PathBuf>,
        auth: AuthConfig,
        trusted_proxy_cidrs: Vec<IpNet>,
        trusted_proxy_scheme: Option<String>,
        channels: crate::config::NotificationChannels,
    ) -> Self {
        let web_index = web_assets
            .as_deref()
            .and_then(|dir| std::fs::read(dir.join("index.html")).ok())
            .map(Bytes::from);
        let web_assets_ready = web_index.is_some()
            && web_assets
                .as_deref()
                .is_some_and(|dir| dir.join("assets").is_dir());
        let runtime = Arc::new(ServerRuntime::new());
        let shutdown = Arc::new(Notify::new());
        let capacity = Arc::new(crate::capacity::CapacityProtection::disabled(db.path()));
        let sse_connection_limit = crate::http::realtime::SseConnectionLimit::default();
        Self {
            db: Arc::new(db),
            auth: Arc::new(auth),
            login_limiter: Arc::new(RateLimiter::new(
                LOGIN_MAX_ATTEMPTS,
                LOGIN_RATE_LIMIT_WINDOW,
            )),
            login_ip_limiter: Arc::new(RateLimiter::new(
                LOGIN_IP_MAX_ATTEMPTS,
                LOGIN_RATE_LIMIT_WINDOW,
            )),
            login_audit_throttle: Arc::new(LoginAuditThrottle::default()),
            enroll_limiter: Arc::new(RateLimiter::new(
                ENROLL_MAX_ATTEMPTS,
                ENROLL_RATE_LIMIT_WINDOW,
            )),
            recover_limiter: Arc::new(RateLimiter::new(
                crate::enrollment::RECOVER_MAX_ATTEMPTS,
                crate::enrollment::RECOVER_RATE_LIMIT_WINDOW,
            )),
            web_assets,
            web_index,
            web_assets_ready,
            runtime,
            shutdown,
            proxy_policy: ProxyTrustPolicy {
                trusted_proxy_cidrs,
                trusted_proxy_scheme,
            },
            channels,
            delivery_provider: Arc::new(crate::notifications::TelegramProvider::default()),
            validator_provider: Arc::new(crate::validator::DisabledValidatorProvider),
            validator_freshness_seconds: 120,
            validator_timezone: "UTC".to_owned(),
            backup_dir: None,
            geo: Arc::new(crate::geo::GeoLoader::disabled()),
            geo_config: Arc::new(std::sync::RwLock::new(crate::geo::GeoConfig::disabled())),
            geo_config_changed: Arc::new(Notify::new()),
            geo_wake: Arc::new(Notify::new()),
            external_geo: crate::geo_external::ExternalGeoPaths::production(),
            geo_refresh: crate::geo_refresh::GeoRefreshRegistry::default(),
            public_realtime: RealtimeHub::with_connection_limit(sse_connection_limit.clone()),
            admin_realtime: RealtimeHub::with_connection_limit(sse_connection_limit),
            public_networks_cache: Arc::new(crate::public_projection::PublicNetworksCache::new()),
            public_metrics_cache: Arc::new(crate::public_projection::PublicMetricsCache::new()),
            metrics: crate::metrics::MetricsRegistry::new(),
            capacity,
            write_fences: Arc::new(WriteFences::new()),
            report_group_commit: Arc::new(crate::http::report_ingestion::SqliteGroupCommit::new()),
            ingestion_cache: Arc::new(crate::http::report_ingestion::IngestionStateCache::new()),
        }
    }

    /// Override the capacity visibility and low-space protection policy
    /// (design §11.5, issue #212). The default keeps optional history moving
    /// and reports capacity without pausing anything.
    pub fn with_capacity(mut self, capacity: Arc<crate::capacity::CapacityProtection>) -> Self {
        self.capacity = capacity;
        self
    }

    /// The resolved capacity protection policy and its current state.
    pub fn capacity(&self) -> &crate::capacity::CapacityProtection {
        &self.capacity
    }

    /// The Agent, Node and notification-channel write fences (see
    /// `http::write_fence`).
    pub(crate) fn write_fences(&self) -> &WriteFences {
        &self.write_fences
    }

    pub(crate) fn report_group_commit(&self) -> &crate::http::report_ingestion::SqliteGroupCommit {
        &self.report_group_commit
    }

    pub(crate) fn ingestion_cache(&self) -> &crate::http::report_ingestion::IngestionStateCache {
        &self.ingestion_cache
    }

    pub(crate) fn begin_shutdown(&self) {
        let now = crate::auth::format_rfc3339(crate::auth::now_utc());
        self.geo_refresh
            .abort_active(crate::geo_refresh::RefreshAbort::ServerShutdown, &now);
        self.runtime.begin_shutdown();
        self.shutdown.notify_waiters();
        self.geo_config_changed.notify_waiters();
        self.public_realtime.shutdown();
        self.admin_realtime.shutdown();
    }

    pub(crate) fn shutdown_signal(&self) -> tokio::sync::futures::Notified<'_> {
        self.shutdown.notified()
    }

    pub async fn wait_for_ingestion(&self, deadline: tokio::time::Instant) -> bool {
        self.runtime.wait_for_ingestion(deadline).await
    }

    /// Flush the write-ahead log into the main database file.
    ///
    /// Deliberately a FULL checkpoint rather than TRUNCATE: resetting the WAL on
    /// the shutdown path is the trigger identified in
    /// docs/research/server-db-corruption-investigation.md for the upstream
    /// WAL-reset corruption bug (SQLite < 3.51.3), and the truncation buys
    /// nothing - the frames are already in the main file and any remaining WAL
    /// content is replayed on the next start.
    pub async fn checkpoint_wal(&self) -> Result<(), sqlx::Error> {
        self.db.checkpoint_wal().await
    }

    pub(crate) fn ingestion_guard(&self) -> Option<IngestionGuard<'_>> {
        self.runtime.begin_ingestion().then_some(IngestionGuard {
            runtime: &self.runtime,
        })
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.runtime.shutting_down.load(Ordering::Acquire)
    }
    pub(crate) fn is_corrupt(&self) -> bool {
        self.runtime.corrupt.load(Ordering::Acquire)
    }
    /// Latch runtime corruption when the Storage Backend classifies a real
    /// query's error as corruption (`SQLITE_CORRUPT`/`SQLITE_NOTADB` on
    /// SQLite). The latch never clears: once a page is corrupt, a later
    /// successful query must not let readiness claim health again (ADR 0008,
    /// issue #194). Cold tables are covered by the offline checks.
    pub(crate) fn note_database_error(&self, error: &sqlx::Error) {
        if crate::database::is_corruption_error(error) {
            self.runtime.corrupt.store(true, Ordering::Release);
        }
    }

    pub(crate) fn critical_workers_healthy(&self) -> bool {
        self.runtime.critical_workers_healthy()
    }

    pub(crate) fn mark_critical_worker_heartbeat(&self, worker_index: usize) {
        self.runtime.mark_worker_heartbeat_for(worker_index);
    }

    #[cfg(test)]
    pub(crate) fn set_critical_worker_heartbeat_for_test(
        &self,
        worker_index: usize,
        heartbeat_ms: u64,
    ) {
        if let Some(slot) = self.runtime.critical_worker_heartbeats_ms.get(worker_index) {
            slot.store(heartbeat_ms, Ordering::Release);
        }
    }

    pub(crate) fn public_realtime(&self) -> RealtimeHub<PublicResource> {
        self.public_realtime.clone()
    }

    pub(crate) fn admin_realtime(&self) -> RealtimeHub<AdminResource> {
        self.admin_realtime.clone()
    }

    pub(crate) fn public_networks_cache(&self) -> &crate::public_projection::PublicNetworksCache {
        &self.public_networks_cache
    }

    pub(crate) fn public_metrics_cache(&self) -> &crate::public_projection::PublicMetricsCache {
        &self.public_metrics_cache
    }

    #[cfg(test)]
    pub(crate) fn with_max_sse_connections(mut self, max_connections: usize) -> Self {
        let limit = crate::http::realtime::SseConnectionLimit::new(max_connections);
        self.public_realtime = RealtimeHub::with_connection_limit(limit.clone());
        self.admin_realtime = RealtimeHub::with_connection_limit(limit);
        self
    }

    /// The Server database handle owned by this state. Callers observe
    /// committed state through the same owning connection, which matters
    /// because the Server holds exclusive SQLite locking on that file.
    pub fn db(&self) -> &ServerDatabase {
        &self.db
    }

    pub(crate) fn channels(&self) -> &crate::config::NotificationChannels {
        &self.channels
    }

    pub(crate) fn backup_dir(&self) -> Option<&PathBuf> {
        self.backup_dir.as_ref()
    }

    /// The process-local Geo provider selection and generation.
    pub(crate) fn geo_config(&self) -> crate::geo::GeoConfig {
        self.geo_config
            .read()
            .expect("Geo configuration lock poisoned")
            .clone()
    }

    /// Update the process-local selection after the durable selection has
    /// been committed, and wake the background path so a newly enabled
    /// provider starts working immediately.
    pub(crate) fn apply_geo_provider(&self, selection: crate::geo::GeoSelection) {
        {
            let mut config = self
                .geo_config
                .write()
                .expect("Geo configuration lock poisoned");
            config.provider = selection.provider;
            config.generation = selection.generation;
        }
        // A refresh that was running under the previous selection can no
        // longer produce results for the current one, so its terminal state
        // becomes truthful immediately instead of waiting for its worker to
        // observe the change.
        let now = crate::auth::format_rfc3339(crate::auth::now_utc());
        self.geo_refresh
            .abort_active(crate::geo_refresh::RefreshAbort::ProviderChanged, &now);
        self.geo_config_changed.notify_waiters();
        self.geo_wake.notify_one();
    }

    pub(crate) fn geo_config_changed(&self) -> Arc<Notify> {
        Arc::clone(&self.geo_config_changed)
    }

    pub(crate) fn geo_backfill_wake(&self) -> Arc<Notify> {
        Arc::clone(&self.geo_wake)
    }

    /// Wake the background resolution path after a Peer reference changed.
    pub(crate) fn notify_geo_backfill(&self) {
        self.geo_wake.notify_one();
    }

    /// The effective Geo status every projection reads. A Disabled provider
    /// is the only configuration that short-circuits country projection.
    ///
    /// A configured local database still reports its own load metadata and
    /// failure while Disabled: the Owner must be able to see that the
    /// database Local MMDB would use is unusable *before* selecting it, and
    /// the reported error is already path-free.
    ///
    /// An External Geo Provider reads no database, so its state describes the
    /// outbound path instead. A bounded rate-limit backoff is the one
    /// condition this process can state without reading the retained cache,
    /// and it is reported with the same path-free vocabulary the rest of the
    /// diagnostic uses; the reason string comes from the selected provider's
    /// own profile, so one provider's failure never names another's endpoint.
    pub(crate) fn geo_status(&self) -> crate::geo::GeoStatus {
        let config = self.geo_config();
        if config.provider.needs_local_database() {
            return self.geo.status();
        }
        let mut status = self.geo.status();
        if let Some(client) = self.external_geo.get(config.provider) {
            let now = crate::auth::format_rfc3339(crate::auth::now_utc());
            let throttled = client.throttled_until(&now).is_some();
            let failing = client.last_failure();
            // An external path has no database to load, so its state is the
            // outbound path's own: Error while the endpoint is rate limiting
            // this Server or while the most recent attempt produced no usable
            // result, Current otherwise. The reason comes from the provider's
            // own profile, so it never names another provider's endpoint.
            let profile = client.profile();
            status.state = if throttled || failing {
                "error"
            } else {
                "current"
            }
            .to_owned();
            status.build_epoch = None;
            status.digest = None;
            status.loaded_at = None;
            status.last_error = match (throttled, failing) {
                (true, _) => Some(profile.throttle_reason.to_owned()),
                (false, true) => Some(profile.failure_reason.to_owned()),
                (false, false) => None,
            };
            return status;
        }
        status.state = "disabled".to_owned();
        status
    }

    pub(crate) fn geo(&self) -> &Arc<crate::geo::GeoLoader> {
        &self.geo
    }

    /// The process-local Owner-triggered refresh registry (issue #136).
    pub(crate) fn geo_refresh(&self) -> &crate::geo_refresh::GeoRefreshRegistry {
        &self.geo_refresh
    }

    /// The outbound path of one External Geo Provider, or `None` when the
    /// provider does not resolve outside this Server. Every caller that needs
    /// a provider's outbound state goes through this one lookup, so a new
    /// external provider cannot be half-wired.
    pub(crate) fn external_geo(
        &self,
        provider: crate::geo::GeoProvider,
    ) -> Option<&Arc<crate::geo_external::ExternalGeoClient>> {
        self.external_geo.get(provider)
    }

    pub(crate) fn delivery_provider(&self) -> Arc<dyn crate::notifications::DeliveryProvider> {
        Arc::clone(&self.delivery_provider)
    }

    pub(crate) fn validator_provider(&self) -> crate::validator::SharedValidatorProvider {
        Arc::clone(&self.validator_provider)
    }

    pub(crate) fn database(&self) -> Arc<ServerDatabase> {
        Arc::clone(&self.db)
    }

    pub(crate) fn auth(&self) -> &AuthConfig {
        &self.auth
    }

    pub(crate) fn login_limiter(&self) -> &RateLimiter {
        &self.login_limiter
    }

    pub(crate) fn login_ip_limiter(&self) -> &RateLimiter {
        &self.login_ip_limiter
    }

    pub(crate) fn login_audit_throttle(&self) -> &LoginAuditThrottle {
        &self.login_audit_throttle
    }

    pub(crate) fn enroll_limiter(&self) -> &RateLimiter {
        &self.enroll_limiter
    }

    pub(crate) fn recover_limiter(&self) -> &RateLimiter {
        &self.recover_limiter
    }

    pub(crate) fn web_assets(&self) -> Option<&PathBuf> {
        self.web_assets.as_ref()
    }

    fn web_index(&self) -> Option<&Bytes> {
        self.web_index.as_ref()
    }

    pub(crate) fn web_assets_ready(&self) -> bool {
        self.web_assets_ready
    }

    pub(crate) fn metrics(&self) -> crate::metrics::MetricsRegistry {
        self.metrics.clone()
    }

    pub(crate) fn in_flight_ingestion(&self) -> u64 {
        self.runtime.in_flight_ingestion.load(Ordering::Acquire) as u64
    }

    pub(crate) fn critical_worker_heartbeat_age_seconds(&self) -> Option<u64> {
        let now = now_millis();
        self.runtime
            .critical_worker_heartbeats_ms
            .iter()
            .filter_map(|slot| {
                let heartbeat = slot.load(Ordering::Acquire);
                (heartbeat != 0).then(|| now.saturating_sub(heartbeat) / 1000)
            })
            .max()
    }
}

/// Content-Security-Policy enforced on every response (no
/// inline or third-party script). The Vite production bundle only loads
/// hashed same-origin assets, so `script-src 'self'` holds; style
/// attributes set through the CSSOM are not blocked by `style-src`.
const CSP_HEADER_VALUE: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";
const HSTS_HEADER_VALUE: &str = "max-age=31536000; includeSubDomains";

/// Assemble the complete HTTP application.
pub fn build_app(state: AppState) -> Router {
    build_app_with_native_tls(state, false)
}

/// Build the application with the listener's actual transport marked for
/// Agent authentication. The marker is only installed by the direct-TLS
/// serve path; tests and plaintext listeners retain the default.
pub fn build_app_with_native_tls(state: AppState, native_tls: bool) -> Router {
    // The pre-mount theme script must run synchronously before the app bundle,
    // but CSP `script-src 'self'` forbids an inline script and Vite cannot hash
    // a `public/` file into `assets/`. Serve exactly that root file with
    // no-cache so it stays fresh; the SPA fallback still owns every other
    // non-API path.
    let theme_init_path = state
        .web_assets()
        .map(|dir| dir.join("theme-init.js"))
        .unwrap_or_else(|| PathBuf::from("/nonexistent/platpulse-web/theme-init.js"));
    let assets_dir = state
        .web_assets()
        .map(|dir| dir.join("assets"))
        .unwrap_or_else(|| PathBuf::from("/nonexistent/platpulse-web-assets"));

    // Public routes (except login and the non-sensitive access probe)
    // require a human Session; when anonymous Home is enabled, Guest GETs
    // of the read projection routes are allowed instead. Admin requires an
    // Owner session; Agent is refused with `setup_required` until the
    // first Owner exists. Guards run outside the group middleware so their
    // responses never carry route-group headers or DTOs.
    let public_group = public::router()
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            public_session_guard,
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ));
    let admin_group = admin::router()
        .merge(access::router())
        .merge(alerts_admin::router())
        .merge(operations_admin::router())
        .merge(notifications_admin::router())
        .merge(validators_admin::router())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admin_cutover_guard,
        ))
        .layer(axum::middleware::from_fn(owner_role_guard))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            human_session_guard,
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ));
    let agent_group = {
        let routes = agent::router().merge(crate::http::report_ingestion::router());
        routes
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                agent_group_guard,
            ))
            .layer(SetResponseHeaderLayer::if_not_present(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            ))
    };
    let agent_group_v2 = crate::http::report_ingestion::router_v2()
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            agent_group_guard,
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ));

    let api = Router::<AppState>::new()
        .nest("/public/v1", public_group)
        .nest("/admin/v1", admin_group)
        .nest("/agent/v1", agent_group)
        .nest("/agent/v2", agent_group_v2)
        .fallback(api_not_found);

    // Vite emits hashed assets under `assets/`; they are immutable by name
    // so the response is cacheable forever.
    let assets = Router::<AppState>::new()
        .nest_service(
            "/assets",
            ServeDir::new(assets_dir).append_index_html_on_directories(false),
        )
        .layer(SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        ));

    let theme_init = Router::<AppState>::new()
        .route_service("/theme-init.js", ServeFile::new(theme_init_path))
        .layer(SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        ));

    let app = Router::<AppState>::new()
        .nest("/api", api)
        .route("/health/live", get(health::live))
        .route("/health/ready", get(health::ready))
        .route("/metrics", axum::routing::any(api_not_found))
        .route("/metrics/{*rest}", axum::routing::any(api_not_found))
        .merge(assets)
        .merge(theme_init)
        .fallback(spa_index)
        .layer(SetResponseHeaderLayer::overriding(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP_HEADER_VALUE),
        ))
        .layer(axum::middleware::from_fn(transport_security_headers))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            proxy_header_guard,
        ))
        .layer(axum::middleware::from_fn(request_id_middleware))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            request_metrics_middleware,
        ))
        .layer(tower_http::compression::CompressionLayer::new())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            realtime_cursor_middleware,
        ))
        .with_state(state);
    if native_tls {
        app.layer(axum::middleware::from_fn(mark_native_tls_transport))
    } else {
        app
    }
}

/// Refuse Admin mutations on a converted deployment that has not passed the
/// coordinated cutover gate (issue #192). Read-only diagnostics stay available
/// so an operator can diagnose the conversion without authorizing any write.
async fn admin_cutover_guard(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if state.db().inventory_cutover().business_writes_blocked() {
        let method = request.method();
        if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
            let request_id = request
                .extensions()
                .get::<RequestId>()
                .map(|id| id.0.to_string())
                .unwrap_or_default();
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ApiErrorBody::new(
                    "inventory_cutover_required",
                    "Converted deployment awaits the coordinated Inventory cutover; stop the Server and run 'platpulse-server cutover resume'",
                    &request_id,
                )),
            )
                .into_response();
        }
    }
    next.run(request).await
}

async fn transport_security_headers(request: Request, next: Next) -> Response {
    let secure = request.extensions().get::<TrustedHttpsProxy>().is_some()
        || request.extensions().get::<NativeTlsTransport>().is_some();
    let mut response = next.run(request).await;
    if secure {
        response.headers_mut().insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static(HSTS_HEADER_VALUE),
        );
    }
    response
}

async fn mark_native_tls_transport(mut request: Request, next: Next) -> Response {
    request.extensions_mut().insert(NativeTlsTransport);
    next.run(request).await
}

#[derive(Clone)]
pub(crate) struct ProxyTrustPolicy {
    pub(crate) trusted_proxy_cidrs: Vec<IpNet>,
    pub(crate) trusted_proxy_scheme: Option<String>,
}

#[derive(Clone, Copy)]
struct TrustedHttpsProxy;

#[derive(Clone, Copy)]
struct NativeTlsTransport;

pub(crate) fn request_peer_ip(request: &Request) -> Option<std::net::IpAddr> {
    request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0.ip())
}

fn peer_is_trusted(policy: &ProxyTrustPolicy, peer: Option<std::net::IpAddr>) -> bool {
    peer.is_some_and(|peer| {
        policy
            .trusted_proxy_cidrs
            .iter()
            .any(|cidr| cidr.contains(&peer))
    }) && policy.trusted_proxy_scheme.as_deref() == Some("https")
}

fn forwarded_proto(headers: &HeaderMap) -> Option<Result<&str, ()>> {
    if headers.contains_key("forwarded") && headers.contains_key("x-forwarded-proto") {
        return Some(Err(()));
    }
    let mut forwarded_lines = headers.get_all("forwarded").iter().peekable();
    if forwarded_lines.peek().is_some() {
        let mut proto: Option<&str> = None;
        for value in forwarded_lines {
            let Ok(text) = value.to_str() else {
                return Some(Err(()));
            };
            for element in text.split(',') {
                let Some(element_proto) = element.split(';').find_map(|part| {
                    let (key, value) = part.trim().split_once('=')?;
                    key.eq_ignore_ascii_case("proto")
                        .then_some(value.trim_matches('"'))
                }) else {
                    return Some(Err(()));
                };
                if element_proto.is_empty()
                    || proto.is_some_and(|previous| previous != element_proto)
                {
                    return Some(Err(()));
                }
                proto = Some(element_proto);
            }
        }
        return Some(proto.ok_or(()));
    }
    let mut xfp_lines = headers.get_all("x-forwarded-proto").iter().peekable();
    if xfp_lines.peek().is_some() {
        let mut first: Option<&str> = None;
        for value in xfp_lines {
            let Ok(text) = value.to_str() else {
                return Some(Err(()));
            };
            for item in text.split(',').map(str::trim) {
                if item.is_empty() || first.is_some_and(|previous| previous != item) {
                    return Some(Err(()));
                }
                if first.is_none() {
                    first = Some(item);
                }
            }
        }
        return Some(first.ok_or(()));
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProxyTrustError {
    UntrustedHeaders,
    HttpsRequired,
}

#[cfg(test)]
pub(crate) fn evaluate_proxy_request(
    policy: &ProxyTrustPolicy,
    peer: Option<std::net::IpAddr>,
    headers: &HeaderMap,
) -> Result<bool, ProxyTrustError> {
    evaluate_proxy_request_with_transport(policy, peer, headers, false)
}

pub(crate) fn evaluate_proxy_request_with_transport(
    policy: &ProxyTrustPolicy,
    peer: Option<std::net::IpAddr>,
    headers: &HeaderMap,
    native_tls: bool,
) -> Result<bool, ProxyTrustError> {
    let has_forwarded =
        headers.contains_key("forwarded") || headers.contains_key("x-forwarded-proto");
    let trusted = peer_is_trusted(policy, peer);
    if has_forwarded && !trusted {
        return Err(ProxyTrustError::UntrustedHeaders);
    }
    if has_forwarded {
        if forwarded_proto(headers) != Some(Ok("https")) {
            return Err(ProxyTrustError::HttpsRequired);
        }
        return Ok(true);
    }
    if !native_tls
        && !policy.trusted_proxy_cidrs.is_empty()
        && peer.is_some_and(|ip| !ip.is_loopback())
    {
        return Err(if trusted {
            ProxyTrustError::HttpsRequired
        } else {
            ProxyTrustError::UntrustedHeaders
        });
    }
    Ok(false)
}

async fn proxy_header_guard(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let native_tls = request.extensions().get::<NativeTlsTransport>().is_some();
    match evaluate_proxy_request_with_transport(
        &state.proxy_policy,
        request_peer_ip(&request),
        request.headers(),
        native_tls,
    ) {
        Ok(true) => {
            request.extensions_mut().insert(TrustedHttpsProxy);
        }
        Ok(false) => {}
        Err(ProxyTrustError::UntrustedHeaders) => {
            return error_from_proxy_request(
                &request,
                StatusCode::FORBIDDEN,
                "untrusted_proxy_headers",
                "forwarded headers are not accepted from this peer",
            );
        }
        Err(ProxyTrustError::HttpsRequired) => {
            return error_from_proxy_request(
                &request,
                StatusCode::FORBIDDEN,
                "proxy_scheme_required",
                "trusted proxy requests must assert https",
            );
        }
    }
    stamp_client_ip(&state.proxy_policy, &mut request);
    next.run(request).await
}

fn error_from_proxy_request(
    request: &Request,
    status: StatusCode,
    code: &'static str,
    message: &'static str,
) -> Response {
    let request_id = request
        .extensions()
        .get::<RequestId>()
        .map(|id| &*id.0)
        .unwrap_or("unknown");
    (status, Json(ApiErrorBody::new(code, message, request_id))).into_response()
}

/// Client address for rate limiting: extracts the rightmost non-trusted-proxy
/// IP from `Forwarded` / `X-Forwarded-For` when the immediate peer matches
/// `ProxyTrustPolicy`, falling back to the socket peer IP (or `unknown` in
/// direct-router unit tests without connection info).
#[derive(Clone)]
pub(crate) struct ClientIp(pub String);

fn parse_forwarded_ip(raw: &str) -> Option<std::net::IpAddr> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() || trimmed.starts_with('_') || trimmed.eq_ignore_ascii_case("unknown") {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if !tail.is_empty() && !tail.starts_with(':') {
            return None;
        }
        return host.parse().ok();
    }
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return Some(ip);
    }
    let (host, port) = trimmed.split_once(':')?;
    port.parse::<u16>().ok()?;
    host.parse().ok()
}

fn forwarded_client_chain(headers: &HeaderMap) -> Vec<std::net::IpAddr> {
    if headers.contains_key("forwarded") {
        let mut chain = Vec::new();
        for header in headers.get_all("forwarded") {
            let Ok(text) = header.to_str() else {
                continue;
            };
            for element in text.split(',') {
                if let Some(ip) = element.split(';').find_map(|part| {
                    let (key, value) = part.trim().split_once('=')?;
                    key.eq_ignore_ascii_case("for")
                        .then(|| parse_forwarded_ip(value))
                        .flatten()
                }) {
                    chain.push(ip);
                }
            }
        }
        return chain;
    }
    let mut chain = Vec::new();
    for header in headers.get_all("x-forwarded-for") {
        let Ok(text) = header.to_str() else {
            continue;
        };
        for item in text.split(',') {
            if let Some(ip) = parse_forwarded_ip(item) {
                chain.push(ip);
            }
        }
    }
    chain
}

pub(crate) fn resolve_client_ip(
    policy: &ProxyTrustPolicy,
    peer: Option<std::net::IpAddr>,
    headers: &HeaderMap,
) -> String {
    if peer_is_trusted(policy, peer) {
        let chain = forwarded_client_chain(headers);
        if let Some(client) = chain.iter().rev().find(|ip| {
            !policy
                .trusted_proxy_cidrs
                .iter()
                .any(|cidr| cidr.contains(*ip))
        }) {
            return client.to_string();
        }
        if let Some(leftmost) = chain.first() {
            return leftmost.to_string();
        }
    }
    peer.map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn stamp_client_ip(policy: &ProxyTrustPolicy, request: &mut Request) {
    if request.extensions().get::<ClientIp>().is_none() {
        let peer = request_peer_ip(request);
        let ip = resolve_client_ip(policy, peer, request.headers());
        request.extensions_mut().insert(ClientIp(ip));
    }
}

/// Human session guard for the Admin group: every request must present a
/// valid session cookie (design §10.2: Guest disabled by default; design §8.4:
/// Admin requires a Viewer/Owner Session and Owner role on top).
pub(crate) async fn human_session_guard(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    session_guard(state, request, next, false).await
}

/// Human session guard for the Public group: every request except
/// `POST /login` and the anonymous `/access` probe requires a valid
/// session cookie. When anonymous Home is enabled, GET/HEAD requests of
/// the read projection routes are additionally allowed for Guests
/// (design §10.2, §8.4).
pub(crate) async fn public_session_guard(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    session_guard(state, request, next, true).await
}

/// A read projection route an anonymous Guest may use when anonymous Home
/// is enabled. Session-bearing routes (`/session`), mutations, and the
/// Agent group are never guest-readable.
fn guest_readable_path(path: &str) -> bool {
    // The guard runs on the nested Public router, where the matched prefix
    // has already been stripped, so paths are relative to the group.
    path == "/networks"
        || path == "/reward-wallet"
        || path.starts_with("/nodes/")
        || path == "/events"
}

async fn session_guard(
    state: AppState,
    mut request: Request,
    next: Next,
    public_group: bool,
) -> Response {
    stamp_client_ip(&state.proxy_policy, &mut request);
    if request.method() == Method::POST && request.uri().path().ends_with("/login") {
        return next.run(request).await;
    }
    let mut guest_allowed = false;
    if public_group && (request.method() == Method::GET || request.method() == Method::HEAD) {
        let path = request.uri().path().to_owned();
        if path.ends_with("/access") {
            return next.run(request).await;
        }
        if guest_readable_path(&path) {
            match state
                .db()
                .site_access_mode_cached(crate::database::AUTH_CACHE_TTL)
                .await
            {
                Ok(crate::auth::SiteAccessMode::Public) => guest_allowed = true,
                Ok(crate::auth::SiteAccessMode::Private) => {}
                Err(error) => {
                    state.note_database_error(&error);
                    return session_error_response(
                        &request,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "unavailable",
                        "server database is unavailable",
                    );
                }
            }
        }
    }
    let Some(token) = cookie_value(request.headers(), &state.auth().cookie_name) else {
        if guest_allowed {
            return next.run(request).await;
        }
        return session_error_response(
            &request,
            StatusCode::UNAUTHORIZED,
            "auth_required",
            "authentication required",
        );
    };
    let auth_result = if request.method() == Method::GET || request.method() == Method::HEAD {
        crate::auth::authenticate_token_cached(
            state.db(),
            state.auth(),
            token,
            crate::database::AUTH_CACHE_TTL,
        )
        .await
    } else {
        authenticate_token(state.db(), state.auth(), token).await
    };
    match auth_result {
        Ok(session) => {
            request
                .extensions_mut()
                .insert(AuthenticatedSession(session));
            next.run(request).await
        }
        // The session could not be checked, so nothing about it is known: this
        // is the Server's failure, not a rejection. The WebUI keeps a signed-in
        // reader signed in and retries on 503 (issue #267).
        Err(SessionError::Unavailable) => session_error_response(
            &request,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "server database is unavailable",
        ),
        Err(_) if guest_allowed => next.run(request).await,
        Err(SessionError::Invalid) => session_error_response(
            &request,
            StatusCode::UNAUTHORIZED,
            "auth_required",
            "authentication required",
        ),
        Err(SessionError::Expired) => session_error_response(
            &request,
            StatusCode::UNAUTHORIZED,
            "auth_required",
            "session expired",
        ),
        Err(SessionError::UserDisabled) => session_error_response(
            &request,
            StatusCode::UNAUTHORIZED,
            "auth_required",
            "user disabled",
        ),
    }
}

/// Owner role guard for the Admin group (design §8.4: Admin only accepts
/// Owner Sessions). Runs after the session guard, which is registered
/// outside it.
pub(crate) async fn owner_role_guard(
    Extension(principal): Extension<AuthenticatedSession>,
    request: Request,
    next: Next,
) -> Response {
    if principal.0.role == "owner" {
        next.run(request).await
    } else {
        session_error_response(
            &request,
            StatusCode::FORBIDDEN,
            "owner_required",
            "the Admin API requires an Owner session",
        )
    }
}

/// Extract a Bearer token from a single `Authorization` header. The scheme is
/// case-insensitive per RFC 7235; repeated, missing, or empty headers read as
/// `None`.
pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = crate::auth::single_header(headers, header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return None;
    }
    Some(token)
}

/// Agent group guard: until the first Owner exists, no Agent Enrollment,
/// Recovery, or reporting is allowed (design §13.3). `POST /enroll`
/// authenticates an Enrollment Token and `POST /recover` a Recovery Token
/// in their handlers; every other Agent route requires a valid Agent
/// Credential, so a one-time token can never submit reports and a Human
/// Session can never enroll, recover, or report (design §10.1, §13.3).
pub(crate) async fn agent_group_guard(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    stamp_client_ip(&state.proxy_policy, &mut request);
    let peer = request_peer_ip(&request);
    if peer.is_some_and(|ip| !ip.is_loopback())
        && request.extensions().get::<TrustedHttpsProxy>().is_none()
        && request.extensions().get::<NativeTlsTransport>().is_none()
    {
        return session_error_response(
            &request,
            StatusCode::FORBIDDEN,
            "agent_transport_insecure",
            "agent authentication requires TLS or a trusted HTTPS proxy",
        );
    }
    match state
        .db()
        .has_owner_cached(crate::database::AUTH_CACHE_TTL)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return session_error_response(
                &request,
                StatusCode::SERVICE_UNAVAILABLE,
                "setup_required",
                "server setup is incomplete; create the first owner",
            );
        }
        Err(_) => {
            return session_error_response(
                &request,
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "server database is unavailable",
            );
        }
    }

    let is_token_exchange = request.method() == Method::POST
        && (request.uri().path().ends_with("/enroll")
            || request.uri().path().ends_with("/recover"));
    if is_token_exchange {
        // The handler authenticates the one-time token and rate-limits
        // enrollment/recovery independently.
        return next.run(request).await;
    }

    let Some(token) = bearer_token(request.headers()) else {
        return session_error_response(
            &request,
            StatusCode::UNAUTHORIZED,
            "agent_auth_required",
            "an agent credential is required",
        );
    };
    match crate::enrollment::authenticate_agent_credential_cached(
        state.db(),
        &state.auth().pepper,
        token,
        crate::database::AUTH_CACHE_TTL,
    )
    .await
    {
        Ok(Some(auth)) => {
            request
                .extensions_mut()
                .insert(crate::enrollment::AgentAuthInfo {
                    agent_id: auth.agent_id,
                    credential_id: auth.credential_id,
                });
            next.run(request).await
        }
        Ok(None) => session_error_response(
            &request,
            StatusCode::UNAUTHORIZED,
            "agent_auth_required",
            "invalid agent credential",
        ),
        Err(_) => session_error_response(
            &request,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "server database is unavailable",
        ),
    }
}

fn session_error_response(
    request: &Request,
    status: StatusCode,
    code: &'static str,
    message: &'static str,
) -> Response {
    let request_id = request
        .extensions()
        .get::<RequestId>()
        .map(|id| &*id.0)
        .unwrap_or("unknown");
    (status, Json(ApiErrorBody::new(code, message, request_id))).into_response()
}

fn api_not_found_body(request_id: &str) -> (StatusCode, Json<ApiErrorBody>) {
    (
        StatusCode::NOT_FOUND,
        Json(ApiErrorBody::not_found(request_id)),
    )
}

/// JSON 404 for API namespaces; `/api/*` must never fall through to the SPA.
async fn api_not_found(Extension(request_id): Extension<RequestId>) -> impl IntoResponse {
    api_not_found_body(&request_id.0)
}

/// SPA fallback for non-`/api` paths: serve `index.html` with no-cache so the
/// browser revalidates every navigation while hashed assets stay immutable.
async fn spa_index(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    match state.web_index() {
        Some(index) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(axum::body::Body::from(index.clone()))
            .expect("static SPA response is always valid"),
        None => api_not_found_body(&request_id.0).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::header;
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tower::ServiceExt;

    use crate::auth::{create_owner, hash_password};
    use crate::database::{ServerDatabaseConfig, initialize};
    use crate::secrets::{create_pepper_file, load_pepper_file};

    use super::*;

    const INDEX_HTML: &str = "<!doctype html><title>PlatPulse</title>";

    /// Test state with a development-mode auth policy (no Secure cookie) so
    /// plain HTTP test requests behave like the e2e server.
    async fn test_state_with_files(web_files: &[(&str, &[u8])]) -> (TempDir, TempDir, AppState) {
        let db_dir = TempDir::new().unwrap();
        let database = crate::test_support::test_database_in(db_dir.path()).await;
        let web_dir = TempDir::new().unwrap();
        for (path, contents) in web_files {
            let path = web_dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        let state = AppState::new(
            database,
            Some(web_dir.path().to_path_buf()),
            test_auth(db_dir.path()),
        );
        (db_dir, web_dir, state)
    }

    #[tokio::test]
    async fn native_tls_responses_enable_hsts() {
        let (_db_dir, _web_dir, state) = test_state().await;
        let response = get(build_app_with_native_tls(state, true), "/health/live").await;
        assert_eq!(
            response.headers()[header::STRICT_TRANSPORT_SECURITY],
            HSTS_HEADER_VALUE
        );
    }

    #[test]
    fn native_tls_transport_marker_is_secure_for_agent_authentication() {
        let mut request = Request::new(Body::empty());
        request.extensions_mut().insert(NativeTlsTransport);
        assert!(request.extensions().get::<NativeTlsTransport>().is_some());
    }

    fn test_auth(dir: &Path) -> AuthConfig {
        let pepper_path = dir.join("server-pepper");
        create_pepper_file(&pepper_path).unwrap();
        AuthConfig::development(
            load_pepper_file(&pepper_path).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        )
    }

    /// Create the first owner directly through the identity seam.
    async fn seed_owner(state: &AppState) {
        let hash = hash_password(b"correct horse battery").unwrap();
        create_owner(state.db(), "admin", &hash).await.unwrap();
    }

    async fn test_state() -> (TempDir, TempDir, AppState) {
        test_state_with_files(&[]).await
    }

    #[tokio::test]
    async fn metrics_surface_is_prometheus_only_and_isolated_from_browser_routes() {
        let (_db_dir, _web_dir, state) = test_state().await;
        state
            .metrics()
            .observe_http_response("/api/admin/v1/nodes/private-node", 200);
        let app = crate::metrics::build_app(&state, false);
        let response = get(app.clone(), "/metrics").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; version=0.0.4; charset=utf-8"
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("# TYPE platpulse_http_requests_total counter"));
        assert!(!body.contains("private-node"));

        for uri in ["/api/anything", "/health/live", "/", "/metrics/extra"] {
            assert_eq!(
                get(app.clone(), uri).await.status(),
                StatusCode::NOT_FOUND,
                "{uri}"
            );
        }

        let proxy_only = crate::metrics::build_app(&state, true);
        assert_eq!(
            get(proxy_only, "/metrics").await.status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn metrics_readiness_tracks_critical_worker_transition() {
        let (_db_dir, _web_dir, state) = test_state().await;
        state.runtime.fail_critical_worker();
        let response = get(crate::metrics::build_app(&state, false), "/metrics").await;
        let body = String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("platpulse_readiness{component=\"critical_workers\"} 0"));

        state.runtime.recover_critical_worker();
        let response = get(crate::metrics::build_app(&state, false), "/metrics").await;
        let body = String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("platpulse_readiness{component=\"critical_workers\"} 1"));
    }

    async fn get(app: Router, uri: &str) -> axum::response::Response {
        app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn json(response: axum::response::Response) -> (StatusCode, Value) {
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value = serde_json::from_slice(&body).unwrap();
        (status, value)
    }

    fn component<'a>(value: &'a Value, name: &str) -> &'a Value {
        value["components"]
            .as_array()
            .unwrap()
            .iter()
            .find(|component| component["name"] == name)
            .unwrap()
    }

    const LOGIN_BODY: &str = r#"{"username":"admin","password":"correct horse battery"}"#;

    fn login_request() -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/api/public/v1/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .body(Body::from(LOGIN_BODY))
            .unwrap()
    }

    async fn login_cookie(app: Router) -> String {
        let response = app.oneshot(login_request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn every_response_carries_the_content_security_policy() {
        let (_, _, state) = test_state().await;
        for uri in ["/health/live", "/api/public/v1/login", "/"] {
            let response = get(build_app(state.clone()), uri).await;
            let policy = response
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .expect("CSP header must be present")
                .to_str()
                .unwrap();
            assert!(policy.contains("script-src 'self'"), "{uri}: {policy}");
            assert!(
                !policy.contains("unsafe-inline")
                    || policy.contains("style-src 'self' 'unsafe-inline'"),
                "{uri}: inline script must never be allowed"
            );
        }
    }

    #[tokio::test]
    async fn live_reports_ok_without_internal_information() {
        let (_, _, state) = test_state().await;
        let response = get(build_app(state), "/health/live").await;

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["status"], "ok");

        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains(env!("CARGO_PKG_VERSION")), "version leaked");
        assert!(!text.contains("server.db"), "db path leaked");
    }

    #[tokio::test]
    async fn shutdown_marks_readiness_false_and_rejects_new_ingestion() {
        let (_, _, state) = test_state_with_files(&[
            ("index.html", INDEX_HTML.as_bytes()),
            ("assets/index-abc123.js", b"// app"),
        ])
        .await;
        seed_owner(&state).await;
        state.begin_shutdown();
        let (status, value) = json(get(build_app(state.clone()), "/health/ready").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(component(&value, "shutdown")["reason"], "shutting_down");
        assert!(state.ingestion_guard().is_none());
    }

    /// The drain returns as soon as the last in-flight ingestion finishes,
    /// rather than sitting out its deadline and reporting `drained=false` for
    /// a Server that had nothing left in flight.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_drain_returns_when_the_last_ingestion_finishes() {
        let runtime = std::sync::Arc::new(ServerRuntime::new());
        assert!(runtime.begin_ingestion());
        let finisher = runtime.clone();
        let finished = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            finisher.finish_ingestion();
        });
        let started = tokio::time::Instant::now();
        assert!(
            runtime
                .wait_for_ingestion(started + std::time::Duration::from_secs(10))
                .await
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        finished.await.unwrap();
        assert!(
            runtime
                .wait_for_ingestion(tokio::time::Instant::now())
                .await,
            "nothing in flight is drained at once, even past the deadline"
        );
    }

    /// A background pass waiting for the single SQLite write connection has
    /// not entered its critical section yet; shutdown must not wait for it.
    /// Taking the ingestion guard before the transaction made a retention
    /// sweep stretch the drain past its deadline.
    #[cfg_attr(
        storage_postgres,
        ignore = "a single write connection blocking the pass is SQLite-specific"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sweep_waiting_for_the_write_connection_does_not_hold_the_drain() {
        let (_, _, state) = test_state().await;
        let blocker = crate::database::begin(state.db().pool()).await.unwrap();
        let sweep_state = state.clone();
        let sweep = tokio::spawn(async move { crate::alerts::sweep(&sweep_state).await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        state.begin_shutdown();
        let started = tokio::time::Instant::now();
        assert!(
            state
                .wait_for_ingestion(started + std::time::Duration::from_secs(10))
                .await,
            "a pass waiting for the write connection must not be counted as in flight"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));

        drop(blocker);
        assert_eq!(sweep.await.unwrap().unwrap(), 0);
    }

    /// The notification pass uses the same guard-after-transaction ordering;
    /// this is its regression case.
    #[cfg_attr(
        storage_postgres,
        ignore = "a single write connection blocking the pass is SQLite-specific"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_notification_pass_waiting_for_the_write_connection_does_not_hold_the_drain() {
        let (_, _, state) = test_state().await;
        let blocker = crate::database::begin(state.db().pool()).await.unwrap();
        let pass_state = state.clone();
        let provider = crate::notifications::DevNullProvider;
        let pass = tokio::spawn(async move {
            crate::notifications::process_due_deliveries(&pass_state, &provider).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        state.begin_shutdown();
        let started = tokio::time::Instant::now();
        assert!(
            state
                .wait_for_ingestion(started + std::time::Duration::from_secs(10))
                .await,
            "a pass waiting for the write connection must not be counted as in flight"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));

        drop(blocker);
        assert_eq!(pass.await.unwrap().unwrap(), 0);
    }

    #[tokio::test]
    async fn ready_reports_setup_required_without_owner() {
        let (_, _, state) = test_state_with_files(&[
            ("index.html", INDEX_HTML.as_bytes()),
            ("assets/index-abc123.js", b"// app"),
        ])
        .await;

        let (status, value) = json(get(build_app(state), "/health/ready").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(value["status"], "not_ready");
        assert_eq!(component(&value, "owner")["status"], "not_ready");
        assert_eq!(component(&value, "owner")["reason"], "setup_required");
    }

    #[tokio::test]
    async fn ready_reports_ready_with_owner_and_web_assets() {
        let (_, web_dir, state) = test_state_with_files(&[
            ("index.html", INDEX_HTML.as_bytes()),
            ("assets/index-abc123.js", b"// app"),
        ])
        .await;
        let _ = web_dir;
        seed_owner(&state).await;
        state.runtime.recover_critical_worker();
        // ADR 0013: the storage component is named for the backend in use.
        let storage = state.db().storage_backend().to_owned();

        let (status, value) = json(get(build_app(state), "/health/ready").await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["status"], "ready");
        assert_eq!(component(&value, storage.as_str())["status"], "ready");
        assert_eq!(component(&value, "owner")["status"], "ready");
        assert_eq!(component(&value, "web_assets")["status"], "ready");
    }

    #[cfg_attr(
        storage_postgres,
        ignore = "it corrupts the SQLite file through PRAGMA writable_schema"
    )]
    #[tokio::test]
    async fn ready_detects_runtime_database_corruption() {
        if !crate::test_support::skip_unless_sqlite(
            "it corrupts the SQLite file through PRAGMA writable_schema",
        ) {
            return;
        }
        let (_db_dir, _web_dir, state) = test_state_with_files(&[
            ("index.html", INDEX_HTML.as_bytes()),
            ("assets/index-abc123.js", b"// app"),
        ])
        .await;
        seed_owner(&state).await;
        state.runtime.recover_critical_worker();
        assert_eq!(
            get(build_app(state.clone()), "/health/ready")
                .await
                .status(),
            StatusCode::OK
        );
        // Corrupt a real page so a plain query returns SQLITE_CORRUPT. No
        // production database files or runtime health flags are touched.
        sqlx::raw_sql(
            "CREATE TABLE integrity_broken_page (value INTEGER);
             PRAGMA writable_schema=ON;
             UPDATE sqlite_schema SET rootpage=2147483647
                 WHERE name='integrity_broken_page';
             PRAGMA writable_schema=RESET;",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        let error = sqlx::query_scalar::<_, String>("PRAGMA integrity_check(1)")
            .fetch_one(state.db().pool())
            .await
            .unwrap_err();
        assert!(crate::database::is_corruption_error(&error));
        // The observed error is the only producer of the runtime latch; there
        // is no periodic scan (ADR 0008, issue #194).
        state.note_database_error(&error);
        let (status, value) = json(get(build_app(state.clone()), "/health/ready").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{value}");
        assert_eq!(component(&value, "corruption")["status"], "not_ready");
        assert_eq!(
            component(&value, "corruption")["reason"],
            "integrity_check_failed"
        );
        assert_eq!(
            get(build_app(state.clone()), "/health/live").await.status(),
            StatusCode::OK
        );
        // Later successful queries must not silently clear confirmed corruption.
        let _ = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(state.db().pool())
            .await;
        let (status, value) = json(get(build_app(state.clone()), "/health/ready").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            component(&value, "corruption")["reason"],
            "integrity_check_failed"
        );
        let response = get(crate::metrics::build_app(&state, false), "/metrics").await;
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("platpulse_readiness{component=\"corruption\"} 0"));
        assert!(body.contains("platpulse_readiness{component=\"sqlite\"} 0"));
    }

    #[tokio::test]
    async fn ready_reports_critical_worker_stale_and_recovers() {
        let (_, web_dir, state) = test_state_with_files(&[
            ("index.html", INDEX_HTML.as_bytes()),
            ("assets/index-abc123.js", b"// app"),
        ])
        .await;
        let _ = web_dir;
        seed_owner(&state).await;
        state.set_critical_worker_heartbeat_for_test(0, 1);
        state.runtime.fail_critical_worker();
        let (status, value) = json(get(build_app(state.clone()), "/health/ready").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            component(&value, "critical_workers")["reason"],
            "worker_unhealthy"
        );

        state.runtime.recover_critical_worker();
        let (status, value) = json(get(build_app(state), "/health/ready").await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(component(&value, "critical_workers")["status"], "ready");
    }

    #[tokio::test]
    async fn critical_worker_heartbeat_age_reports_stalest_worker() {
        let (_, _, state) = test_state().await;
        assert_eq!(state.critical_worker_heartbeat_age_seconds(), None);

        let now = now_millis();
        state.set_critical_worker_heartbeat_for_test(0, now.saturating_sub(125_000));
        state.set_critical_worker_heartbeat_for_test(1, now);
        state.set_critical_worker_heartbeat_for_test(2, now);

        let age = state
            .critical_worker_heartbeat_age_seconds()
            .expect("heartbeat age should be present");
        assert!(
            age >= 120,
            "stalest critical worker age must not be masked by fresher workers: {age}"
        );
    }

    #[tokio::test]
    async fn ready_reports_web_assets_missing_for_an_incomplete_build() {
        let (_, _, state) = test_state_with_files(&[("index.html", INDEX_HTML.as_bytes())]).await;
        seed_owner(&state).await;

        let (status, value) = json(get(build_app(state), "/health/ready").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            component(&value, "web_assets")["reason"],
            "web_assets_missing",
            "index.html without the hashed assets/ directory must not be ready"
        );
    }

    #[tokio::test]
    async fn ready_reports_web_assets_missing_without_assets() {
        let db_dir = TempDir::new().unwrap();
        let database = crate::test_support::test_database_in(db_dir.path()).await;
        let state = AppState::new(database, None, test_auth(db_dir.path()));
        seed_owner(&state).await;
        let storage = state.db().storage_backend().to_owned();

        let (status, value) = json(get(build_app(state), "/health/ready").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(value["status"], "not_ready");
        assert_eq!(component(&value, storage.as_str())["status"], "ready");
        let web = component(&value, "web_assets");
        assert_eq!(web["status"], "not_ready");
        assert_eq!(web["reason"], "web_assets_missing");

        let body = serde_json::to_string(&value).unwrap();
        assert!(!body.contains("server.db"), "db path leaked");
        assert!(!body.contains("tmp"), "filesystem path leaked");
    }

    #[test]
    fn proxy_forwarding_requires_matching_peer_and_https_scheme() {
        let policy = ProxyTrustPolicy {
            trusted_proxy_cidrs: vec!["10.0.0.0/8".parse().unwrap()],
            trusted_proxy_scheme: Some("https".to_owned()),
        };
        assert!(peer_is_trusted(&policy, Some("10.1.2.3".parse().unwrap())));
        assert!(!peer_is_trusted(
            &policy,
            Some("192.0.2.1".parse().unwrap())
        ));
        assert!(!peer_is_trusted(
            &ProxyTrustPolicy {
                trusted_proxy_cidrs: policy.trusted_proxy_cidrs.clone(),
                trusted_proxy_scheme: Some("http".to_owned()),
            },
            Some("10.1.2.3".parse().unwrap())
        ));

        let mut headers = HeaderMap::new();
        headers.insert(
            "forwarded",
            HeaderValue::from_static("for=10.1.2.3;proto=https"),
        );
        assert_eq!(forwarded_proto(&headers), Some(Ok("https")));
        headers.insert("forwarded", HeaderValue::from_static("proto=http"));
        assert_eq!(forwarded_proto(&headers), Some(Ok("http")));
        assert!(matches!(
            evaluate_proxy_request(&policy, Some("192.0.2.1".parse().unwrap()), &headers,),
            Err(ProxyTrustError::UntrustedHeaders)
        ));
        headers.insert("forwarded", HeaderValue::from_static("proto=https"));
        assert!(matches!(
            evaluate_proxy_request(&policy, Some("10.1.2.3".parse().unwrap()), &headers),
            Ok(true)
        ));
        headers.insert("forwarded", HeaderValue::from_static("proto=http"));
        assert!(matches!(
            evaluate_proxy_request(&policy, Some("10.1.2.3".parse().unwrap()), &headers),
            Err(ProxyTrustError::HttpsRequired)
        ));
    }

    #[test]
    fn forwarded_proto_rejects_conflicting_chain_values() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "forwarded",
            HeaderValue::from_static("proto=https, proto=http"),
        );
        assert_eq!(forwarded_proto(&headers), Some(Err(())));
        headers.clear();
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https,http"));
        assert_eq!(forwarded_proto(&headers), Some(Err(())));

        // Conflicting duplicate header lines (not just comma-joined values)
        // must also be rejected.
        headers.clear();
        headers.append("forwarded", HeaderValue::from_static("proto=https"));
        headers.append("forwarded", HeaderValue::from_static("proto=http"));
        assert_eq!(forwarded_proto(&headers), Some(Err(())));

        headers.clear();
        headers.append("x-forwarded-proto", HeaderValue::from_static("https"));
        headers.append("x-forwarded-proto", HeaderValue::from_static("http"));
        assert_eq!(forwarded_proto(&headers), Some(Err(())));
    }

    #[test]
    fn non_loopback_plaintext_is_refused_when_trusted_proxy_cidrs_are_configured() {
        let policy = ProxyTrustPolicy {
            trusted_proxy_cidrs: vec!["10.0.0.0/8".parse().unwrap()],
            trusted_proxy_scheme: Some("https".to_owned()),
        };
        let empty_headers = HeaderMap::new();
        // Direct non-loopback plaintext without proxy headers is rejected.
        assert!(matches!(
            evaluate_proxy_request_with_transport(
                &policy,
                Some("192.0.2.50".parse().unwrap()),
                &empty_headers,
                false,
            ),
            Err(ProxyTrustError::UntrustedHeaders)
        ));
        // Direct request from proxy CIDR without forwarded HTTPS assertion is rejected.
        assert!(matches!(
            evaluate_proxy_request_with_transport(
                &policy,
                Some("10.1.2.3".parse().unwrap()),
                &empty_headers,
                false,
            ),
            Err(ProxyTrustError::HttpsRequired)
        ));
        // Native TLS direct connection and loopback remain allowed.
        assert_eq!(
            evaluate_proxy_request_with_transport(
                &policy,
                Some("192.0.2.50".parse().unwrap()),
                &empty_headers,
                true,
            ),
            Ok(false)
        );
        assert_eq!(
            evaluate_proxy_request_with_transport(
                &policy,
                Some("127.0.0.1".parse().unwrap()),
                &empty_headers,
                false,
            ),
            Ok(false)
        );
    }

    #[tokio::test]
    async fn trusted_proxy_isolates_client_ip_rate_limits_and_blocks_spoofed_headers() {
        let (db_dir, _, _) = test_state().await;
        let database = crate::test_support::test_database_in(db_dir.path()).await;
        let auth = AuthConfig::development(
            load_pepper_file(&db_dir.path().join("server-pepper")).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        );
        let state = AppState::new_with_proxy_policy(
            database,
            None,
            auth,
            vec!["10.0.0.0/8".parse().unwrap()],
            Some("https".to_owned()),
            crate::config::NotificationChannels::default(),
        );
        seed_owner(&state).await;
        let app = build_app(state);

        // Client A behind the trusted proxy fails 5 times for `admin`.
        for _ in 0..LOGIN_MAX_ATTEMPTS {
            let mut request = Request::builder()
                .method("POST")
                .uri("/api/public/v1/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "http://127.0.0.1:8080")
                .header("x-forwarded-proto", "https")
                .header("x-forwarded-for", "198.51.100.10, 10.2.0.5")
                .body(Body::from(
                    r#"{"username":"admin","password":"wrong password"}"#,
                ))
                .unwrap();
            request.extensions_mut().insert(ConnectInfo(
                "10.1.2.3:44321".parse::<std::net::SocketAddr>().unwrap(),
            ));
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
        }

        // Client A is now blocked even with the right password.
        let mut blocked = login_request();
        blocked.headers_mut().insert(
            header::HeaderName::from_static("x-forwarded-proto"),
            HeaderValue::from_static("https"),
        );
        blocked.headers_mut().insert(
            header::HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static("198.51.100.10, 10.2.0.5"),
        );
        blocked.extensions_mut().insert(ConnectInfo(
            "10.1.2.3:44322".parse::<std::net::SocketAddr>().unwrap(),
        ));
        assert_eq!(
            app.clone().oneshot(blocked).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );

        // Client B behind the same trusted proxy can still log in cleanly.
        let mut client_b = login_request();
        client_b.headers_mut().insert(
            header::HeaderName::from_static("x-forwarded-proto"),
            HeaderValue::from_static("https"),
        );
        client_b.headers_mut().insert(
            header::HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static("203.0.113.99, 10.2.0.5"),
        );
        client_b.extensions_mut().insert(ConnectInfo(
            "10.1.2.3:44323".parse::<std::net::SocketAddr>().unwrap(),
        ));
        assert_eq!(
            app.clone().oneshot(client_b).await.unwrap().status(),
            StatusCode::OK
        );

        // Untrusted non-loopback peer sending spoofed headers is rejected.
        let mut spoofed = login_request();
        spoofed.headers_mut().insert(
            header::HeaderName::from_static("x-forwarded-proto"),
            HeaderValue::from_static("https"),
        );
        spoofed.headers_mut().insert(
            header::HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static("203.0.113.50"),
        );
        spoofed.extensions_mut().insert(ConnectInfo(
            "192.0.2.77:44324".parse::<std::net::SocketAddr>().unwrap(),
        ));
        assert_eq!(
            app.oneshot(spoofed).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn api_responses_carry_cache_control_no_store_while_assets_keep_cache_policy() {
        let (_, _, state) = test_state_with_files(&[
            ("index.html", INDEX_HTML.as_bytes()),
            ("assets/app-123.js", b"// asset"),
        ])
        .await;
        seed_owner(&state).await;
        let app = build_app(state);

        let login = app.clone().oneshot(login_request()).await.unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        assert_eq!(login.headers()[header::CACHE_CONTROL], "no-store");
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();

        // Admin authenticated response and unauthenticated rejection both carry no-store.
        let admin_unauth = get(app.clone(), "/api/admin/v1/overview").await;
        assert_eq!(admin_unauth.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(admin_unauth.headers()[header::CACHE_CONTROL], "no-store");

        let admin_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/v1/overview")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(admin_ok.status(), StatusCode::OK);
        assert_eq!(admin_ok.headers()[header::CACHE_CONTROL], "no-store");

        // Private/Public API routes also carry no-store.
        let public_access = get(app.clone(), "/api/public/v1/access").await;
        assert_eq!(public_access.status(), StatusCode::OK);
        assert_eq!(public_access.headers()[header::CACHE_CONTROL], "no-store");

        let public_networks = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/public/v1/networks")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(public_networks.status(), StatusCode::OK);
        assert_eq!(public_networks.headers()[header::CACHE_CONTROL], "no-store");

        // Static assets and SPA fallback retain their own cache policies.
        let asset = get(app.clone(), "/assets/app-123.js").await;
        assert_eq!(
            asset.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        let spa = get(app, "/").await;
        assert_eq!(spa.headers()[header::CACHE_CONTROL], "no-cache");
    }

    #[tokio::test]
    async fn admin_json_mutations_check_mutation_guard_before_parsing_body() {
        let (_, _, state) = test_state().await;
        seed_owner(&state).await;
        let app = build_app(state);

        let login = app.clone().oneshot(login_request()).await.unwrap();
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let (_, login_body) = json(login).await;
        let csrf = login_body["csrfToken"].as_str().unwrap().to_owned();

        let routes = [
            (axum::http::Method::PUT, "/api/admin/v1/geo/provider"),
            (
                axum::http::Method::POST,
                "/api/admin/v1/history-window/impact",
            ),
            (axum::http::Method::PUT, "/api/admin/v1/history-window"),
            (axum::http::Method::POST, "/api/admin/v1/retention/impact"),
            (
                axum::http::Method::PUT,
                "/api/admin/v1/retention/policies/raw_block_summary",
            ),
            (axum::http::Method::POST, "/api/admin/v1/retention/preview"),
            (axum::http::Method::POST, "/api/admin/v1/retention/run"),
            (axum::http::Method::POST, "/api/admin/v1/restore/validate"),
            (axum::http::Method::POST, "/api/admin/v1/restore"),
        ];

        for (method, path) in routes {
            // Missing CSRF/Origin with invalid JSON must return 403 csrf_validation_failed,
            // never 400/415/422 from an early Json extractor.
            let missing_guard = Request::builder()
                .method(method.clone())
                .uri(path)
                .header(header::COOKIE, &cookie)
                .body(Body::from("{not-json"))
                .unwrap();
            let (status, body) = json(app.clone().oneshot(missing_guard).await.unwrap()).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{method} {path} leaked body parse before mutation_guard: {body}"
            );
            assert_eq!(body["error"]["code"], "csrf_validation_failed");

            // With valid mutation guard headers, malformed JSON returns 400 invalid_json.
            let valid_guard = Request::builder()
                .method(method.clone())
                .uri(path)
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-csrf-token", &csrf)
                .body(Body::from("{not-json"))
                .unwrap();
            let (status, body) = json(app.clone().oneshot(valid_guard).await.unwrap()).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{method} {path} should return 400 on malformed JSON: {body}"
            );
            assert_eq!(body["error"]["code"], "invalid_json");
        }
    }
    #[tokio::test]
    async fn ready_reports_web_assets_missing_when_index_html_is_absent() {
        let (_, _, state) = test_state_with_files(&[("assets/app-123.js", b"// asset")]).await;
        seed_owner(&state).await;

        let (status, value) = json(get(build_app(state), "/health/ready").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(component(&value, "web_assets")["status"], "not_ready");
        assert_eq!(
            component(&value, "web_assets")["reason"],
            "web_assets_missing"
        );
    }

    #[tokio::test]
    async fn api_groups_have_independent_middleware_and_json_not_found() {
        for (group, uri) in [
            ("public", "/api/public/v1/missing"),
            ("admin", "/api/admin/v1/missing"),
            ("agent", "/api/agent/v1/missing"),
        ] {
            let (_, _, state) = test_state().await;
            let app = build_app(state.clone());

            if group == "agent" {
                // Without an owner the agent group refuses everything.
                let (status, body) = json(get(app, uri).await).await;
                assert_eq!(
                    status,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{uri} without owner"
                );
                assert_eq!(body["error"]["code"], "setup_required");
                continue;
            }

            // Public/Admin 404s require a session (Guest disabled).
            let response = get(app.clone(), uri).await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{uri} without session"
            );

            seed_owner(&state).await;
            let cookie = login_cookie(app.clone()).await;
            let request = Request::builder()
                .uri(uri)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap();
            let response = app.oneshot(request).await.unwrap();

            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(
                response.headers()[ROUTE_GROUP_HEADER],
                group,
                "group middleware did not run for {uri}"
            );
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/json",
                "{uri} must answer JSON, not SPA HTML"
            );
            assert!(
                response.headers().contains_key(&X_REQUEST_ID),
                "{uri} must carry x-request-id"
            );

            let (_, body) = json(response).await;
            assert_eq!(body["error"]["code"], "not_found", "{uri}");
            assert_eq!(body["error"]["fields"], serde_json::json!([]), "{uri}");
            assert!(
                body["error"]["requestId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty()),
                "{uri} must carry a request id in the error envelope"
            );
        }
    }

    #[tokio::test]
    async fn unmatched_api_paths_never_fall_through_to_the_spa() {
        for uri in ["/api", "/api/unknown", "/api/unknown/v1/x"] {
            let (_, _, state) =
                test_state_with_files(&[("index.html", INDEX_HTML.as_bytes())]).await;

            let response = get(build_app(state), uri).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/json",
                "{uri} must answer JSON, not SPA HTML"
            );
        }
    }

    #[tokio::test]
    async fn spa_fallback_serves_index_with_no_cache() {
        for uri in ["/", "/admin", "/some/spa/route"] {
            let (_, _, state) =
                test_state_with_files(&[("index.html", INDEX_HTML.as_bytes())]).await;

            let response = get(build_app(state), uri).await;
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "text/html; charset=utf-8"
            );
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "no-cache",
                "index.html must be revalidated, not cached"
            );
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(&body[..], INDEX_HTML.as_bytes());
        }
    }

    #[tokio::test]
    async fn metrics_paths_never_fall_through_to_the_spa() {
        for uri in ["/metrics", "/metrics/extra"] {
            let (_, _, state) =
                test_state_with_files(&[("index.html", INDEX_HTML.as_bytes())]).await;

            let response = get(build_app(state), uri).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/json",
                "{uri} must answer JSON, not SPA HTML"
            );
        }
    }

    #[tokio::test]
    async fn hashed_assets_are_served_with_immutable_cache() {
        let (_, web_dir, state) = test_state_with_files(&[
            ("index.html", INDEX_HTML.as_bytes()),
            ("assets/index-abc123.js", b"// app"),
        ])
        .await;
        let _ = web_dir;

        let response = get(build_app(state), "/assets/index-abc123.js").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"// app");
    }

    #[tokio::test]
    async fn compression_layer_compresses_json_and_leaves_sse_uncompressed() {
        let large_js = "// ".to_owned() + &"a".repeat(2048);
        let (_, _web_dir, state) = test_state_with_files(&[
            ("index.html", INDEX_HTML.as_bytes()),
            ("assets/large-abc123.js", large_js.as_bytes()),
        ])
        .await;
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(state.db().pool())
        .await
        .unwrap();

        let app = build_app(state);
        // Large static JS is gzip-compressed when requested.
        let request = Request::builder()
            .uri("/assets/large-abc123.js")
            .header(header::ACCEPT_ENCODING, "gzip")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        let compressed = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(
            compressed.len() < large_js.len(),
            "gzip payload ({}) must be smaller than raw ({})",
            compressed.len(),
            large_js.len()
        );

        // SSE event stream must never be compressed or buffered.
        let sse_request = Request::builder()
            .uri("/api/public/v1/events")
            .header(header::ACCEPT, "text/event-stream")
            .header(header::ACCEPT_ENCODING, "gzip, br")
            .body(axum::body::Body::empty())
            .unwrap();
        let sse_response = app.oneshot(sse_request).await.unwrap();
        assert_eq!(sse_response.status(), StatusCode::OK);
        assert!(
            sse_response
                .headers()
                .get(header::CONTENT_ENCODING)
                .is_none(),
            "SSE responses must not set content-encoding"
        );
    }

    #[tokio::test]
    async fn missing_assets_and_spa_without_web_assets_answer_json_404() {
        let (_, _, state) = test_state_with_files(&[("index.html", INDEX_HTML.as_bytes())]).await;
        assert_eq!(
            get(build_app(state.clone()), "/assets/missing.js")
                .await
                .status(),
            StatusCode::NOT_FOUND
        );

        let db_dir = TempDir::new().unwrap();
        let database = initialize(ServerDatabaseConfig::new(db_dir.path().join("x.db")))
            .await
            .unwrap();
        let state = AppState::new(database, None, test_auth(db_dir.path()));
        let response = get(build_app(state), "/").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    }

    #[tokio::test]
    async fn openapi_spec_has_health_paths_and_distinct_route_group_tags() {
        let spec: Value = serde_json::from_str(&crate::openapi::spec_json()).unwrap();

        for path in ["/health/live", "/health/ready"] {
            assert!(
                spec["paths"].get(path).is_some(),
                "path {path} missing from OpenAPI spec"
            );
        }
        assert_eq!(
            spec["paths"]["/health/live"]["get"]["tags"],
            serde_json::json!(["system"])
        );

        let tags: Vec<&str> = spec["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tag| tag["name"].as_str().unwrap())
            .collect();
        for expected in ["system", "public", "admin", "agent"] {
            assert!(tags.contains(&expected), "tag {expected} missing");
        }
        assert_eq!(tags.len(), 4, "route group tags must stay distinct");

        let peer_schema = &spec["components"]["schemas"]["PeerDiagnostic"];
        assert!(
            peer_schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|field| field == "freshness")
        );
        assert!(peer_schema["properties"].get("peers").is_some());
        let peer_entry = &spec["components"]["schemas"]["PeerDiagnosticEntry"];
        assert!(peer_entry["properties"].get("remote_ip").is_none());
        assert!(peer_entry["properties"].get("protocols").is_none());
    }

    #[tokio::test]
    async fn login_requires_the_configured_origin() {
        let (_, _, state) = test_state().await;
        seed_owner(&state).await;
        let request = Request::builder()
            .method("POST")
            .uri("/api/public/v1/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "https://evil.example.com")
            .body(Body::from(LOGIN_BODY))
            .unwrap();

        let (status, body) = json(build_app(state).oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "origin_validation_failed");
    }

    #[tokio::test]
    async fn malformed_login_uses_the_stable_error_envelope_after_origin_validation() {
        let (_, _, state) = test_state().await;
        seed_owner(&state).await;
        for (origin, expected_status, expected_code) in [
            (
                "http://127.0.0.1:8080",
                StatusCode::BAD_REQUEST,
                "invalid_json",
            ),
            (
                "https://evil.example.com",
                StatusCode::FORBIDDEN,
                "origin_validation_failed",
            ),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/public/v1/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, origin)
                .body(Body::from("{not-json"))
                .unwrap();
            let (status, body) =
                json(build_app(state.clone()).oneshot(request).await.unwrap()).await;
            assert_eq!(status, expected_status);
            assert_eq!(body["error"]["code"], expected_code);
            if expected_code == "invalid_json" {
                assert_eq!(body["error"]["message"], "request body is invalid");
            }
        }
    }

    #[tokio::test]
    async fn login_is_refused_until_an_owner_exists() {
        let (_, _, state) = test_state().await;
        let (status, body) = json(build_app(state).oneshot(login_request()).await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "setup_required");
    }

    #[tokio::test]
    async fn login_sets_the_production_cookie_and_returns_a_session() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        let response = app.oneshot(login_request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let set_cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        // Development test policy: separate cookie name, no Secure.
        assert!(
            set_cookie.starts_with("platpulse_dev_session="),
            "dev cookie: {set_cookie}"
        );
        assert!(!set_cookie.contains("Secure"));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Lax"));
        assert!(set_cookie.contains("Path=/"));

        let (_, body) = json(response).await;
        assert_eq!(body["session"]["username"], "admin");
        assert_eq!(body["session"]["role"], "owner");
        assert!(!body["csrfToken"].as_str().unwrap().is_empty());
        assert!(
            body["session"]["createdAt"]
                .as_str()
                .unwrap()
                .ends_with('Z')
        );
    }

    #[tokio::test]
    async fn production_policy_emits_host_secure_cookie() {
        let (db_dir, _, _) = test_state().await;
        let database = crate::test_support::test_database_in(db_dir.path()).await;
        let state = AppState::new(
            database,
            None,
            AuthConfig::production(
                load_pepper_file(&db_dir.path().join("server-pepper")).unwrap(),
                "http://127.0.0.1:8080".to_owned(),
            ),
        );
        let app = build_app(state.clone());
        seed_owner(&state).await;

        let response = app.oneshot(login_request()).await.unwrap();
        let set_cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(
            set_cookie.starts_with("__Host-platpulse_session="),
            "production cookie: {set_cookie}"
        );
        assert!(set_cookie.contains("Secure"));
        assert!(!set_cookie.contains("Domain="));
    }

    #[tokio::test]
    async fn login_rate_limit_is_independent_and_blocks_after_failures() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        for _ in 0..LOGIN_MAX_ATTEMPTS {
            let request = Request::builder()
                .method("POST")
                .uri("/api/public/v1/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "http://127.0.0.1:8080")
                .body(Body::from(
                    r#"{"username":"admin","password":"wrong password"}"#,
                ))
                .unwrap();
            let status = app.clone().oneshot(request).await.unwrap().status();
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        // The sixth attempt is blocked even with the correct password.
        let response = app.clone().oneshot(login_request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let (_, body) = json(response).await;
        assert_eq!(body["error"]["code"], "login_rate_limited");
    }

    #[tokio::test]
    async fn login_ip_limiter_blocks_across_random_usernames_and_throttles_audit_writes() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        // 1. Repeated failures for the same (IP, username) write at most one
        // login_failed audit row within the throttle window.
        for _ in 0..4 {
            let request = Request::builder()
                .method("POST")
                .uri("/api/public/v1/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "http://127.0.0.1:8080")
                .body(Body::from(
                    r#"{"username":"repeat-user","password":"wrong password"}"#,
                ))
                .unwrap();
            let status = app.clone().oneshot(request).await.unwrap().status();
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let repeat_audit_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE event_kind = 'login_failed'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(
            repeat_audit_count, 1,
            "same-(IP, username) failures must write at most one login_failed audit row"
        );

        // 2. Remaining distinct random usernames from the same client IP exhaust
        // the per-IP limit even though no single username hits 5 failures.
        let remaining_ip_attempts = crate::auth::LOGIN_IP_MAX_ATTEMPTS - 4;
        for index in 0..remaining_ip_attempts {
            let body = format!(r#"{{"username":"random-{index}","password":"wrong password"}}"#);
            let request = Request::builder()
                .method("POST")
                .uri("/api/public/v1/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "http://127.0.0.1:8080")
                .body(Body::from(body))
                .unwrap();
            let status = app.clone().oneshot(request).await.unwrap().status();
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }

        // Subsequent login for the real owner from the same IP is rate limited
        // (even if an untrusted caller spoofs X-Forwarded-For).
        let blocked = Request::builder()
            .method("POST")
            .uri("/api/public/v1/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .header(
                header::HeaderName::from_static("x-forwarded-for"),
                "198.51.100.77",
            )
            .body(Body::from(
                r#"{"username":"admin","password":"correct horse battery"}"#,
            ))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(blocked).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );

        let total_audit_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE event_kind = 'login_failed'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(
            total_audit_count,
            1 + remaining_ip_attempts as i64,
            "audit rows must reflect throttled repeat-user + unique random attempts only"
        );
    }

    #[tokio::test]
    async fn session_endpoint_requires_a_valid_cookie() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        // No cookie.
        let (status, body) = json(get(app.clone(), "/api/public/v1/session").await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "auth_required");

        // Login, then use the cookie.
        let response = app.clone().oneshot(login_request()).await.unwrap();
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let request = Request::builder()
            .uri("/api/public/v1/session")
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let (status, body) = json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["session"]["username"], "admin");
        assert!(!body["csrfToken"].as_str().unwrap().is_empty());
    }

    /// Issue #267: a database that cannot answer the Session query is the
    /// Server's failure, not the reader's. The guard answers 503 so the WebUI
    /// keeps the reader signed in and retries; a 401 would read as "signed out".
    #[tokio::test]
    async fn session_lookup_failure_answers_unavailable_instead_of_logging_out() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        let response = app.clone().oneshot(login_request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();

        // The Session stays valid; only the database becomes unreadable.
        state.db().pool().close().await;

        let request = Request::builder()
            .uri("/api/public/v1/session")
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["error"]["code"], "unavailable");
        assert_eq!(body["error"]["message"], "server database is unavailable");
    }

    #[tokio::test]
    async fn login_rotates_the_session_id() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        let first = app.clone().oneshot(login_request()).await.unwrap();
        let first_cookie = first.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();

        // Log in again presenting the old cookie: the old session is
        // revoked and a new cookie is issued.
        let request = Request::builder()
            .method("POST")
            .uri("/api/public/v1/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .header(header::COOKIE, &first_cookie)
            .body(Body::from(LOGIN_BODY))
            .unwrap();
        let second = app.clone().oneshot(request).await.unwrap();
        assert_eq!(second.status(), StatusCode::OK);
        let second_cookie = second.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        assert_ne!(first_cookie, second_cookie);

        let stale = Request::builder()
            .uri("/api/public/v1/session")
            .header(header::COOKIE, &first_cookie)
            .body(Body::empty())
            .unwrap();
        let (status, _) = json(app.clone().oneshot(stale).await.unwrap()).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "rotated session must be revoked"
        );

        let fresh = Request::builder()
            .uri("/api/public/v1/session")
            .header(header::COOKIE, &second_cookie)
            .body(Body::empty())
            .unwrap();
        let (status, _) = json(app.oneshot(fresh).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn logout_revokes_the_current_session() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        let login = app.clone().oneshot(login_request()).await.unwrap();
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let (_, login_body) = json(login).await;
        let csrf = login_body["csrfToken"].as_str().unwrap();

        let missing_csrf = Request::builder()
            .method("POST")
            .uri("/api/public/v1/logout")
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.clone().oneshot(missing_csrf).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "csrf_validation_failed");

        let request = Request::builder()
            .method("POST")
            .uri("/api/public/v1/logout")
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .header("x-csrf-token", csrf)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let cleared = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(
            cleared.contains("Max-Age=0"),
            "logout must clear the cookie"
        );

        let stale = Request::builder()
            .uri("/api/public/v1/session")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let (status, _) = json(app.oneshot(stale).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn admin_group_requires_an_owner_session() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        // Anonymous: 401, not 404.
        let (status, body) = json(get(app.clone(), "/api/admin/v1/missing").await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "auth_required");

        // Viewer session: 403 owner_required.
        crate::auth::create_viewer(
            state.db(),
            "viewer1",
            &hash_password(b"correct horse battery").unwrap(),
        )
        .await
        .unwrap();
        let viewer_login = Request::builder()
            .method("POST")
            .uri("/api/public/v1/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .body(Body::from(
                r#"{"username":"viewer1","password":"correct horse battery"}"#,
            ))
            .unwrap();
        let response = app.clone().oneshot(viewer_login).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let viewer_cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let request = Request::builder()
            .uri("/api/admin/v1/missing")
            .header(header::COOKIE, &viewer_cookie)
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.clone().oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "owner_required");

        // Owner session passes the guard (404 from the empty route group).
        let login = app.clone().oneshot(login_request()).await.unwrap();
        let owner_cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let request = Request::builder()
            .uri("/api/admin/v1/missing")
            .header(header::COOKIE, owner_cookie)
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.headers()[ROUTE_GROUP_HEADER], "admin");
    }

    #[tokio::test]
    async fn incident_acknowledgment_route_requires_owner_and_csrf() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;
        let uri = "/api/admin/v1/alerts/incidents/i-1/acknowledgments";

        // Anonymous requests are refused before routing.
        let anonymous = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.clone().oneshot(anonymous).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "auth_required");

        let login = app.clone().oneshot(login_request()).await.unwrap();
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let (_, login_body) = json(login).await;
        let csrf = login_body["csrfToken"].as_str().unwrap();

        // Owner without the CSRF token is refused by the shared mutation guard.
        let missing_csrf = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.clone().oneshot(missing_csrf).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "csrf_validation_failed");

        // The route is registered on the real admin router: a well-formed Owner
        // request reaches the handler and reports the sanitized not-found error.
        // The acknowledgment POST is bodyless and the production generated client
        // omits Content-Type for it, so this request must NOT set a JSON
        // Content-Type: otherwise the test would hide a guard mismatch that
        // rejects every real Owner acknowledgment.
        let owner = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .header("x-csrf-token", csrf)
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.clone().oneshot(owner).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "incident_not_found");

        // A Viewer session never crosses the Owner guard, even with a CSRF token.
        crate::auth::create_viewer(
            state.db(),
            "viewer1",
            &hash_password(b"correct horse battery").unwrap(),
        )
        .await
        .unwrap();
        let viewer_login = Request::builder()
            .method("POST")
            .uri("/api/public/v1/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .body(Body::from(
                r#"{"username":"viewer1","password":"correct horse battery"}"#,
            ))
            .unwrap();
        let viewer_login = app.clone().oneshot(viewer_login).await.unwrap();
        assert_eq!(viewer_login.status(), StatusCode::OK);
        let viewer_cookie = viewer_login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let (_, viewer_body) = json(viewer_login).await;
        let viewer_csrf = viewer_body["csrfToken"].as_str().unwrap();
        let viewer = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, &viewer_cookie)
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .header("x-csrf-token", viewer_csrf)
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.oneshot(viewer).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "owner_required");
    }

    /// Issue #210: both retention mutations are Owner-only POSTs behind the
    /// shared Origin/CSRF guard on the real admin router — the preview that
    /// produces the bound plan and the run that consumes it. The handlers answer
    /// with sanitized errors, and an unknown preview id is never a leak.
    #[tokio::test]
    async fn retention_mutation_routes_require_owner_and_csrf() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        let login = app.clone().oneshot(login_request()).await.unwrap();
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let (_, login_body) = json(login).await;
        let csrf = login_body["csrfToken"].as_str().unwrap().to_owned();

        // (uri, body, what a well-formed Owner request must observe)
        let routes = [
            (
                "/api/admin/v1/retention/preview",
                r#"{"families":null}"#,
                StatusCode::OK,
                "retention_preview_id",
            ),
            (
                "/api/admin/v1/retention/run",
                r#"{"previewId":"no-such-preview","requestId":"cmd-guard-test"}"#,
                StatusCode::NOT_FOUND,
                "retention_preview_not_found",
            ),
        ];

        for (uri, body_text, expected_status, expected_marker) in routes {
            // Anonymous requests are refused before routing.
            let anonymous = Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "http://127.0.0.1:8080")
                .body(Body::from(body_text))
                .unwrap();
            let (status, body) = json(app.clone().oneshot(anonymous).await.unwrap()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(body["error"]["code"], "auth_required", "{uri}");

            // Owner without the CSRF token is refused by the shared mutation guard.
            let missing_csrf = Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://127.0.0.1:8080")
                .body(Body::from(body_text))
                .unwrap();
            let (status, body) = json(app.clone().oneshot(missing_csrf).await.unwrap()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(body["error"]["code"], "csrf_validation_failed", "{uri}");

            // A valid token from another Origin is refused as well.
            let wrong_origin = Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://127.0.0.1:9999")
                .header("x-csrf-token", &csrf)
                .body(Body::from(body_text))
                .unwrap();
            let (status, body) = json(app.clone().oneshot(wrong_origin).await.unwrap()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(body["error"]["code"], "csrf_validation_failed", "{uri}");

            // The route is registered on the real admin router: a well-formed
            // Owner request passes the guard and reaches the handler.
            let owner = Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://127.0.0.1:8080")
                .header("x-csrf-token", &csrf)
                .body(Body::from(body_text))
                .unwrap();
            let (status, body) = json(app.clone().oneshot(owner).await.unwrap()).await;
            assert_eq!(status, expected_status, "{uri}: {body}");
            match expected_marker {
                "retention_preview_id" => {
                    assert!(
                        body["previewId"].as_str().is_some_and(|id| !id.is_empty()),
                        "{uri}: {body}"
                    );
                }
                _ => assert_eq!(body["error"]["code"], expected_marker, "{uri}"),
            }
        }
    }

    /// Issue #203 review B3: the Incident list must honor the snake_case query
    /// parameter names declared in OpenAPI (and sent by the generated client).
    /// A serde `rename_all = "camelCase"` previously expected ruleKey/subjectKind
    /// and silently ignored both filters on the real router.
    #[tokio::test]
    async fn incident_list_honors_rule_key_and_subject_kind_query_parameters() {
        let (_db_dir, _web_dir, state) = test_state().await;
        seed_owner(&state).await;
        let app = build_app(state.clone());

        let pool = state.db().pool();
        for rule_key in ["node.rpc_unreachable", "agent.offline"] {
            sqlx::query(
                "INSERT INTO alert_rules \
                 (rule_key, enabled, severity, version, condition_json, created_at, updated_at) \
                 VALUES ($1, 1, 'critical', 1, '{}', $2, $3) ON CONFLICT DO NOTHING",
            )
            .bind(rule_key)
            .bind("2026-01-01T00:00:00Z")
            .bind("2026-01-01T00:00:00Z")
            .execute(pool)
            .await
            .unwrap();
        }
        let incidents = [
            (
                "inc-node-1",
                "node.rpc_unreachable",
                "node",
                "node-a",
                "2026-01-01T00:00:01Z",
            ),
            (
                "inc-node-2",
                "node.rpc_unreachable",
                "node",
                "node-b",
                "2026-01-01T00:00:02Z",
            ),
            (
                "inc-agent-1",
                "agent.offline",
                "agent",
                "agent-a",
                "2026-01-01T00:00:03Z",
            ),
        ];
        for (incident_id, rule_key, subject_kind, subject_key, opened_at) in incidents {
            sqlx::query(
                "INSERT INTO alert_incidents \
                 (incident_id, rule_key, rule_version, subject_kind, subject_key, severity, \
                  state, sequence, opened_at, opened_evidence_json) \
                 VALUES ($1, $2, 1, $3, $4, 'critical', 'open', 1, $5, '{}')",
            )
            .bind(incident_id)
            .bind(rule_key)
            .bind(subject_kind)
            .bind(subject_key)
            .bind(opened_at)
            .execute(pool)
            .await
            .unwrap();
        }

        let cookie = login_cookie(app.clone()).await;
        let fetch = |uri: String| {
            let cookie = cookie.clone();
            let app = app.clone();
            async move {
                let request = Request::builder()
                    .uri(uri)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap();
                json(app.oneshot(request).await.unwrap()).await
            }
        };

        // Unfiltered: every Incident is visible with its total.
        let (status, body) = fetch("/api/admin/v1/alerts/incidents".to_owned()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 3);
        assert_eq!(body["incidents"].as_array().unwrap().len(), 3);

        // rule_key (the OpenAPI name) narrows to the Node Rule and keeps order.
        let (status, body) =
            fetch("/api/admin/v1/alerts/incidents?rule_key=node.rpc_unreachable".to_owned()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 2);
        let ids = body["incidents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|incident| incident["incidentId"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["inc-node-2", "inc-node-1"]);

        // subject_kind narrows to the Agent Rule.
        let (status, body) =
            fetch("/api/admin/v1/alerts/incidents?subject_kind=agent".to_owned()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 1);
        assert_eq!(body["incidents"][0]["incidentId"], "inc-agent-1");

        // subject_key narrows to one exact subject: the contextual Node/Agent
        // shortcut into the Incident surface (issue #202 Story 2).
        let (status, body) =
            fetch("/api/admin/v1/alerts/incidents?subject_kind=node&subject_key=node-a".to_owned())
                .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 1);
        assert_eq!(body["incidents"][0]["incidentId"], "inc-node-1");

        // An empty subject_key is rejected rather than silently ignored.
        let (status, _) = fetch("/api/admin/v1/alerts/incidents?subject_key=".to_owned()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // The camelCase subjectKey alias resolves too.
        let (status, body) =
            fetch("/api/admin/v1/alerts/incidents?subjectKey=node-b".to_owned()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 1);
        assert_eq!(body["incidents"][0]["incidentId"], "inc-node-2");

        // Both snake_case filters combine.
        let (status, body) = fetch(
            "/api/admin/v1/alerts/incidents?rule_key=node.rpc_unreachable&subject_kind=node&limit=1"
                .to_owned(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 2);
        assert_eq!(body["incidents"].as_array().unwrap().len(), 1);

        // The camelCase compatibility aliases still resolve.
        let (status, body) = fetch(
            "/api/admin/v1/alerts/incidents?ruleKey=agent.offline&subjectKind=agent".to_owned(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 1);
        assert_eq!(body["incidents"][0]["incidentId"], "inc-agent-1");
    }

    #[tokio::test]
    async fn agent_group_is_blocked_until_an_owner_exists() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());

        let (status, body) = json(get(app.clone(), "/api/agent/v1/enroll").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "setup_required");

        seed_owner(&state).await;
        // After setup the group opens, but every request still needs an
        // Enrollment Token (POST /enroll) or an Agent Credential; a
        // bare request is refused before routing, never answered 404.
        let (status, body) = json(get(app, "/api/agent/v1/enroll").await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "agent_auth_required");
    }

    fn bearer_request(uri: &str, token: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    }

    async fn issue_enrollment_token(state: &AppState) -> String {
        crate::enrollment::create_enrollment_token(
            state.db(),
            &state.auth().pepper,
            None,
            crate::enrollment::ENROLLMENT_TOKEN_DEFAULT_LIFETIME,
        )
        .await
        .unwrap()
        .token
    }

    #[tokio::test]
    async fn enrollment_issues_one_identity_and_consumes_the_token() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;
        let token = issue_enrollment_token(&state).await;

        let response = app
            .clone()
            .oneshot(bearer_request("/api/agent/v1/enroll", &token))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[ROUTE_GROUP_HEADER], "agent");
        let (_, body) = json(response).await;
        let agent_id = body["agent_id"].as_str().unwrap();
        assert_eq!(body["agent_epoch"], 1);
        assert_eq!(body["protocol_version"], 1);
        let credential = body["credential"].as_str().unwrap();
        assert!(credential.starts_with("pp_agent_"));
        assert_eq!(credential.len(), "pp_agent_".len() + 36 + 1 + 64);

        // The same token cannot enroll twice and never mints a second
        // identity.
        let (status, body) = json(
            app.oneshot(bearer_request("/api/agent/v1/enroll", &token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "enrollment_token_consumed");
        let agents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(agents, 1);
        let _ = agent_id;
    }

    #[tokio::test]
    async fn enrollment_rejects_missing_invalid_and_expired_tokens() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        // No Bearer token at all.
        let request = Request::builder()
            .method("POST")
            .uri("/api/agent/v1/enroll")
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.clone().oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "enrollment_token_invalid");

        // Unknown token.
        let (status, body) = json(
            app.clone()
                .oneshot(bearer_request(
                    "/api/agent/v1/enroll",
                    "pp_enroll_unknown_abc",
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "enrollment_token_invalid");

        // Expired token (inserted directly with a past expiry).
        let (token_id, full_token) = crate::enrollment::new_enrollment_token();
        let digest = state.auth().pepper.hmac_digest(full_token.as_bytes());
        let now = crate::auth::format_rfc3339(crate::auth::now_utc());
        sqlx::query(
            "INSERT INTO enrollment_tokens (token_id, token_digest, created_at, expires_at, consumed_at, consumed_agent_id, revoked_at) VALUES ($1, $2, $3, '2020-01-01T00:00:00Z', NULL, NULL, NULL)",
        )
        .bind(&token_id)
        .bind(digest.to_vec())
        .bind(&now)
        .execute(state.db().pool())
        .await
        .unwrap();
        let (status, body) = json(
            app.oneshot(bearer_request("/api/agent/v1/enroll", &full_token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "enrollment_token_expired");

        let agents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(agents, 0, "failed enrollments must not mint identities");
    }

    #[tokio::test]
    async fn enrollment_tokens_cannot_submit_reports_or_reach_human_apis() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;
        let token = issue_enrollment_token(&state).await;

        // The Enrollment Token is not an Agent Credential: it cannot reach
        // report routes (or any other Agent route).
        let (status, body) = json(
            app.clone()
                .oneshot(bearer_request("/api/agent/v1/reports", &token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "agent_auth_required");

        // The Enrollment Token cannot reach human-facing APIs either.
        let (status, body) = json(
            app.clone()
                .oneshot(bearer_request("/api/public/v1/session", &token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "auth_required");

        let (status, body) = json(
            app.oneshot(bearer_request("/api/admin/v1/missing", &token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "auth_required");
    }

    #[tokio::test]
    async fn agent_credentials_reach_agent_routes_but_not_human_apis() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;
        let token = issue_enrollment_token(&state).await;
        let response = app
            .clone()
            .oneshot(bearer_request("/api/agent/v1/enroll", &token))
            .await
            .unwrap();
        let (_, body) = json(response).await;
        let credential = body["credential"].as_str().unwrap().to_owned();

        // The Agent Credential passes the Agent guard (404 from the
        // currently empty route group means the guard accepted it).
        let request = Request::builder()
            .method("GET")
            .uri("/api/agent/v1/missing")
            .header(header::AUTHORIZATION, format!("Bearer {credential}"))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.headers()[ROUTE_GROUP_HEADER], "agent");

        // The Agent Credential cannot access Human/Public/Admin routes:
        // those require a session cookie, and the credential is not one.
        for uri in ["/api/public/v1/session", "/api/admin/v1/missing"] {
            let request = Request::builder()
                .method("GET")
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {credential}"))
                .body(Body::empty())
                .unwrap();
            let (status, body) = json(app.clone().oneshot(request).await.unwrap()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(body["error"]["code"], "auth_required", "{uri}");
        }
    }

    #[tokio::test]
    async fn human_sessions_cannot_enroll_or_report() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;
        let cookie = login_cookie(app.clone()).await;

        // A logged-in Owner session cannot enroll: the Agent API only
        // accepts the one-time Enrollment Token, never a cookie.
        let request = Request::builder()
            .method("POST")
            .uri("/api/agent/v1/enroll")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.clone().oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "enrollment_token_invalid");

        // A Human Session cannot submit reports either: the Agent guard
        // demands an Agent Credential Bearer token.
        let request = Request::builder()
            .method("POST")
            .uri("/api/agent/v1/reports")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "agent_auth_required");
    }

    #[tokio::test]
    async fn enrollment_rate_limit_is_independent_and_blocks_after_failures() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        for _ in 0..crate::enrollment::ENROLL_MAX_ATTEMPTS {
            let (status, _) = json(
                app.clone()
                    .oneshot(bearer_request(
                        "/api/agent/v1/enroll",
                        "pp_enroll_unknown_abc",
                    ))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, body) = json(
            app.oneshot(bearer_request(
                "/api/agent/v1/enroll",
                "pp_enroll_unknown_abc",
            ))
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"]["code"], "enrollment_rate_limited");
    }

    #[tokio::test]
    async fn recovery_rate_limit_is_independent_and_blocks_after_failures() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        for _ in 0..crate::enrollment::RECOVER_MAX_ATTEMPTS {
            let (status, _) = json(
                app.clone()
                    .oneshot(bearer_request(
                        "/api/agent/v1/recover",
                        "pp_recover_unknown_abc",
                    ))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, body) = json(
            app.oneshot(bearer_request(
                "/api/agent/v1/recover",
                "pp_recover_unknown_abc",
            ))
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"]["code"], "recovery_rate_limited");
    }

    #[tokio::test]
    async fn enrollment_error_bodies_never_echo_the_token() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;
        let token = issue_enrollment_token(&state).await;

        for request in [
            bearer_request("/api/agent/v1/enroll", &token),
            bearer_request("/api/agent/v1/reports", &token),
        ] {
            let response = app.clone().oneshot(request).await.unwrap();
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(
                !text.contains(&token),
                "error body must never echo the presented token"
            );
        }
    }

    #[tokio::test]
    async fn viewer_session_reaches_public_home_but_never_admin() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;
        crate::auth::create_viewer(
            state.db(),
            "viewer1",
            &hash_password(b"correct horse battery").unwrap(),
        )
        .await
        .unwrap();

        // Viewer login through the real HTTP flow.
        let login = Request::builder()
            .method("POST")
            .uri("/api/public/v1/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .body(Body::from(
                r#"{"username":"viewer1","password":"correct horse battery"}"#,
            ))
            .unwrap();
        let response = app.clone().oneshot(login).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();

        // The Viewer session may use the private Home/Public group.
        let request = Request::builder()
            .uri("/api/public/v1/session")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.clone().oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["session"]["role"], "viewer");

        // The Admin group answers every Viewer request with the same
        // stable forbidden envelope, including unknown routes (the role
        // guard runs before routing).
        for uri in [
            "/api/admin/v1/missing",
            "/api/admin/v1/session",
            "/api/admin/v1/sessions",
            "/api/admin/v1/geo/refresh",
            "/api/admin/v1/agents/enroll-token",
            "/api/admin/v1/agents/any/recover",
            "/api/admin/v1/agents/any/metadata",
            "/api/admin/v1/agents/any/credentials/rotate",
            "/api/admin/v1/agents/any/credentials/any/revoke",
            "/api/admin/v1/retention/preview",
            "/api/admin/v1/retention/run",
            "/api/admin/v1/retention/policies/raw_block_summary",
        ] {
            let request = Request::builder()
                .uri(uri)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap();
            let (status, body) = json(app.clone().oneshot(request).await.unwrap()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(body["error"]["code"], "owner_required", "{uri}");
        }
    }

    #[tokio::test]
    async fn agent_lifecycle_round_trip_keeps_one_identity_and_redacts_secrets() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        // Owner login; the session response carries the CSRF token.
        let login = app.clone().oneshot(login_request()).await.unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let (_, login_body) = json(login).await;
        let csrf = login_body["csrfToken"].as_str().unwrap().to_owned();

        let admin_post = |uri: &str, body: &'static str| {
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "http://127.0.0.1:8080")
                .header("x-csrf-token", csrf.clone())
                .header(header::COOKIE, cookie.clone())
                .body(Body::from(body))
                .unwrap()
        };
        let admin_get = |uri: String| {
            Request::builder()
                .uri(uri)
                .header(header::COOKIE, cookie.clone())
                .body(Body::empty())
                .unwrap()
        };

        // Owner creates an Enrollment Token; the Agent exchanges it for a
        // fresh identity and credential.
        let response = app
            .clone()
            .oneshot(admin_post(
                "/api/admin/v1/agents/enroll-token",
                r#"{"expiresInHours": 24}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (_, body) = json(response).await;
        let enroll_token = body["token"].as_str().unwrap().to_owned();
        let (status, body) = json(
            app.clone()
                .oneshot(bearer_request("/api/agent/v1/enroll", &enroll_token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let agent_id = body["agent_id"].as_str().unwrap().to_owned();
        let old_credential = body["credential"].as_str().unwrap().to_owned();

        // Owner issues a Recovery Token; the Agent exchange advances the
        // Epoch on the SAME identity (no duplicate Agent row).
        let response = app
            .clone()
            .oneshot(admin_post(
                &format!("/api/admin/v1/agents/{agent_id}/recover"),
                r#"{"expiresInHours": 24}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (_, body) = json(response).await;
        let recover_token = body["token"].as_str().unwrap().to_owned();
        let response = app
            .clone()
            .oneshot(bearer_request("/api/agent/v1/recover", &recover_token))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (_, body) = json(response).await;
        assert_eq!(body["agent_id"], agent_id);
        assert_eq!(body["agent_epoch"], 2);
        let new_credential = body["credential"].as_str().unwrap().to_owned();

        let agents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(agents, 1, "recovery must not create a duplicate Agent");
        let auth = crate::enrollment::authenticate_agent_credential(
            state.db(),
            &state.auth().pepper,
            &new_credential,
        )
        .await
        .unwrap();
        assert_eq!(auth.unwrap().agent_id, agent_id);
        assert!(
            crate::enrollment::authenticate_agent_credential(
                state.db(),
                &state.auth().pepper,
                &old_credential,
            )
            .await
            .unwrap()
            .is_none(),
            "recovery revokes the prior credential"
        );

        // The redacted Audit trail is readable by the Owner and carries
        // neither the enrollment nor the recovery token.
        let response = app
            .clone()
            .oneshot(admin_get(format!("/api/admin/v1/agents/{agent_id}/audit")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (_, audit) = json(response).await;
        let audit_text = serde_json::to_string(&audit).unwrap();
        assert!(
            !audit_text.contains(&enroll_token) && !audit_text.contains(&recover_token),
            "audit trail must never contain one-time secrets"
        );
        let kinds: Vec<&str> = audit["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["event_kind"].as_str().unwrap())
            .collect();
        assert!(kinds.contains(&"agent_enrolled"));
        assert!(kinds.contains(&"agent_recovered"));
        assert!(kinds.contains(&"recovery_token_created"));

        // The detail view carries the credential dimension (active count).
        let response = app
            .clone()
            .oneshot(admin_get(format!("/api/admin/v1/agents/{agent_id}")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (_, detail) = json(response).await;
        assert_eq!(detail["agent_epoch"], 2);
        assert_eq!(
            detail["credentials"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| c["active"] == true)
                .count(),
            1
        );
        assert_eq!(
            detail["credentials"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| c["active"] == false)
                .count(),
            1,
            "the pre-recovery credential is listed as revoked"
        );
    }

    #[tokio::test]
    async fn agent_metadata_is_owner_only_audited_and_never_public() {
        let (_db_dir, _web_dir, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        // Owner login through the real HTTP flow: the session response
        // carries the CSRF token used by every browser mutation.
        let login = app.clone().oneshot(login_request()).await.unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let (_, login_body) = json(login).await;
        let csrf = login_body["csrfToken"].as_str().unwrap().to_owned();

        let admin_post = |uri: &str, body: &'static str| {
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "http://127.0.0.1:8080")
                .header("x-csrf-token", csrf.clone())
                .header(header::COOKIE, cookie.clone())
                .body(Body::from(body))
                .unwrap()
        };
        let admin_put = |uri: &str, body: &'static str| {
            Request::builder()
                .method("PUT")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "http://127.0.0.1:8080")
                .header("x-csrf-token", csrf.clone())
                .header(header::COOKIE, cookie.clone())
                .body(Body::from(body))
                .unwrap()
        };
        let admin_get = |uri: String| {
            Request::builder()
                .uri(uri)
                .header(header::COOKIE, cookie.clone())
                .body(Body::empty())
                .unwrap()
        };

        // Real enrollment mints the Agent identity against the same router.
        let response = app
            .clone()
            .oneshot(admin_post(
                "/api/admin/v1/agents/enroll-token",
                r#"{"expiresInHours": 24}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (_, body) = json(response).await;
        let enroll_token = body["token"].as_str().unwrap().to_owned();
        let (_, body) = json(
            app.clone()
                .oneshot(bearer_request("/api/agent/v1/enroll", &enroll_token))
                .await
                .unwrap(),
        )
        .await;
        let agent_id = body["agent_id"].as_str().unwrap().to_owned();

        // A fresh Agent has no Server-owned name or notes: the stable Agent
        // ID is the identifier, and nothing is inferred from diagnostics.
        let (_, detail) = json(
            app.clone()
                .oneshot(admin_get(format!("/api/admin/v1/agents/{agent_id}")))
                .await
                .unwrap(),
        )
        .await;
        assert!(detail["display_name"].is_null());
        assert!(detail["notes"].is_null());

        // Owner saves a name and notes; the response is authoritative.
        let display = "Host A Agent";
        let notes = "Primary Host covering Node A";
        let metadata_uri = format!("/api/admin/v1/agents/{agent_id}/metadata");
        let response = app
            .clone()
            .oneshot(admin_put(
                &metadata_uri,
                r#"{"displayName":"Host A Agent","notes":"Primary Host covering Node A"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (_, body) = json(response).await;
        assert_eq!(body["agent_id"], agent_id);
        assert_eq!(body["display_name"], display);
        assert_eq!(body["notes"], notes);

        // Read back through both the detail and the list projections: the
        // round trip is observable by any later reader (refresh, restart,
        // another Owner) and never touches the Agent Epoch.
        let (_, detail) = json(
            app.clone()
                .oneshot(admin_get(format!("/api/admin/v1/agents/{agent_id}")))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(detail["display_name"], display);
        assert_eq!(detail["notes"], notes);
        assert_eq!(detail["agent_epoch"], 1, "metadata never touches the Epoch");
        let (_, list) = json(
            app.clone()
                .oneshot(admin_get("/api/admin/v1/agents".to_owned()))
                .await
                .unwrap(),
        )
        .await;
        let row = list
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["agent_id"] == agent_id)
            .unwrap();
        assert_eq!(row["display_name"], display);
        assert_eq!(row["notes"], notes);

        // A second Owner sees the same persisted metadata through the real
        // router: the values are Server-owned, not session-local.
        crate::auth::create_owner(
            state.db(),
            "admin2",
            &hash_password(b"correct horse battery").unwrap(),
        )
        .await
        .unwrap();
        let second_login = Request::builder()
            .method("POST")
            .uri("/api/public/v1/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .body(Body::from(
                r#"{"username":"admin2","password":"correct horse battery"}"#,
            ))
            .unwrap();
        let second_login = app.clone().oneshot(second_login).await.unwrap();
        assert_eq!(second_login.status(), StatusCode::OK);
        let second_cookie = second_login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let second_get = Request::builder()
            .uri(format!("/api/admin/v1/agents/{agent_id}"))
            .header(header::COOKIE, second_cookie)
            .body(Body::empty())
            .unwrap();
        let (_, second_detail) = json(app.clone().oneshot(second_get).await.unwrap()).await;
        assert_eq!(second_detail["display_name"], display);
        assert_eq!(second_detail["notes"], notes);

        // The public projection never carries Agent metadata.
        let (status, public_body) = json(
            app.clone()
                .oneshot(admin_get("/api/public/v1/networks".to_owned()))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let public_text = serde_json::to_string(&public_body).unwrap();
        assert!(!public_text.contains(display));
        assert!(!public_text.contains(notes));

        // Clearing is explicit; the stable ID becomes the identifier again.
        let response = app
            .clone()
            .oneshot(admin_put(
                &metadata_uri,
                r#"{"displayName":null,"notes":null}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let (_, body) = json(response).await;
        assert!(body["display_name"].is_null());
        assert!(body["notes"].is_null());

        // Validation and unknown Agents are typed and never partially write.
        // A real control character (escaped in the JSON body) is refused.
        let invalid_body = serde_json::json!({
            "displayName": "bad\nname",
            "notes": null,
        })
        .to_string();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(&metadata_uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ORIGIN, "http://127.0.0.1:8080")
                    .header("x-csrf-token", csrf.clone())
                    .header(header::COOKIE, cookie.clone())
                    .body(Body::from(invalid_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let (_, body) = json(response).await;
        assert_eq!(body["error"]["code"], "invalid_display_name");

        let long_name = "x".repeat(crate::enrollment::MAX_AGENT_DISPLAY_NAME_LEN + 1);
        let long_body = format!(r#"{{"displayName":"{long_name}","notes":null}}"#);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(&metadata_uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ORIGIN, "http://127.0.0.1:8080")
                    .header("x-csrf-token", csrf.clone())
                    .header(header::COOKIE, cookie.clone())
                    .body(Body::from(long_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = app
            .clone()
            .oneshot(admin_put(
                "/api/admin/v1/agents/no-such-agent/metadata",
                r#"{"displayName":"x","notes":null}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let (_, body) = json(response).await;
        assert_eq!(body["error"]["code"], "agent_not_found");

        // CSRF/origin boundary: a JSON body without the session CSRF header
        // is refused before any body parsing.
        let no_csrf = Request::builder()
            .method("PUT")
            .uri(&metadata_uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .header(header::COOKIE, cookie.clone())
            .body(Body::from(r#"{"displayName":"x","notes":null}"#))
            .unwrap();
        let response = app.clone().oneshot(no_csrf).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // The mutation is recorded in the redacted Audit trail.
        let (_, audit) = json(
            app.clone()
                .oneshot(admin_get(format!("/api/admin/v1/agents/{agent_id}/audit")))
                .await
                .unwrap(),
        )
        .await;
        let kinds: Vec<&str> = audit["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["event_kind"].as_str().unwrap())
            .collect();
        assert!(kinds.contains(&"agent_metadata_changed"));
    }

    #[tokio::test]
    async fn session_tokens_never_leave_the_cookie() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;
        crate::auth::create_viewer(
            state.db(),
            "viewer1",
            &hash_password(b"correct horse battery").unwrap(),
        )
        .await
        .unwrap();

        // The session token lives only in the cookie (design §10.2); the
        // Server has no logging layer, and no code path ever places a
        // token in a URL. The assertions below pin the remaining surface:
        // JSON bodies — login, 401/404 envelopes, and the Viewer 403.
        let login = app.clone().oneshot(login_request()).await.unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let token = cookie.split('=').nth(1).unwrap().split(';').next().unwrap();
        assert!(!token.is_empty());

        // The login response body carries the session projection and CSRF
        // token, never the session token itself.
        let (_, body) = json(login).await;
        let body_text = serde_json::to_string(&body).unwrap();
        assert!(!body_text.contains(token), "login body leaked the token");

        // Error envelopes (401 without a cookie, 404 with an Owner
        // session) must not echo the presented token either.
        for (uri, cookie_opt) in [
            ("/api/public/v1/missing", Some(&cookie)),
            ("/api/admin/v1/missing", Some(&cookie)),
            ("/api/public/v1/session", None),
        ] {
            let mut builder = Request::builder().uri(uri);
            if let Some(value) = cookie_opt {
                builder = builder.header(header::COOKIE, value);
            }
            let response = app
                .clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(!text.contains(token), "{uri} error body leaked the token");
        }

        // The Viewer `owner_required` 403 body must not echo the Viewer
        // session token either.
        let viewer_login = Request::builder()
            .method("POST")
            .uri("/api/public/v1/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .body(Body::from(
                r#"{"username":"viewer1","password":"correct horse battery"}"#,
            ))
            .unwrap();
        let response = app.clone().oneshot(viewer_login).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let viewer_cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let viewer_token = viewer_cookie
            .split('=')
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        let request = Request::builder()
            .uri("/api/admin/v1/missing")
            .header(header::COOKIE, &viewer_cookie)
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            !text.contains(viewer_token),
            "owner_required body leaked the token"
        );
    }

    #[tokio::test]
    async fn public_reads_require_a_session_when_guest_is_disabled() {
        let (_, _, state) = test_state().await;
        let app = build_app(state.clone());
        seed_owner(&state).await;

        let (status, body) = json(get(app, "/api/public/v1/events").await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "auth_required");
        assert_eq!(body["error"]["message"], json!("authentication required"));
    }

    #[tokio::test]
    async fn projection_responses_capture_the_route_group_realtime_cursor() {
        let (_, _, state) = test_state().await;
        seed_owner(&state).await;
        let public_cursor = state
            .public_realtime()
            .publish(PublicResource::Network, None::<String>);
        let admin_cursor = state
            .admin_realtime()
            .publish(AdminResource::Node, None::<String>);

        let app = build_app(state);
        let cookie = login_cookie(app.clone())
            .await
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        for (uri, header_name, cursor) in [
            (
                "/api/public/v1/networks",
                &PUBLIC_REALTIME_CURSOR_HEADER,
                public_cursor,
            ),
            (
                "/api/admin/v1/overview",
                &ADMIN_REALTIME_CURSOR_HEADER,
                admin_cursor,
            ),
        ] {
            let request = Request::builder()
                .uri(uri)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                response.headers()[header_name],
                cursor.to_string().as_str(),
                "{uri}"
            );
        }
    }

    /// Enabling anonymous Home must allow anonymous GETs of the read
    /// projection routes, never session-bearing routes; disabling restores
    /// the session requirement immediately (design §10.2, issue #47).
    #[tokio::test]
    async fn guest_reads_are_allowed_only_when_anonymous_home_is_enabled() {
        let (_, _, state) = test_state().await;
        seed_owner(&state).await;

        // The non-sensitive access probe is reachable in both modes.
        let (status, body) =
            json(get(build_app(state.clone()), "/api/public/v1/access").await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["mode"], "private");

        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        state.db().notify_auth_changed();

        // Anonymous GETs of the read projection are now allowed.
        let (status, body) =
            json(get(build_app(state.clone()), "/api/public/v1/networks").await).await;
        assert_eq!(status, StatusCode::OK, "{}", body);
        let (status, _) = json(get(build_app(state.clone()), "/api/public/v1/access").await).await;
        assert_eq!(status, StatusCode::OK);
        // Session-bearing routes never become guest-readable.
        let (status, body) =
            json(get(build_app(state.clone()), "/api/public/v1/session").await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "auth_required");

        // Disabling restores the session requirement immediately.
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'private' WHERE setting_key = 'site_access_mode'",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        state.db().notify_auth_changed();
        let (status, body) =
            json(get(build_app(state.clone()), "/api/public/v1/networks").await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "auth_required");
    }

    /// The Reward Wallet Balance is a Public Projection read (issue #246):
    /// Guests read it in Public mode, Private mode requires a human Session,
    /// and the DTO carries the error category, never the upstream detail.
    #[tokio::test]
    async fn reward_wallet_follows_the_site_access_mode() {
        let (_, _, state) = test_state().await;
        seed_owner(&state).await;
        let uri = "/api/public/v1/reward-wallet";

        let (status, body) = json(get(build_app(state.clone()), uri).await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "auth_required");

        let app = build_app(state.clone());
        let cookie = login_cookie(app.clone())
            .await
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let request = Request::builder()
            .uri(uri)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "address": crate::reward_wallet::REWARD_WALLET_ADDRESS,
                "balance": null,
                "unit": "LAT",
                "state": "unavailable",
                "lastGoodAt": null,
                "lastAttemptAt": null,
                "errorCategory": null,
            })
        );

        let now = crate::auth::now_utc();
        crate::reward_wallet::record(state.db().pool(), Ok("138179.543005858536"), now)
            .await
            .unwrap();
        crate::reward_wallet::record(
            state.db().pool(),
            Err(crate::reward_wallet::ErrorCategory::UpstreamUnavailable),
            now,
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        state.db().notify_auth_changed();
        let (status, body) = json(get(build_app(state.clone()), uri).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["balance"], "138179.543005858536");
        assert_eq!(body["state"], "current");
        assert_eq!(body["errorCategory"], "upstream_unavailable");
        let mut fields: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "address",
                "balance",
                "errorCategory",
                "lastAttemptAt",
                "lastGoodAt",
                "state",
                "unit"
            ]
        );
    }

    #[tokio::test]
    async fn public_guest_reads_return_503_not_401_when_database_is_unavailable() {
        let (_db_dir, _web_dir, state) = test_state().await;
        seed_owner(&state).await;
        state.db().pool().close().await;

        for uri in [
            "/api/public/v1/networks",
            "/api/public/v1/reward-wallet",
            "/api/public/v1/events",
        ] {
            let (status, body) = json(get(build_app(state.clone()), uri).await).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {body}");
            assert_eq!(body["error"]["code"], "unavailable", "{uri}: {body}");
        }
    }

    #[tokio::test]
    async fn public_mode_events_binds_authenticated_session_stream_for_logged_in_user() {
        use tokio_stream::StreamExt;

        let (_db_dir, _web_dir, state) = test_state().await;
        seed_owner(&state).await;
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        state.db().notify_auth_changed();

        let app = build_app(state.clone());
        let cookie = login_cookie(app.clone())
            .await
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let request = Request::builder()
            .uri("/api/public/v1/events")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body_stream = Box::pin(response.into_body().into_data_stream());

        // Switching to Private must NOT close a Human-bound session stream.
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'private' WHERE setting_key = 'site_access_mode'",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        state.db().notify_auth_changed();
        state
            .public_realtime()
            .publish(PublicResource::Network, None::<String>);

        let chunk = tokio::time::timeout(std::time::Duration::from_secs(3), body_stream.next())
            .await
            .expect(
                "authenticated public SSE stream must deliver invalidation even in Private mode",
            )
            .expect("stream must stay open")
            .expect("chunk must read cleanly");
        let text = String::from_utf8(chunk.to_vec()).unwrap();
        assert!(
            text.contains("event: invalidation") && text.contains("\"resource\":\"network\""),
            "expected network invalidation, got: {text}"
        );

        // Revoking all sessions must close the bound Human stream with a reset.
        sqlx::query("UPDATE sessions SET revoked_at = '2026-01-01T00:00:00Z'")
            .execute(state.db().pool())
            .await
            .unwrap();
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(3), body_stream.next())
            .await
            .expect("session revocation must emit a reset event")
            .expect("stream must yield reset frame")
            .expect("chunk must read cleanly");
        let text = String::from_utf8(chunk.to_vec()).unwrap();
        assert!(
            text.contains("event: reset"),
            "expected reset event after revocation, got: {text}"
        );
    }

    #[tokio::test]
    async fn public_mode_falls_back_to_guest_when_cookie_is_invalid_or_expired() {
        let (_db_dir, _web_dir, state) = test_state().await;
        seed_owner(&state).await;

        let app = build_app(state.clone());
        let cookie = login_cookie(app.clone())
            .await
            .split(';')
            .next()
            .unwrap()
            .to_owned();

        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        state.db().notify_auth_changed();

        let request = Request::builder()
            .uri("/api/public/v1/networks")
            .header(
                header::COOKIE,
                format!("{}=bogus-session-token", state.auth().cookie_name),
            )
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Expire the valid session and verify Public mode falls back to Guest
        // instead of rejecting with 401.
        sqlx::query("UPDATE sessions SET expires_at = '2020-01-01T00:00:00Z'")
            .execute(state.db().pool())
            .await
            .unwrap();
        state.db().notify_auth_changed();
        let request = Request::builder()
            .uri("/api/public/v1/networks")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn sse_connection_limit_returns_503_across_public_and_admin_endpoints_and_recovers_on_disconnect()
     {
        let (_db_dir, _web_dir, state) = test_state().await;
        let state = state.with_max_sse_connections(2);
        seed_owner(&state).await;
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(state.db().pool())
        .await
        .unwrap();

        let app = build_app(state.clone());
        let cookie = login_cookie(app.clone())
            .await
            .split(';')
            .next()
            .unwrap()
            .to_owned();

        let public_response = get(app.clone(), "/api/public/v1/events").await;
        assert_eq!(public_response.status(), StatusCode::OK);
        let public_body = public_response.into_body();

        let admin_request = Request::builder()
            .uri("/api/admin/v1/events")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let admin_response = app.clone().oneshot(admin_request).await.unwrap();
        assert_eq!(admin_response.status(), StatusCode::OK);
        let admin_body = admin_response.into_body();

        let (status, body) = json(get(app.clone(), "/api/public/v1/events").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "sse_connection_limit_reached");

        let admin_over_limit = Request::builder()
            .uri("/api/admin/v1/events")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let (status, body) = json(app.clone().oneshot(admin_over_limit).await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "sse_connection_limit_reached");

        drop(public_body);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        while state.public_realtime().active_connections() != 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for dropped public SSE connection to release"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let reopened = get(app, "/api/public/v1/events").await;
        assert_eq!(reopened.status(), StatusCode::OK);
        drop(reopened);
        drop(admin_body);
    }

    #[tokio::test]
    async fn session_cache_hits_and_invalidates_immediately_on_logout() {
        let (_db_dir, _web_dir, state) = test_state().await;
        seed_owner(&state).await;
        let app = build_app(state.clone());

        let login_response = app.clone().oneshot(login_request()).await.unwrap();
        assert_eq!(login_response.status(), StatusCode::OK);
        let cookie = login_response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let (_, login_body) = json(login_response).await;
        let csrf = login_body["csrfToken"].as_str().unwrap().to_owned();

        for _ in 0..2 {
            let req = Request::builder()
                .uri("/api/public/v1/networks")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
        assert_eq!(state.db().session_auth_db_checks(), 1);

        let logout_req = Request::builder()
            .method("POST")
            .uri("/api/public/v1/logout")
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .header("x-csrf-token", csrf)
            .body(Body::empty())
            .unwrap();
        let logout_resp = app.clone().oneshot(logout_req).await.unwrap();
        assert_eq!(logout_resp.status(), StatusCode::NO_CONTENT);

        let after = Request::builder()
            .uri("/api/public/v1/networks")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let after_resp = app.oneshot(after).await.unwrap();
        assert_eq!(after_resp.status(), StatusCode::UNAUTHORIZED);
    }
}
