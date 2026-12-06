//! Owner-only Operations, retention, backup, and Doctor surfaces
//! (issue #50, design §11.4, webui.md §5.5, §15.11–§15.13).
//!
//! Every mutation returns immediately with an Operation reference and an
//! Audit Event link. REST is authoritative and the operation queue is
//! durable: state and history survive navigation, browser close, or SSE
//! loss; SSE invalidations only accelerate refetch. Retention is
//! safety-bounded and batched; backups expose sanitized metadata only;
//! Doctor is read-only and never auto-fixes.

use crate::http::realtime::{AdminResource, PublicResource};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::http::admin::{mutation_error, mutation_guard, storage_failure};
use crate::http::{ApiErrorBody, AppState, AuthenticatedSession, RequestId};
use crate::operations;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OperationSummary {
    pub operation_id: String,
    pub kind: String,
    pub status: String,
    pub progress_percent: i64,
    pub progress_label: Option<String>,
    pub request_id: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub audit_event_id: Option<i64>,
    pub cancel_requested: bool,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OperationIssue {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OperationDetail {
    pub operation: OperationSummary,
    pub warnings: Vec<OperationIssue>,
    pub errors: Vec<OperationIssue>,
    pub result: Option<Value>,
    /// `true` while the Operation is queued or running and no cancel
    /// request is recorded yet (cancel is still allowed).
    pub cancellable: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OperationMutationResponse {
    pub operation: OperationDetail,
    pub audit_event_id: i64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RetentionPolicyDto {
    pub family: String,
    pub label: String,
    pub retention_days: i64,
    pub min_days: i64,
    pub max_days: i64,
    pub default_days: i64,
    pub supported: bool,
    pub enabled: bool,
    pub updated_at: String,
    pub updated_by: Option<String>,
    /// Fingerprint of this exact policy value. The edit form submits it back so
    /// a concurrent edit can never be overwritten silently.
    pub policy_version: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RetentionOverview {
    pub policies: Vec<RetentionPolicyDto>,
    pub protected_state: Vec<String>,
    pub last_run: Option<OperationSummary>,
    /// The newest preview that still binds, so a reloaded page executes the
    /// same reviewed plan instead of composing a new one.
    pub preview: Option<RetentionPreviewDto>,
}

/// One actionable family inside a bound impact preview.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RetentionPreviewFamily {
    pub family: String,
    pub retention_days: i64,
    /// Fingerprint of the policy this estimate was composed against.
    pub policy_version: String,
    /// Rows older than this instant are the only candidates a run may release.
    pub cutoff: String,
    pub estimated_rows: i64,
}

/// A requested family the preview will not act on, with the Server's reason.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RetentionPreviewSkip {
    pub family: String,
    pub code: String,
    pub message: String,
}

/// A read-only, expiring impact preview. A run is queued by preview id, so the
/// estimates the Owner confirmed are the estimates that execute.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RetentionPreviewDto {
    pub preview_id: String,
    pub created_at: String,
    pub created_by: String,
    pub expires_at: String,
    pub policy_version: String,
    /// Absent when the preview covers every actionable policy.
    pub scope: Option<Vec<String>>,
    pub families: Vec<RetentionPreviewFamily>,
    pub skipped: Vec<RetentionPreviewSkip>,
    /// Server estimate of the rows the whole preview may release.
    pub estimated_rows: i64,
    pub notes: Vec<String>,
    pub protected_state: Vec<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct RetentionPreviewRequest {
    /// Restrict the preview to these families; absent means every enabled and
    /// supported policy.
    pub families: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct RetentionImpactRequest {
    pub family: String,
    pub retention_days: i64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RetentionImpact {
    pub family: String,
    pub retention_days: i64,
    /// Rows that would be removed; `None` for unsupported families.
    pub estimated_rows: Option<i64>,
    pub unsupported: bool,
    pub bounds: RetentionBounds,
    pub notes: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RetentionBounds {
    pub min_days: i64,
    pub max_days: i64,
}

#[derive(Debug, Deserialize, ToSchema)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct RetentionPolicyUpdateRequest {
    pub retention_days: i64,
    /// The `policyVersion` the operator read before previewing. Required so a
    /// stale tab cannot overwrite a value it never reviewed.
    pub expected_policy_version: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RetentionPolicyMutationResponse {
    pub policy: RetentionPolicyDto,
    pub audit_event_id: i64,
}

/// The MVP global Block History window. This is backed by the raw Block
/// Summary retention policy; the dedicated DTO keeps the public Admin seam
/// aligned with the product contract instead of exposing retention families.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryWindowResponse {
    pub window_days: i64,
    pub default_days: i64,
    pub min_days: i64,
    pub max_days: i64,
    pub updated_at: String,
    pub updated_by: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct HistoryWindowUpdateRequest {
    pub window_days: i64,
    pub confirmed: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct HistoryWindowImpactRequest {
    pub window_days: i64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryWindowImpact {
    pub window_days: i64,
    pub estimated_rows: Option<i64>,
    pub min_days: i64,
    pub max_days: i64,
    pub notes: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryWindowMutationResponse {
    pub window: HistoryWindowResponse,
    pub audit_event_id: i64,
}

fn history_window_response(policy: crate::retention::PolicyRow) -> HistoryWindowResponse {
    let catalog = crate::retention::catalog_family(crate::retention::FAMILY_RAW_BLOCK_SUMMARY)
        .expect("raw Block Summary retention policy is catalogued");
    HistoryWindowResponse {
        window_days: policy.retention_days,
        default_days: catalog.default_days,
        min_days: policy.min_days,
        max_days: policy.max_days,
        updated_at: policy.updated_at,
        updated_by: policy.updated_by,
    }
}

/// Read the single global Block History window used by Home and Admin.
#[utoipa::path(
    get,
    path = "/api/admin/v1/history-window",
    tag = "admin",
    responses((status = 200, body = HistoryWindowResponse), (status = 403, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn history_window(
    State(state): State<AppState>,
    Extension(_principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    if let Err(error) = crate::retention::ensure_seeded(state.db().pool()).await {
        return storage_failure(&state, &request_id.0, &error);
    }
    match crate::retention::list_policies(state.db().pool()).await {
        Ok(policies) => policies
            .into_iter()
            .find(|policy| policy.family == crate::retention::FAMILY_RAW_BLOCK_SUMMARY)
            .map(history_window_response)
            .map(|window| Json(window).into_response())
            .unwrap_or_else(|| {
                mutation_error(
                    &request_id.0,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "history window is not configured",
                )
            }),
        Err(error) => storage_failure(&state, &request_id.0, &error),
    }
}

/// Preview the bounded cleanup consequence for a proposed global window.
#[utoipa::path(
    post,
    path = "/api/admin/v1/history-window/impact",
    tag = "admin",
    request_body = HistoryWindowImpactRequest,
    responses((status = 200, body = HistoryWindowImpact), (status = 400, body = crate::http::ApiErrorBody), (status = 403, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn history_window_impact(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, true) {
        return response;
    }
    let request: HistoryWindowImpactRequest =
        match crate::http::admin::parse_json_body(&body, &request_id.0) {
            Ok(request) => request,
            Err(response) => return *response,
        };
    let family = crate::retention::FAMILY_RAW_BLOCK_SUMMARY;
    if let Err(message) = crate::retention::validate_policy_days(family, request.window_days) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorBody::with_fields_message(
                "history_window_out_of_bounds",
                message,
                &request_id.0,
                vec!["windowDays".to_owned()],
            )),
        )
            .into_response();
    }
    let estimated_rows = match crate::retention::estimate_impact(
        state.db().pool(),
        family,
        request.window_days,
        crate::auth::now_utc(),
    )
    .await
    {
        Ok((rows, unsupported)) => (!unsupported).then_some(rows),
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let catalog =
        crate::retention::catalog_family(family).expect("raw Block Summary is catalogued");
    Json(HistoryWindowImpact {
        window_days: request.window_days,
        estimated_rows,
        min_days: catalog.min_days,
        max_days: catalog.max_days,
        notes: vec![
            "shortening removes expired Block Summaries asynchronously".to_owned(),
            "lengthening cannot recover deleted or missed history".to_owned(),
        ],
    })
    .into_response()
}

/// Update the global Block History window. Confirmation is explicit and the
/// existing retention transaction supplies atomic old/new Audit state.
#[utoipa::path(
    put,
    path = "/api/admin/v1/history-window",
    tag = "admin",
    request_body = HistoryWindowUpdateRequest,
    responses((status = 200, body = HistoryWindowMutationResponse), (status = 400, body = crate::http::ApiErrorBody), (status = 403, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn update_history_window(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, true) {
        return response;
    }
    let request: HistoryWindowUpdateRequest =
        match crate::http::admin::parse_json_body(&body, &request_id.0) {
            Ok(request) => request,
            Err(response) => return *response,
        };
    if let Err(error) = crate::retention::ensure_seeded(state.db().pool()).await {
        return storage_failure(&state, &request_id.0, &error);
    }
    if !request.confirmed {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorBody::with_fields(
                "confirmation_required",
                "changing the history window requires confirmation",
                &request_id.0,
                vec!["confirmed".to_owned()],
            )),
        )
            .into_response();
    }
    let family = crate::retention::FAMILY_RAW_BLOCK_SUMMARY;
    if let Err(message) = crate::retention::validate_policy_days(family, request.window_days) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorBody::with_fields_message(
                "history_window_out_of_bounds",
                message,
                &request_id.0,
                vec!["windowDays".to_owned()],
            )),
        )
            .into_response();
    }
    let mut tx = match crate::database::begin(state.db().pool()).await {
        Ok(tx) => tx,
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let before_days = match sqlx::query_scalar::<_, i64>(
        "SELECT retention_days FROM retention_policies WHERE family = $1",
    )
    .bind(family)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(days)) => days,
        Ok(None) => {
            let _ = tx.rollback().await;
            return mutation_error(
                &request_id.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "history window is not configured",
            );
        }
        Err(error) => {
            let _ = tx.rollback().await;
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let now = crate::auth::format_rfc3339(crate::auth::now_utc());
    if let Err(error) = sqlx::query(
        "UPDATE retention_policies SET retention_days = $1, enabled = 1, updated_at = $2, updated_by = $3 WHERE family = $4",
    )
    .bind(request.window_days)
    .bind(&now)
    .bind(&principal.0.user_id)
    .bind(family)
    .execute(&mut *tx)
    .await
    {
        let _ = tx.rollback().await;
        return storage_failure(&state, &request_id.0, &error);
    }
    let audit_event_id = match crate::auth::insert_audit_change(
        &mut *tx,
        Some(&principal.0.user_id),
        "history_window_updated",
        "history_window",
        "global",
        Some(&serde_json::json!({ "windowDays": before_days })),
        Some(&serde_json::json!({ "windowDays": request.window_days })),
    )
    .await
    {
        Ok(id) => id,
        Err(error) => {
            let _ = tx.rollback().await;
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    if let Err(error) = tx.commit().await {
        return storage_failure(&state, &request_id.0, &error);
    }
    state
        .admin_realtime()
        .publish(AdminResource::Retention, None::<String>);
    state
        .public_realtime()
        .publish(PublicResource::Collection, None::<String>);
    match crate::retention::list_policies(state.db().pool()).await {
        Ok(policies) => policies
            .into_iter()
            .find(|policy| policy.family == family)
            .map(|policy| {
                Json(HistoryWindowMutationResponse {
                    window: history_window_response(policy),
                    audit_event_id,
                })
                .into_response()
            })
            .unwrap_or_else(|| {
                mutation_error(
                    &request_id.0,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "history window is not configured",
                )
            }),
        Err(error) => storage_failure(&state, &request_id.0, &error),
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct RetentionRunRequest {
    /// The confirmed impact preview. A run never re-estimates impact: the plan
    /// the preview froze is executed as-is, and a preview that expired or no
    /// longer matches the current policies is rejected.
    pub preview_id: String,
    /// The Owner's opaque command identity for this confirmation (issue #211).
    /// Re-sending the same id for the same preview reconciles to the recorded
    /// run instead of queueing a second cleanup, and reusing it for a different
    /// command is a conflict.
    pub request_id: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RetentionRunResponse {
    pub operation: OperationDetail,
    pub audit_event_id: i64,
    /// Echo of the command identity the Server keyed this run by, so the
    /// browser can retry the same command and be recognised.
    pub request_id: String,
    /// `true` when the Server reconciled to an already-recorded run for this
    /// requestId or this preview: the Operation below is the recorded one, not
    /// a second run.
    pub deduplicated: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BackupArtifactSummary {
    pub artifact_id: String,
    pub filename: String,
    pub bytes: i64,
    pub sha256: String,
    pub schema_version: i64,
    pub server_version: String,
    pub created_at: String,
    pub data_range_min: Option<String>,
    pub data_range_max: Option<String>,
    pub verification: String,
    pub verified_at: Option<String>,
    pub create_operation_id: Option<String>,
    /// The most recent Operation that verified this artifact, so the page can
    /// link the recorded outcome to the task that produced it. Absent means no
    /// verification task ever recorded a result for this artifact.
    pub verify_operation_id: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BackupArtifactDetail {
    pub artifact: BackupArtifactSummary,
    pub verification_error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DoctorCheckDto {
    pub check_id: String,
    pub label: String,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DoctorOverview {
    pub last_run: Option<OperationSummary>,
    pub current_run: Option<OperationSummary>,
    pub checks: Vec<DoctorCheckDto>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct RestoreValidateRequest {
    pub artifact_id: String,
}

/// Read-only Restore validation outcome (issue #51): the
/// Server re-verifies the artifact file against its recorded manifest
/// before any confirmation. Checksum and integrity are re-computed from
/// the file; schema compatibility compares the artifact schema with the
/// current Server schema (higher unsupported schemas are refused). Checks
/// run in order and short-circuit, so `None` means the check was not
/// reached (the first failed check is reported in `error`).
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RestoreValidation {
    pub artifact_id: String,
    pub filename: String,
    pub bytes: i64,
    pub schema_version: i64,
    pub server_version: String,
    pub created_at: String,
    /// `true` when the file checksum matches the manifest; `None` when the
    /// checksum check was not reached.
    pub checksum_ok: Option<bool>,
    /// `true` when the full integrity check passed; `None` when it was not
    /// reached.
    pub integrity_ok: Option<bool>,
    /// `true` when the schema is supported; `None` when it was not
    /// reached.
    pub schema_compatible: Option<bool>,
    pub current_schema_version: i64,
    /// Typed validation failure code when any check fails; `None` when the
    /// artifact is restorable.
    pub error: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct RestoreSubmitRequest {
    pub artifact_id: String,
    /// Typed confirmation: must equal the artifact file base name.
    pub confirmation: String,
}

#[derive(Debug, Deserialize)]
pub struct OperationsQuery {
    pub status: Option<String>,
    pub kind: Option<String>,
    pub limit: Option<i64>,
}

const OPERATION_STATUSES: [&str; 6] = [
    "queued",
    "running",
    "succeeded",
    "succeeded_with_warnings",
    "failed",
    "cancelled",
];
// `backup_create` stays listed so historical Operation rows remain filterable
// and readable after ADR 0008 retired in-process creation.
const OPERATION_KINDS: [&str; 5] = [
    "retention_run",
    "backup_create",
    "backup_verify",
    "doctor_run",
    "restore",
];

/// One `operations` row projected to the REST summary shape.
type OperationRow = (
    String,
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<i64>,
    i64,
);
fn operation_summary_row(
    (
        operation_id,
        kind,
        status,
        progress_percent,
        progress_label,
        request_id,
        created_at,
        started_at,
        finished_at,
        audit_event_id,
        cancel_requested,
    ): OperationRow,
) -> OperationSummary {
    OperationSummary {
        operation_id,
        kind,
        status,
        progress_percent,
        progress_label,
        request_id,
        created_at,
        started_at,
        finished_at,
        audit_event_id,
        cancel_requested: cancel_requested == 1,
    }
}

async fn load_operation_summary(
    pool: &sqlx::AnyPool,
    operation_id: &str,
) -> Result<Option<OperationSummary>, sqlx::Error> {
    let row = sqlx::query_as::<_, OperationRow>(
        "SELECT operation_id, kind, status, progress_percent, progress_label, request_id, created_at, started_at, finished_at, audit_event_id, cancel_requested FROM operations WHERE operation_id = $1",
    )
    .bind(operation_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(operation_summary_row))
}

async fn load_operation_detail(
    pool: &sqlx::AnyPool,
    operation_id: &str,
) -> Result<Option<OperationDetail>, sqlx::Error> {
    let Some(summary) = load_operation_summary(pool, operation_id).await? else {
        return Ok(None);
    };
    let (warnings, errors, result): (String, String, Option<String>) = sqlx::query_as(
        "SELECT warnings_json, errors_json, result_json FROM operations WHERE operation_id = $1",
    )
    .bind(operation_id)
    .fetch_one(pool)
    .await?;
    // Cancel is only still allowed while the Operation can act on it: a
    // running Operation that already recorded a cancel request would only
    // earn a 409 from `cancel_operation`, so the page must not offer it.
    let cancellable =
        matches!(summary.status.as_str(), "queued" | "running") && !summary.cancel_requested;
    let parse_issues = |text: &str| -> Vec<OperationIssue> {
        serde_json::from_str::<Vec<OperationIssue>>(text)
            .unwrap_or_default()
            .into_iter()
            .map(|mut issue| {
                issue.code = crate::redaction::redact_sensitive(&issue.code);
                issue.message = crate::redaction::redact_sensitive(&issue.message);
                issue
            })
            .collect()
    };
    Ok(Some(OperationDetail {
        warnings: parse_issues(&warnings),
        errors: parse_issues(&errors),
        result: result
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .map(|value| crate::redaction::redact_json_value(&value)),
        cancellable,
        operation: summary,
    }))
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

/// List durable Operations with optional status/kind filters (newest
/// first, bounded page size).
#[utoipa::path(
    get,
    path = "/api/admin/v1/operations",
    tag = "admin",
    params(
        ("status" = Option<String>, Query, description = "Filter by Operation status"),
        ("kind" = Option<String>, Query, description = "Filter by Operation kind"),
        ("limit" = Option<i64>, Query, description = "Page size (1-200, default 50)"),
    ),
    responses((status = 200, body = Vec<OperationSummary>), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn operations_list(
    State(state): State<AppState>,
    Query(params): Query<OperationsQuery>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    if let Some(status) = &params.status {
        if !OPERATION_STATUSES.contains(&status.as_str()) {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiErrorBody::with_fields(
                    "invalid_query",
                    "invalid `status` filter",
                    &request_id.0,
                    vec!["status".to_owned()],
                )),
            )
                .into_response();
        }
    }
    if let Some(kind) = &params.kind {
        if !OPERATION_KINDS.contains(&kind.as_str()) {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiErrorBody::with_fields(
                    "invalid_query",
                    "invalid `kind` filter",
                    &request_id.0,
                    vec!["kind".to_owned()],
                )),
            )
                .into_response();
        }
    }
    let limit = params.limit.unwrap_or(50).clamp(1, 200);
    let rows = sqlx::query_as::<_, OperationRow>(
        "SELECT operation_id, kind, status, progress_percent, progress_label, request_id, created_at, started_at, finished_at, audit_event_id, cancel_requested FROM operations WHERE ($1 IS NULL OR status = $1) AND ($2 IS NULL OR kind = $2) ORDER BY created_at DESC, operation_id DESC LIMIT $3",
    )
    .bind(params.status.as_deref())
    .bind(params.kind.as_deref())
    .bind(limit)
    .fetch_all(state.db().pool())
    .await;
    let items = match rows {
        Ok(rows) => rows
            .into_iter()
            .map(operation_summary_row)
            .collect::<Vec<_>>(),
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    Json(items).into_response()
}

/// Operation detail: progress, warnings, errors, result summary, request
/// ID, and the creating Audit Event link.
#[utoipa::path(
    get,
    path = "/api/admin/v1/operations/{operation_id}",
    tag = "admin",
    responses((status = 200, body = OperationDetail), (status = 404, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn operation_detail(
    State(state): State<AppState>,
    Path(operation_id): Path<String>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    match load_operation_detail(state.db().pool(), &operation_id).await {
        Ok(Some(detail)) => Json(detail).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(ApiErrorBody::with_fields(
                "operation_not_found",
                "unknown Operation",
                &request_id.0,
                vec!["operationId".to_owned()],
            )),
        )
            .into_response(),
        Err(error) => storage_failure(&state, &request_id.0, &error),
    }
}

/// Cancel a queued or running Operation. Queued Operations cancel
/// immediately; running Operations set the cancel flag and stop at the
/// next bounded batch. Terminal Operations cannot be cancelled.
#[utoipa::path(
    post,
    path = "/api/admin/v1/operations/{operation_id}/cancel",
    tag = "admin",
    responses((status = 200, body = OperationMutationResponse), (status = 404, body = crate::http::ApiErrorBody), (status = 409, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn cancel_operation(
    State(state): State<AppState>,
    Path(operation_id): Path<String>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, false) {
        return response;
    }
    let now = crate::auth::format_rfc3339(crate::auth::now_utc());
    let mut tx = match crate::database::begin(state.db().pool()).await {
        Ok(tx) => tx,
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    // The recorded plan is read with the status: cancelling a queued Operation
    // makes it terminal, so this handler - not a worker - records what that
    // Operation did and did not release. An atomic CAS guard (`status = $5 AND
    // cancel_requested = 0`) ensures a concurrent worker finishing the Operation
    // cannot be reverted back to `running`, while retrying once if a `queued`
    // Operation transitioned to `running` before the update.
    let mut cancelled_status: Option<&'static str> = None;
    for attempt in 0..2 {
        let current: Option<(String, i64, String, String)> = match sqlx::query_as(
            "SELECT status, cancel_requested, kind, params_json FROM operations WHERE operation_id = $1",
        )
        .bind(&operation_id)
        .fetch_optional(&mut *tx)
        .await
        {
            Ok(current) => current,
            Err(error) => {
                let _ = tx.rollback().await;
                return storage_failure(&state, &request_id.0, &error);
            }
        };
        let Some((status, already, kind, params_json)) = current else {
            let _ = tx.rollback().await;
            return (
                StatusCode::NOT_FOUND,
                Json(ApiErrorBody::with_fields(
                    "operation_not_found",
                    "unknown Operation",
                    &request_id.0,
                    vec!["operationId".to_owned()],
                )),
            )
                .into_response();
        };
        if !matches!(status.as_str(), "queued" | "running") || already == 1 {
            let _ = tx.rollback().await;
            return (
                StatusCode::CONFLICT,
                Json(ApiErrorBody::with_fields(
                    "operation_not_cancellable",
                    "only queued or running Operations can be cancelled",
                    &request_id.0,
                    vec!["operationId".to_owned(), "status".to_owned()],
                )),
            )
                .into_response();
        }
        let queued = status == operations::STATUS_QUEUED;
        let new_status = if queued {
            operations::STATUS_CANCELLED
        } else {
            operations::STATUS_RUNNING
        };
        let finished_at = if queued { Some(&now) } else { None };
        // A cleanup cancelled while queued is terminal before any worker sees it and
        // it had a recorded plan of work, so the Server accounts for that plan here.
        // Every other kind keeps its result empty: a run that never started produced
        // no outcome, and inventing one would be read back as a result it did produce
        // (`doctor::last_run` treats a non-null result as a diagnostic report). A
        // running Operation keeps its result empty too (COALESCE) until its worker
        // stops at the next safe checkpoint and records the partial release.
        let stopped_work = if queued && kind == operations::KIND_RETENTION_RUN {
            let params: Value = serde_json::from_str(&params_json).unwrap_or(Value::Null);
            let result = crate::retention::queued_run_cancellation(&params);
            serde_json::to_string(&crate::redaction::redact_json_value(&result)).ok()
        } else {
            None
        };
        let updated = match sqlx::query(
            "UPDATE operations SET cancel_requested = 1, status = $1, result_json = COALESCE(result_json, $2), finished_at = COALESCE(finished_at, $3) WHERE operation_id = $4 AND status = $5 AND cancel_requested = 0",
        )
        .bind(new_status)
        .bind(stopped_work)
        .bind(finished_at)
        .bind(&operation_id)
        .bind(&status)
        .execute(&mut *tx)
        .await
        {
            Ok(updated) => updated,
            Err(error) => {
                let _ = tx.rollback().await;
                return storage_failure(&state, &request_id.0, &error);
            }
        };
        if updated.rows_affected() == 1 {
            cancelled_status = Some(new_status);
            break;
        }
        if !(queued && attempt == 0) {
            break;
        }
    }
    let Some(new_status) = cancelled_status else {
        let _ = tx.rollback().await;
        return (
            StatusCode::CONFLICT,
            Json(ApiErrorBody::with_fields(
                "operation_not_cancellable",
                "only queued or running Operations can be cancelled",
                &request_id.0,
                vec!["operationId".to_owned(), "status".to_owned()],
            )),
        )
            .into_response();
    };
    let audit_event_id = match crate::auth::insert_audit_event(
        &mut *tx,
        Some(&principal.0.user_id),
        "operation_cancelled",
        "operation",
        &operation_id,
        Some(&serde_json::json!({ "status": new_status })),
    )
    .await
    {
        Ok(id) => id,
        Err(error) => {
            let _ = tx.rollback().await;
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    if let Err(error) = tx.commit().await {
        return storage_failure(&state, &request_id.0, &error);
    }
    state
        .admin_realtime()
        .publish(AdminResource::Operations, Some(&operation_id));
    let detail = match load_operation_detail(state.db().pool(), &operation_id).await {
        Ok(Some(detail)) => detail,
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
        Ok(None) => {
            return mutation_error(
                &request_id.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "Server database is unavailable",
            );
        }
    };
    Json(OperationMutationResponse {
        operation: detail,
        audit_event_id,
    })
    .into_response()
}

// ---------------------------------------------------------------------------
// Retention
// ---------------------------------------------------------------------------

/// Retention policies with their safety bounds, the protected state list,
/// and the most recent retention run.
#[utoipa::path(
    get,
    path = "/api/admin/v1/retention",
    tag = "admin",
    responses((status = 200, body = RetentionOverview), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn retention_overview(
    State(state): State<AppState>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    if let Err(error) = crate::retention::ensure_seeded(state.db().pool()).await {
        return storage_failure(&state, &request_id.0, &error);
    }
    let policies = match crate::retention::list_policies(state.db().pool()).await {
        Ok(policies) => policies,
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let last_run = match last_operation_of_kind(state.db().pool(), "retention_run").await {
        Ok(run) => run,
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    // Only a preview that still binds is replayed: an expired or superseded one
    // would let a reloaded page execute estimates nobody can see.
    let preview = match crate::retention::latest_live_preview(
        state.db().pool(),
        crate::auth::now_utc(),
    )
    .await
    {
        Ok(preview) => preview.as_ref().map(preview_dto),
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let dto = RetentionOverview {
        policies: policies
            .into_iter()
            .map(|policy| {
                let catalog = crate::retention::catalog_family(&policy.family);
                RetentionPolicyDto {
                    label: catalog
                        .map(|entry| entry.label.to_owned())
                        .unwrap_or_else(|| policy.family.clone()),
                    default_days: catalog.map(|entry| entry.default_days).unwrap_or(0),
                    policy_version: crate::retention::policy_version(
                        &policy.family,
                        policy.retention_days,
                        &policy.updated_at,
                    ),
                    family: policy.family,
                    retention_days: policy.retention_days,
                    min_days: policy.min_days,
                    max_days: policy.max_days,
                    supported: policy.supported,
                    enabled: policy.enabled,
                    updated_at: policy.updated_at,
                    updated_by: policy.updated_by,
                }
            })
            .collect(),
        protected_state: crate::retention::protected_state_notes()
            .into_iter()
            .map(str::to_owned)
            .collect(),
        last_run,
        preview,
    };
    Json(dto).into_response()
}

/// Project a stored preview for the Admin surface. The frozen targets stay
/// Server-side: the Owner reviews families, cutoffs, and estimates only.
fn preview_dto(preview: &crate::retention::RetentionPreview) -> RetentionPreviewDto {
    RetentionPreviewDto {
        preview_id: preview.preview_id.clone(),
        created_at: preview.created_at.clone(),
        created_by: preview.created_by.clone(),
        expires_at: preview.expires_at.clone(),
        policy_version: preview.policy_version.clone(),
        scope: preview.scope.clone(),
        families: preview
            .families
            .iter()
            .map(|family| RetentionPreviewFamily {
                family: family.family.clone(),
                retention_days: family.retention_days,
                policy_version: family.policy_version.clone(),
                cutoff: family.cutoff.clone(),
                estimated_rows: family.estimated_rows,
            })
            .collect(),
        skipped: preview
            .skipped
            .iter()
            .map(|skip| RetentionPreviewSkip {
                family: skip.family.clone(),
                code: skip.code.clone(),
                message: skip.message.clone(),
            })
            .collect(),
        estimated_rows: preview.estimated_rows,
        notes: crate::retention::preview_notes()
            .into_iter()
            .map(str::to_owned)
            .collect(),
        protected_state: crate::retention::protected_state_notes()
            .into_iter()
            .map(str::to_owned)
            .collect(),
    }
}

/// Read-only impact preview for a proposed retention value. Never writes
/// and never audits; the edit form calls this before typed confirmation.
#[utoipa::path(
    post,
    path = "/api/admin/v1/retention/impact",
    tag = "admin",
    request_body = RetentionImpactRequest,
    responses((status = 200, body = RetentionImpact), (status = 400, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn retention_impact(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, true) {
        return response;
    }
    let request: RetentionImpactRequest =
        match crate::http::admin::parse_json_body(&body, &request_id.0) {
            Ok(request) => request,
            Err(response) => return *response,
        };
    let Some(catalog) = crate::retention::catalog_family(&request.family) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorBody::with_fields(
                "invalid_query",
                "unknown retention family",
                &request_id.0,
                vec!["family".to_owned()],
            )),
        )
            .into_response();
    };
    // Preview is read-only but still safety-bounded: an out-of-bounds value
    // can never be applied, so the Server refuses to estimate for it.
    if let Err(message) =
        crate::retention::validate_policy_days(&request.family, request.retention_days)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorBody::with_fields_message(
                "retention_out_of_bounds",
                message,
                &request_id.0,
                vec!["family".to_owned(), "retentionDays".to_owned()],
            )),
        )
            .into_response();
    }
    let unsupported = !catalog.supported;
    let mut notes = Vec::new();
    if unsupported {
        notes.push(
            "this family is not produced in the current phase; no rows can be removed".to_owned(),
        );
    }
    let (estimated_rows, unsupported) = match crate::retention::estimate_impact(
        state.db().pool(),
        &request.family,
        request.retention_days,
        crate::auth::now_utc(),
    )
    .await
    {
        Ok((rows, unsupported)) => (Some(rows), unsupported),
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    Json(RetentionImpact {
        family: request.family.clone(),
        retention_days: request.retention_days,
        estimated_rows: if unsupported { None } else { estimated_rows },
        unsupported,
        bounds: RetentionBounds {
            min_days: catalog.min_days,
            max_days: catalog.max_days,
        },
        notes,
    })
    .into_response()
}

/// Update one retention policy within its fixed safety bounds. Audited and
/// applied immediately; retention execution stays batched and protected.
#[utoipa::path(
    put,
    path = "/api/admin/v1/retention/policies/{family}",
    tag = "admin",
    request_body = RetentionPolicyUpdateRequest,
    responses((status = 200, body = RetentionPolicyMutationResponse), (status = 400, body = crate::http::ApiErrorBody), (status = 404, body = crate::http::ApiErrorBody), (status = 409, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn update_retention_policy(
    State(state): State<AppState>,
    Path(family): Path<String>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, true) {
        return response;
    }
    let request: RetentionPolicyUpdateRequest =
        match crate::http::admin::parse_json_body(&body, &request_id.0) {
            Ok(request) => request,
            Err(response) => return *response,
        };
    let Some(catalog) = crate::retention::catalog_family(&family) else {
        return (
            StatusCode::NOT_FOUND,
            Json(ApiErrorBody::with_fields(
                "retention_family_not_found",
                "unknown retention family",
                &request_id.0,
                vec!["family".to_owned()],
            )),
        )
            .into_response();
    };
    if let Err(message) = crate::retention::validate_policy_days(&family, request.retention_days) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorBody::with_fields_message(
                "retention_out_of_bounds",
                message,
                &request_id.0,
                vec!["family".to_owned(), "retentionDays".to_owned()],
            )),
        )
            .into_response();
    }
    let mut tx = match crate::database::begin(state.db().pool()).await {
        Ok(tx) => tx,
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let before: Option<(i64, String)> = match sqlx::query_as(
        "SELECT retention_days, updated_at FROM retention_policies WHERE family = $1",
    )
    .bind(&family)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(before) => before,
        Err(error) => {
            let _ = tx.rollback().await;
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let Some((before_days, before_updated_at)) = before else {
        let _ = tx.rollback().await;
        return (
            StatusCode::NOT_FOUND,
            Json(ApiErrorBody::with_fields(
                "retention_family_not_found",
                "unknown retention family",
                &request_id.0,
                vec!["family".to_owned()],
            )),
        )
            .into_response();
    };
    // Optimistic concurrency, the Alerts convention: the exact value the
    // Operator read and previewed is the only value this write may replace.
    let version_conflict = || {
        (
            StatusCode::CONFLICT,
            Json(ApiErrorBody::with_fields(
                "retention_policy_version_conflict",
                "the policy changed since it was read; reload the current value and preview again",
                &request_id.0,
                vec!["expectedPolicyVersion".to_owned()],
            )),
        )
            .into_response()
    };
    if crate::retention::policy_version(&family, before_days, &before_updated_at)
        != request.expected_policy_version
    {
        let _ = tx.rollback().await;
        return version_conflict();
    }
    let now = crate::auth::format_rfc3339(crate::auth::now_utc());
    let updated = match sqlx::query(
        "UPDATE retention_policies SET retention_days = $1, enabled = 1, updated_at = $2, updated_by = $3 WHERE family = $4 AND retention_days = $5 AND updated_at = $6",
    )
    .bind(request.retention_days)
    .bind(&now)
    .bind(&principal.0.user_id)
    .bind(&family)
    .bind(before_days)
    .bind(&before_updated_at)
    .execute(&mut *tx)
    .await
    {
        Ok(updated) => updated,
        Err(error) => {
            let _ = tx.rollback().await;
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    if updated.rows_affected() == 0 {
        let _ = tx.rollback().await;
        return version_conflict();
    }
    let audit_event_id = match crate::auth::insert_audit_event(
        &mut *tx,
        Some(&principal.0.user_id),
        "retention_policy_updated",
        "retention_policy",
        &family,
        Some(&serde_json::json!({
            "beforeDays": before_days,
            "afterDays": request.retention_days,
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
    if let Err(error) = tx.commit().await {
        return storage_failure(&state, &request_id.0, &error);
    }
    state
        .admin_realtime()
        .publish(AdminResource::Retention, None::<String>);
    let policies = match crate::retention::list_policies(state.db().pool()).await {
        Ok(policies) => policies,
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let Some(policy) = policies.into_iter().find(|policy| policy.family == family) else {
        return mutation_error(
            &request_id.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "Server database is unavailable",
        );
    };
    Json(RetentionPolicyMutationResponse {
        policy: RetentionPolicyDto {
            label: catalog.label.to_owned(),
            default_days: catalog.default_days,
            policy_version: crate::retention::policy_version(
                &policy.family,
                policy.retention_days,
                &policy.updated_at,
            ),
            family: policy.family,
            retention_days: policy.retention_days,
            min_days: policy.min_days,
            max_days: policy.max_days,
            supported: policy.supported,
            enabled: policy.enabled,
            updated_at: policy.updated_at,
            updated_by: policy.updated_by,
        },
        audit_event_id,
    })
    .into_response()
}

/// Compose a bound impact preview. Read-only with respect to retained data and
/// therefore never audited; the returned id is the only thing a run accepts, so
/// the estimates the Owner reviewed are the estimates that execute.
#[utoipa::path(
    post,
    path = "/api/admin/v1/retention/preview",
    tag = "admin",
    request_body = RetentionPreviewRequest,
    responses((status = 200, body = RetentionPreviewDto), (status = 400, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn retention_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, true) {
        return response;
    }
    let request: RetentionPreviewRequest =
        match crate::http::admin::parse_json_body(&body, &request_id.0) {
            Ok(request) => request,
            Err(response) => return *response,
        };
    match crate::retention::create_preview(
        state.db().pool(),
        &principal.0.user_id,
        request.families,
        crate::auth::now_utc(),
    )
    .await
    {
        Ok(preview) => Json(preview_dto(&preview)).into_response(),
        Err(crate::retention::PreviewError::InvalidScope(message)) => (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorBody::with_fields_message(
                "invalid_query",
                message,
                &request_id.0,
                vec!["families".to_owned()],
            )),
        )
            .into_response(),
        Err(crate::retention::PreviewError::Database(error)) => {
            storage_failure(&state, &request_id.0, &error)
        }
        Err(_) => mutation_error(
            &request_id.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "Server database is unavailable",
        ),
    }
}

/// Why a preview stopped binding, joined for the Operator: the reasons are
/// Server-composed family names with fixed wording, already truncated.
fn preview_stale_message(reasons: &[String]) -> String {
    format!(
        "the retention preview no longer matches the current policies ({}); compose a new preview",
        reasons.join("; ")
    )
}

/// Queue a retention run for a confirmed preview. Returns immediately with the
/// Operation reference; the worker executes the frozen plan in bounded batches.
#[utoipa::path(
    post,
    path = "/api/admin/v1/retention/run",
    tag = "admin",
    request_body = RetentionRunRequest,
    responses((status = 200, body = RetentionRunResponse), (status = 400, body = crate::http::ApiErrorBody), (status = 404, body = crate::http::ApiErrorBody), (status = 409, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn retention_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, true) {
        return response;
    }
    let request: RetentionRunRequest =
        match crate::http::admin::parse_json_body(&body, &request_id.0) {
            Ok(request) => request,
            Err(response) => return *response,
        };
    // The command identity is validated before any work: a blank or oversized
    // requestId can never be recorded, so refusing it early keeps the ledger
    // keys bounded and the browser's retry meaningful.
    if !operations::validate_request_id(&request.request_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorBody::with_fields(
                "operation_request_id_invalid",
                "a non-blank requestId of at most 128 characters is required",
                &request_id.0,
                vec!["requestId".to_owned()],
            )),
        )
            .into_response();
    }
    // Story 39: an identity that already recorded a command is answered before
    // this request is treated as a new execution. A retry of an accepted
    // confirmation must reconcile to the run it recorded even if the preview has
    // expired or its policy has moved since - otherwise the page would report
    // "nothing was queued" about work that already happened.
    let fingerprint =
        operations::request_intent_fingerprint(operations::KIND_RETENTION_RUN, &request.preview_id);
    match operations::replay_recorded_command(
        state.db().pool(),
        operations::KIND_RETENTION_RUN,
        &request.request_id,
        &fingerprint,
    )
    .await
    {
        Ok(Some(operations::QueueOutcome::Replayed {
            operation_id,
            audit_event_id,
        })) => {
            return retention_run_response(
                &state,
                &request_id,
                &request.request_id,
                operation_id,
                audit_event_id,
                true,
            )
            .await;
        }
        Ok(Some(operations::QueueOutcome::RequestConflict { operation_id })) => {
            return (
                StatusCode::CONFLICT,
                Json(ApiErrorBody::with_fields_message(
                    "operation_request_id_conflict",
                    format!(
                        "this requestId was already used for retention run {operation_id}; compose a new preview to confirm new work"
                    ),
                    &request_id.0,
                    vec!["requestId".to_owned()],
                )),
            )
                .into_response();
        }
        Ok(_) => {}
        Err(operations::OperationError::Sqlx(error)) => {
            return storage_failure(&state, &request_id.0, &error);
        }
        Err(_) => {
            return mutation_error(
                &request_id.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "Server database is unavailable",
            );
        }
    }
    // The run executes the plan the preview froze, re-validated here: a policy
    // or scope change since the estimates were shown becomes a conflict instead
    // of a different deletion set.
    let preview = match crate::retention::load_preview_for_run(
        state.db().pool(),
        &request.preview_id,
        crate::auth::now_utc(),
    )
    .await
    {
        Ok(crate::retention::PreviewLoad::Ready(preview)) => preview,
        Ok(crate::retention::PreviewLoad::NotFound) => {
            return (
                StatusCode::NOT_FOUND,
                Json(ApiErrorBody::with_fields(
                    "retention_preview_not_found",
                    "the confirmed retention preview does not exist or has expired; compose a new preview",
                    &request_id.0,
                    vec!["previewId".to_owned()],
                )),
            )
                .into_response();
        }
        Ok(crate::retention::PreviewLoad::Stale(reasons)) => {
            return (
                StatusCode::CONFLICT,
                Json(ApiErrorBody::with_fields_message(
                    "retention_preview_stale",
                    preview_stale_message(&reasons),
                    &request_id.0,
                    vec!["previewId".to_owned()],
                )),
            )
                .into_response();
        }
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let plan = crate::retention::preview_plan(&preview);
    let params = serde_json::json!({
        "previewId": preview.preview_id,
        "previewPolicyVersion": preview.policy_version,
        "skippedWarnings": preview.skipped,
        "plan": plan,
    });
    // One confirmation authorizes one cleanup. The preview is the intent: a
    // repeat of this command - a doubled click, a second tab with its own
    // requestId, a retry after a lost response - reconciles to the recorded run
    // instead of releasing the same history twice.
    match operations::create_operation_once(
        state.db().pool(),
        operations::KIND_RETENTION_RUN,
        &params,
        &request.request_id,
        &fingerprint,
        &principal.0.user_id,
        "retention_started",
    )
    .await
    {
        Ok(operations::QueueOutcome::Queued {
            operation_id,
            audit_event_id,
        }) => {
            retention_run_response(
                &state,
                &request_id,
                &request.request_id,
                operation_id,
                audit_event_id,
                false,
            )
            .await
        }
        Ok(operations::QueueOutcome::Replayed {
            operation_id,
            audit_event_id,
        }) => {
            retention_run_response(
                &state,
                &request_id,
                &request.request_id,
                operation_id,
                audit_event_id,
                true,
            )
            .await
        }
        Ok(operations::QueueOutcome::AlreadyOpen { operation_id }) => (
            StatusCode::CONFLICT,
            Json(ApiErrorBody::with_fields_message(
                "retention_run_in_progress",
                format!(
                    "retention run {operation_id} is already queued or running; read its recorded outcome instead of queueing a second cleanup"
                ),
                &request_id.0,
                vec!["previewId".to_owned()],
            )),
        )
            .into_response(),
        Ok(operations::QueueOutcome::RequestConflict { operation_id }) => (
            StatusCode::CONFLICT,
            Json(ApiErrorBody::with_fields_message(
                "operation_request_id_conflict",
                format!(
                    "this requestId was already used for retention run {operation_id}; compose a new preview to confirm new work"
                ),
                &request_id.0,
                vec!["requestId".to_owned()],
            )),
        )
            .into_response(),
        Err(operations::OperationError::Sqlx(error)) => {
            storage_failure(&state, &request_id.0, &error)
        }
        Err(_) => mutation_error(
            &request_id.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "Server database is unavailable",
        ),
    }
}

/// Respond to a queued or replayed retention run with the identity the Server
/// keyed it by, so the browser can retry the same command and be recognised
/// instead of queueing a second cleanup.
async fn retention_run_response(
    state: &AppState,
    http_request_id: &RequestId,
    command_request_id: &str,
    operation_id: String,
    audit_event_id: i64,
    deduplicated: bool,
) -> Response {
    state
        .admin_realtime()
        .publish(AdminResource::Operations, Some(&operation_id));
    match load_operation_detail(state.db().pool(), &operation_id).await {
        Ok(Some(operation)) => Json(RetentionRunResponse {
            operation,
            audit_event_id,
            request_id: command_request_id.to_owned(),
            deduplicated,
        })
        .into_response(),
        Err(error) => storage_failure(state, &http_request_id.0, &error),
        Ok(None) => mutation_error(
            &http_request_id.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "Server database is unavailable",
        ),
    }
}

fn redact_backup_filename(filename: String) -> String {
    crate::redaction::redact_sensitive(&filename)
}

/// List backup artifacts with sanitized metadata only (file base name,
/// size, checksum, schema, Server version, timestamps, verification).
#[utoipa::path(
    get,
    path = "/api/admin/v1/backups",
    tag = "admin",
    responses((status = 200, body = Vec<BackupArtifactSummary>), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn backups_list(
    State(state): State<AppState>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    let rows = sqlx::query_as::<_, (String, String, i64, String, i64, String, String, Option<String>, Option<String>, String, Option<String>, Option<String>, Option<String>)>(
        "SELECT artifact_id, filename, bytes, sha256, schema_version, server_version, created_at, data_range_min, data_range_max, verification, verified_at, create_operation_id, verify_operation_id FROM backup_artifacts ORDER BY created_at DESC, artifact_id DESC",
    )
    .fetch_all(state.db().pool())
    .await;
    let items = match rows {
        Ok(rows) => rows
            .into_iter()
            .map(
                |(
                    artifact_id,
                    filename,
                    bytes,
                    sha256,
                    schema_version,
                    server_version,
                    created_at,
                    data_range_min,
                    data_range_max,
                    verification,
                    verified_at,
                    create_operation_id,
                    verify_operation_id,
                )| {
                    BackupArtifactSummary {
                        artifact_id,
                        filename: redact_backup_filename(filename),
                        bytes,
                        sha256,
                        schema_version,
                        server_version,
                        created_at,
                        data_range_min,
                        data_range_max,
                        verification,
                        verified_at,
                        create_operation_id,
                        verify_operation_id,
                    }
                },
            )
            .collect::<Vec<_>>(),
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    Json(items).into_response()
}

/// Backup artifact detail. Database contents are never exposed; only the
/// sanitized manifest metadata plus the verification outcome.
#[utoipa::path(
    get,
    path = "/api/admin/v1/backups/{artifact_id}",
    tag = "admin",
    responses((status = 200, body = BackupArtifactDetail), (status = 404, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn backup_artifact_detail(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    let row = sqlx::query_as::<_, (String, String, i64, String, i64, String, String, Option<String>, Option<String>, String, Option<String>, Option<String>, Option<String>, Option<String>)>(
        "SELECT artifact_id, filename, bytes, sha256, schema_version, server_version, created_at, data_range_min, data_range_max, verification, verified_at, create_operation_id, verification_error, verify_operation_id FROM backup_artifacts WHERE artifact_id = $1",
    )
    .bind(&artifact_id)
    .fetch_optional(state.db().pool())
    .await;
    match row {
        Ok(Some((
            artifact_id,
            filename,
            bytes,
            sha256,
            schema_version,
            server_version,
            created_at,
            data_range_min,
            data_range_max,
            verification,
            verified_at,
            create_operation_id,
            verification_error,
            verify_operation_id,
        ))) => Json(BackupArtifactDetail {
            artifact: BackupArtifactSummary {
                artifact_id,
                filename: redact_backup_filename(filename),
                bytes,
                sha256,
                schema_version,
                server_version,
                created_at,
                data_range_min,
                data_range_max,
                verification,
                verified_at,
                create_operation_id,
                verify_operation_id,
            },
            verification_error: verification_error
                .map(|message| crate::redaction::redact_sensitive(&message)),
        })
        .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(ApiErrorBody::with_fields(
                "backup_artifact_not_found",
                "unknown backup artifact",
                &request_id.0,
                vec!["artifactId".to_owned()],
            )),
        )
            .into_response(),
        Err(error) => storage_failure(&state, &request_id.0, &error),
    }
}

/// Queue a backup verification (checksum, read-only integrity, schema).
/// A failed verification never deletes the artifact or any previous one.
#[utoipa::path(
    post,
    path = "/api/admin/v1/backups/{artifact_id}/verify",
    tag = "admin",
    responses((status = 200, body = OperationMutationResponse), (status = 404, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn backup_verify(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, false) {
        return response;
    }
    let exists: Option<(String,)> =
        match sqlx::query_as("SELECT artifact_id FROM backup_artifacts WHERE artifact_id = $1")
            .bind(&artifact_id)
            .fetch_optional(state.db().pool())
            .await
        {
            Ok(exists) => exists,
            Err(error) => return storage_failure(&state, &request_id.0, &error),
        };
    if exists.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(ApiErrorBody::with_fields(
                "backup_artifact_not_found",
                "unknown backup artifact",
                &request_id.0,
                vec!["artifactId".to_owned()],
            )),
        )
            .into_response();
    }
    queue_operation(
        &state,
        &principal,
        &request_id,
        operations::KIND_BACKUP_VERIFY,
        &serde_json::json!({ "artifactId": artifact_id }),
        "backup_verify_started",
    )
    .await
}

// ---------------------------------------------------------------------------
// Restore (issue #51)
// ---------------------------------------------------------------------------

/// A Restore identity read that failed is never an unknown artifact. Database
/// failures keep their storage classification; any other failure is logged and
/// answered as an unreadable artifact, never as a 404.
#[track_caller]
fn restore_artifact_read_failure(
    state: &AppState,
    request_id: &str,
    error: crate::restore::RestoreError,
) -> Response {
    match &error {
        crate::restore::RestoreError::Sqlx(failure)
        | crate::restore::RestoreError::Operation(crate::operations::OperationError::Sqlx(
            failure,
        )) => storage_failure(state, request_id, failure),
        crate::restore::RestoreError::Database(failure) => match failure.as_sqlx() {
            Some(failure) => storage_failure(state, request_id, failure),
            None => {
                tracing::error!(error = %failure, "restore artifact identity read failed");
                mutation_error(
                    request_id,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "restore_unavailable",
                    "backup artifact could not be read",
                )
            }
        },
        _ => {
            tracing::error!(error = %error, "restore artifact identity read failed");
            mutation_error(
                request_id,
                StatusCode::SERVICE_UNAVAILABLE,
                "restore_unavailable",
                "backup artifact could not be read",
            )
        }
    }
}

/// Read-only Restore validation: identity selection plus fresh checksum,
/// integrity, and schema-compatibility verification of the artifact file.
/// Never writes and never audits; the restore page calls this before the
/// typed confirmation. Validation outcomes are part of the 200 response;
/// HTTP errors are reserved for unknown artifacts and missing capability.
#[utoipa::path(
    post,
    path = "/api/admin/v1/restore/validate",
    tag = "admin",
    request_body = RestoreValidateRequest,
    responses((status = 200, body = RestoreValidation), (status = 404, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn restore_validate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, true) {
        return response;
    }
    let request: RestoreValidateRequest =
        match crate::http::admin::parse_json_body(&body, &request_id.0) {
            Ok(request) => request,
            Err(response) => return *response,
        };
    let identity =
        match crate::restore::load_identity(state.db().pool(), &request.artifact_id).await {
            Ok(Some(identity)) => identity,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(ApiErrorBody::with_fields(
                        "restore_artifact_not_found",
                        "unknown backup artifact",
                        &request_id.0,
                        vec!["artifactId".to_owned()],
                    )),
                )
                    .into_response();
            }
            Err(error) => {
                return restore_artifact_read_failure(&state, &request_id.0, error);
            }
        };
    let Some(backup_dir) = state.backup_dir().map(|path| path.to_path_buf()) else {
        return mutation_error(
            &request_id.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "restore_unavailable",
            "no backup directory is configured; set backup_dir in server.toml",
        );
    };
    let outcome = match crate::restore::validated_artifact_path(&backup_dir, &identity.filename) {
        Ok(path) => {
            crate::restore::check_artifact(
                &path,
                &identity.sha256,
                identity.schema_version,
                crate::database::SERVER_SCHEMA_VERSION,
            )
            .await
        }
        Err(error) => Err(error),
    };
    let (error, message) = match outcome {
        Ok(()) => (None, None),
        Err(crate::restore::RestoreError::Domain { code, message }) => {
            (Some(code.to_owned()), Some(message))
        }
        Err(other) => (
            Some(crate::restore::ERROR_IO.to_owned()),
            Some(crate::redaction::redact_sensitive(&other.to_string())),
        ),
    };
    // Checks run in order and short-circuit: a check that was never reached
    // is reported as `None`, never as a passing result.
    let (checksum_ok, integrity_ok, schema_compatible) = match error.as_deref() {
        None => (Some(true), Some(true), Some(true)),
        Some(crate::restore::ERROR_CHECKSUM) => (Some(false), None, None),
        Some(crate::restore::ERROR_INTEGRITY) => (Some(true), Some(false), None),
        Some(crate::restore::ERROR_SCHEMA) => (Some(true), Some(true), Some(false)),
        _ => (None, None, None),
    };
    Json(RestoreValidation {
        artifact_id: identity.artifact_id,
        filename: redact_backup_filename(identity.filename),
        bytes: identity.bytes,
        schema_version: identity.schema_version,
        server_version: identity.server_version,
        created_at: identity.created_at,
        checksum_ok,
        integrity_ok,
        schema_compatible,
        current_schema_version: crate::database::SERVER_SCHEMA_VERSION,
        error,
        message: message.map(|value| crate::redaction::redact_sensitive(&value)),
    })
    .into_response()
}

/// Queue the highest-risk Restore Operation. The workflow requires backup
/// identity selection, checksum/schema validation (see `restore/validate`),
/// and this typed confirmation (the artifact file base name). The worker
/// re-validates everything and then refuses while the Server is running
/// (`restore_requires_stopped_server`): the current database stays
/// authoritative and the failure is recoverable through REST.
#[utoipa::path(
    post,
    path = "/api/admin/v1/restore",
    tag = "admin",
    request_body = RestoreSubmitRequest,
    responses((status = 200, body = OperationMutationResponse), (status = 400, body = crate::http::ApiErrorBody), (status = 404, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn restore_submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, true) {
        return response;
    }
    let request: RestoreSubmitRequest =
        match crate::http::admin::parse_json_body(&body, &request_id.0) {
            Ok(request) => request,
            Err(response) => return *response,
        };
    let identity =
        match crate::restore::load_identity(state.db().pool(), &request.artifact_id).await {
            Ok(Some(identity)) => identity,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(ApiErrorBody::with_fields(
                        "restore_artifact_not_found",
                        "unknown backup artifact",
                        &request_id.0,
                        vec!["artifactId".to_owned()],
                    )),
                )
                    .into_response();
            }
            Err(error) => {
                return restore_artifact_read_failure(&state, &request_id.0, error);
            }
        };
    if !crate::restore::confirmation_matches(&request.confirmation, &identity.filename) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorBody::with_fields_message(
                "restore_confirmation_mismatch",
                "the typed confirmation must equal the backup file name".to_owned(),
                &request_id.0,
                vec!["artifactId".to_owned(), "confirmation".to_owned()],
            )),
        )
            .into_response();
    }
    queue_operation(
        &state,
        &principal,
        &request_id,
        operations::KIND_RESTORE,
        &serde_json::json!({
            "artifactId": request.artifact_id,
            "confirmation": request.confirmation,
        }),
        "restore_started",
    )
    .await
}

// ---------------------------------------------------------------------------
// Doctor
// ---------------------------------------------------------------------------

/// The most recent read-only Doctor report (previous diagnostic results
/// survive failed runs), the single run still queued or running when one
/// exists, and the checks of the stored report.
#[utoipa::path(
    get,
    path = "/api/admin/v1/doctor",
    tag = "admin",
    responses((status = 200, body = DoctorOverview), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn doctor_overview(
    State(state): State<AppState>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    let last_run = match crate::doctor::last_run(&state).await {
        Ok(last_run) => last_run,
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let current_run = match crate::doctor::current_run(&state).await {
        Ok(current_run) => current_run,
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let (summary, checks) = match last_run {
        Some((operation_id, result)) => {
            let summary = match load_operation_summary(state.db().pool(), &operation_id).await {
                Ok(Some(summary)) => summary,
                Err(error) => {
                    return storage_failure(&state, &request_id.0, &error);
                }
                Ok(None) => {
                    return mutation_error(
                        &request_id.0,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "unavailable",
                        "Server database is unavailable",
                    );
                }
            };
            let checks: Vec<DoctorCheckDto> = crate::doctor::checks_from_result(result.as_deref())
                .into_iter()
                .filter_map(|check| serde_json::from_value(check).ok())
                .collect();
            (Some(summary), checks)
        }
        None => (None, Vec::new()),
    };
    // The run that has not reached a terminal state yet, so a refresh during a
    // run shows queued or running instead of only the previous report.
    let current_run = match current_run {
        Some(operation_id) => {
            match load_operation_summary(state.db().pool(), &operation_id).await {
                Ok(summary) => summary,
                Err(error) => {
                    return storage_failure(&state, &request_id.0, &error);
                }
            }
        }
        None => None,
    };
    Json(DoctorOverview {
        last_run: summary,
        current_run,
        checks,
    })
    .into_response()
}

/// Queue a read-only Doctor run. Doctor never auto-fixes, deletes,
/// migrates, or rotates secrets.
#[utoipa::path(
    post,
    path = "/api/admin/v1/doctor",
    tag = "admin",
    responses((status = 200, body = OperationMutationResponse), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn doctor_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    if let Some(response) = mutation_guard(&headers, &principal, state.auth(), &request_id, false) {
        return response;
    }
    queue_operation(
        &state,
        &principal,
        &request_id,
        operations::KIND_DOCTOR_RUN,
        &serde_json::json!({}),
        "doctor_started",
    )
    .await
}

// ---------------------------------------------------------------------------
// Capacity and low-space protection
// ---------------------------------------------------------------------------

/// One measurement of the filesystem that holds the Server state.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CapacitySampleDto {
    /// The directory that was measured.
    pub mount_path: String,
    /// The filesystem size in bytes.
    pub total_bytes: u64,
    /// The bytes still available to the Server user.
    pub available_bytes: u64,
}

/// One series whose optional history lost readings while protection was active.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CapacitySkippedSeriesDto {
    /// Either "node" or "host".
    pub scope_kind: String,
    /// The node or agent identity the series belongs to.
    pub scope_key: String,
    /// The optional metric that was skipped.
    pub metric: String,
    /// The series' dimension: the mount path of a Host storage series, empty for
    /// every series an owner and metric identify on their own. Two mounts of one
    /// Host are two series, so their losses are counted apart rather than merged.
    pub dimension: String,
    /// How many readings this series counted as skipped. Counting follows the
    /// recorded high-water mark, so an accepted Report retry that re-sends the
    /// newest reading is never a second lost sample and the number never
    /// claims more losses than the series accounted for.
    pub skipped_count: i64,
    /// The first skipped observation, in RFC 3339.
    pub first_skipped_at: String,
    /// The most recent skipped observation, in RFC 3339.
    pub last_skipped_at: String,
}

/// One protection interval: why it opened, what was skipped, and, once the
/// filesystem recovered, the measurement that closed it.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CapacityIntervalDto {
    pub interval_id: String,
    pub source_mount: String,
    pub started_at: String,
    pub started_reason: String,
    pub opened_total_bytes: u64,
    pub opened_available_bytes: u64,
    pub pause_below_bytes: u64,
    pub resume_above_bytes: u64,
    /// Null while protection is still active.
    pub ended_at: Option<String>,
    /// "resumed" or "protection_disabled", null while active.
    pub ended_reason: Option<String>,
    pub resumed_total_bytes: Option<u64>,
    pub resumed_available_bytes: Option<u64>,
    pub updated_at: String,
    /// Optional readings counted as skipped during this interval, every series
    /// together. Recorded synchronization and consensus states are optional
    /// readings too, so they are counted here beside the metric samples.
    pub skipped_sample_count: i64,
    /// How many series counted at least one skipped reading.
    pub skipped_series_total: i64,
    /// The series that skipped the most readings, bounded.
    pub skipped_series: Vec<CapacitySkippedSeriesDto>,
}

/// Capacity visibility and low-space protection state for Operations.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CapacityOverview {
    pub enabled: bool,
    pub protected: bool,
    /// Set when the Storage Backend has no capacity surface at all, so the
    /// Operator reads "does not apply" instead of "disabled". Null on the
    /// SQLite backend, where the policy is meaningful even when it is off.
    pub not_applicable_reason: Option<String>,
    /// Null when the policy is disabled, because nothing is invented in its place.
    pub pause_below_bytes: Option<u64>,
    pub resume_above_bytes: Option<u64>,
    pub sample_interval_seconds: u64,
    /// The configuration file the policy was read from.
    pub policy_origin: Option<String>,
    /// The directory that is measured, null when it cannot be resolved.
    pub mount_path: Option<String>,
    /// The newest successful measurement. It is retained as the last good one
    /// when a later sampling attempt fails, so it explains the current
    /// protection decision rather than proving the filesystem is measurable.
    pub sample: Option<CapacitySampleDto>,
    /// When the newest successful measurement was taken.
    pub sampled_at: Option<String>,
    /// Set when the most recent sampling attempt failed, while the last good
    /// measurement above is retained.
    pub sampling_error: Option<String>,
    /// Set when a protection transition could not be recorded durably.
    pub transition_error: Option<String>,
    pub active_interval_id: Option<String>,
    pub recent_intervals: Vec<CapacityIntervalDto>,
}

/// Capacity and low-space protection state (design section 11.4).
///
/// Read-only: it never changes the policy and never deletes anything. It
/// samples the filesystem before answering so the Operator sees the current
/// disk instead of one cadence old, and it records a transition with the same
/// bookkeeping the sampling worker performs. A deployment that never enables
/// the policy still gets a truthful answer: enabled is false and the
/// thresholds are null rather than invented defaults.
#[utoipa::path(
    get,
    path = "/api/admin/v1/capacity",
    tag = "admin",
    responses((status = 200, body = CapacityOverview), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn capacity_overview(
    State(state): State<AppState>,
    Extension(_principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    let capacity = state.capacity();
    // A refused transition is recorded on the status read below, so it still
    // reaches the Operator; what it must not do is hide the measurement.
    let _ = capacity.check_now(state.db().pool()).await;
    let status = capacity.status();
    let intervals = match crate::capacity::recent_intervals(
        state.db().pool(),
        crate::capacity::ADMIN_RECENT_INTERVAL_LIMIT,
    )
    .await
    {
        Ok(intervals) => intervals,
        Err(error) => {
            return storage_failure(&state, &request_id.0, &error);
        }
    };
    let config = capacity.config();
    // PostgreSQL refuses a [capacity] policy in the configuration file, so on
    // that backend the policy is not merely off: it does not apply, and the
    // Server never measures or protects a disk that belongs to the database
    // operator (ADR 0013).
    let not_applicable_reason = matches!(
        state.db().backend(),
        crate::database::StorageBackend::Postgres
    )
    .then(|| {
        "the PostgreSQL Storage Backend leaves the database disk to the database operator, "
            .to_string()
            + "so the Server neither measures nor protects it against low space"
    });
    Json(CapacityOverview {
        enabled: status.enabled,
        protected: status.protected,
        not_applicable_reason,
        pause_below_bytes: config.pause_below_bytes(),
        resume_above_bytes: config.resume_above_bytes(),
        sample_interval_seconds: config.sample_interval_seconds(),
        policy_origin: config.origin().map(|path| path.display().to_string()),
        mount_path: capacity.mount_path().map(|path| path.display().to_string()),
        sample: status.sample.as_ref().map(|sample| CapacitySampleDto {
            mount_path: sample.mount_path.display().to_string(),
            total_bytes: sample.total_bytes,
            available_bytes: sample.available_bytes,
        }),
        sampled_at: status.sampled_at.clone(),
        // Reasons cross the trust boundary as sanitized text: the sources are
        // raw path and OS error strings (design §10.3; webui.md §15.15).
        sampling_error: status
            .sampling_error
            .as_deref()
            .map(crate::redaction::redact_sensitive),
        transition_error: status
            .transition_error
            .as_deref()
            .map(crate::redaction::redact_sensitive),
        active_interval_id: status.active_interval_id.clone(),
        recent_intervals: intervals.into_iter().map(capacity_interval_dto).collect(),
    })
    .into_response()
}

fn capacity_interval_dto(record: crate::capacity::CapacityIntervalRecord) -> CapacityIntervalDto {
    CapacityIntervalDto {
        interval_id: record.interval_id,
        source_mount: record.source_mount,
        started_at: record.started_at,
        started_reason: record.started_reason,
        opened_total_bytes: record.opened_total_bytes,
        opened_available_bytes: record.opened_available_bytes,
        pause_below_bytes: record.pause_below_bytes,
        resume_above_bytes: record.resume_above_bytes,
        ended_at: record.ended_at,
        ended_reason: record.ended_reason,
        resumed_total_bytes: record.resumed_total_bytes,
        resumed_available_bytes: record.resumed_available_bytes,
        updated_at: record.updated_at,
        skipped_sample_count: record.skipped_sample_count,
        skipped_series_total: record.skipped_series_total,
        skipped_series: record
            .skipped_series
            .into_iter()
            .map(|series| CapacitySkippedSeriesDto {
                scope_kind: series.scope_kind,
                scope_key: series.scope_key,
                metric: series.metric,
                dimension: series.dimension,
                skipped_count: series.skipped_count,
                first_skipped_at: series.first_skipped_at,
                last_skipped_at: series.last_skipped_at,
            })
            .collect(),
    }
}
// ---------------------------------------------------------------------------
// Storage Backend (issue #256, ADR 0013)
// ---------------------------------------------------------------------------

/// Where the Server keeps its data, for the Owner-only Operations screens.
///
/// Doctor, Capacity and Settings each need the Storage Backend's identity, so
/// it has one read-only surface instead of being spread across their responses.
/// Nothing here reaches a Public Projection, a Public DTO, or SSE: the backend,
/// its database host, and its version are Operator knowledge, and the Admin
/// offers no switch between backends (ADR 0013).
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StorageOverview {
    /// "sqlite" or "postgres".
    pub backend: String,
    /// The Server SQLite database file. Null on the PostgreSQL Storage
    /// Backend, which stores no Server file for the Server to name.
    pub database_path: Option<String>,
    /// The PostgreSQL connection facts, null on the SQLite backend.
    pub postgres: Option<PostgresStorageDto>,
}

/// The PostgreSQL server the Storage Backend talks to.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PostgresStorageDto {
    /// The configured host name, address, or Unix socket directory.
    pub host: String,
    pub port: u16,
    pub database: String,
    /// The role the Server connects as, which holds the ownership lock.
    pub user: String,
    /// The version the server reports right now, null when it cannot be read:
    /// an unreadable version is never published as a plausible default.
    pub server_version: Option<String>,
    /// The same version as `server_version_num`, null when unreadable.
    pub server_version_num: Option<i64>,
    /// The oldest version this Server supports (ADR 0013), so the surface can
    /// say what it requires instead of hard-coding it in the WebUI.
    pub minimum_server_version_num: i64,
}

/// The Storage Backend in use (issue #256, ADR 0013).
///
/// Read-only: the backend is chosen in the configuration file, and no Admin
/// surface offers to switch it.
#[utoipa::path(
    get,
    path = "/api/admin/v1/storage",
    tag = "admin",
    responses((status = 200, body = StorageOverview))
)]
pub(crate) async fn storage_overview(
    State(state): State<AppState>,
    Extension(_principal): Extension<AuthenticatedSession>,
) -> Response {
    let db = state.db();
    let facts = db.storage_facts();
    let postgres = match facts.postgres {
        None => None,
        Some(facts) => {
            // Re-read instead of reusing the value the open path validated:
            // the Operator opens this surface to see the server that is
            // answering now.
            let version = match db.postgres_server_version().await {
                Ok(version) => Some(version),
                Err(error) => {
                    state.note_database_error(&error);
                    tracing::error!(error = %error, "postgres server version read failed");
                    None
                }
            };
            Some(PostgresStorageDto {
                host: facts.host,
                port: facts.port,
                database: facts.database,
                user: facts.user,
                server_version: version.as_ref().map(|(_, display)| display.clone()),
                server_version_num: version.as_ref().map(|(number, _)| *number),
                minimum_server_version_num: crate::database::MIN_SERVER_VERSION_NUM,
            })
        }
    };
    Json(StorageOverview {
        backend: facts.backend.to_string(),
        database_path: db.path().map(|path| path.display().to_string()),
        postgres,
    })
    .into_response()
}

// ---------------------------------------------------------------------------
// Shared mutation plumbing
// ---------------------------------------------------------------------------

async fn queue_operation(
    state: &AppState,
    principal: &AuthenticatedSession,
    request_id: &RequestId,
    kind: &str,
    params: &Value,
    audit_event_kind: &str,
) -> Response {
    let (operation_id, audit_event_id) = match operations::create_operation(
        state.db().pool(),
        kind,
        params,
        &request_id.0,
        &principal.0.user_id,
        audit_event_kind,
    )
    .await
    {
        Ok(ids) => ids,
        Err(operations::OperationError::Sqlx(error)) => {
            return storage_failure(state, &request_id.0, &error);
        }
        Err(_) => {
            return mutation_error(
                &request_id.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "Server database is unavailable",
            );
        }
    };
    state
        .admin_realtime()
        .publish(AdminResource::Operations, Some(&operation_id));
    let detail = match load_operation_detail(state.db().pool(), &operation_id).await {
        Ok(Some(detail)) => detail,
        Err(error) => {
            return storage_failure(state, &request_id.0, &error);
        }
        Ok(None) => {
            return mutation_error(
                &request_id.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "Server database is unavailable",
            );
        }
    };
    Json(OperationMutationResponse {
        operation: detail,
        audit_event_id,
    })
    .into_response()
}

async fn last_operation_of_kind(
    pool: &sqlx::AnyPool,
    kind: &str,
) -> Result<Option<OperationSummary>, sqlx::Error> {
    let row = sqlx::query_as::<_, OperationRow>(
        "SELECT operation_id, kind, status, progress_percent, progress_label, request_id, created_at, started_at, finished_at, audit_event_id, cancel_requested FROM operations WHERE kind = $1 ORDER BY created_at DESC, operation_id DESC LIMIT 1",
    )
    .bind(kind)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(operation_summary_row))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/operations", get(operations_list))
        .route("/operations/{operation_id}", get(operation_detail))
        .route(
            "/operations/{operation_id}/cancel",
            axum::routing::post(cancel_operation),
        )
        .route(
            "/history-window",
            get(history_window).put(update_history_window),
        )
        .route(
            "/history-window/impact",
            axum::routing::post(history_window_impact),
        )
        .route("/retention", get(retention_overview))
        .route("/retention/impact", axum::routing::post(retention_impact))
        .route("/retention/preview", axum::routing::post(retention_preview))
        .route(
            "/retention/policies/{family}",
            axum::routing::put(update_retention_policy),
        )
        .route("/retention/run", axum::routing::post(retention_run))
        .route("/backups", get(backups_list))
        .route("/backups/{artifact_id}", get(backup_artifact_detail))
        .route(
            "/backups/{artifact_id}/verify",
            axum::routing::post(backup_verify),
        )
        .route("/restore/validate", axum::routing::post(restore_validate))
        .route("/restore", axum::routing::post(restore_submit))
        .route("/doctor", get(doctor_overview).post(doctor_run))
        .route("/capacity", get(capacity_overview))
        .route("/storage", get(storage_overview))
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
    use serde_json::{Value, json};
    use tempfile::tempdir;

    use crate::http::AuthenticatedSession;

    async fn test_state() -> (tempfile::TempDir, AppState) {
        let dir = tempdir().unwrap();
        let database = crate::test_support::test_database_in(dir.path()).await;
        crate::retention::ensure_seeded(database.pool())
            .await
            .unwrap();
        let pepper_path = dir.path().join("pepper");
        crate::secrets::create_pepper_file(&pepper_path).unwrap();
        let auth = crate::auth::AuthConfig::development(
            crate::secrets::load_pepper_file(&pepper_path).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        );
        let state = AppState::new_with_proxy_policy(
            database,
            None,
            auth,
            Vec::new(),
            None,
            crate::config::NotificationChannels::default(),
        )
        .with_backup_dir(Some(dir.path().join("backups")));
        sqlx::query("INSERT INTO users (user_id, username, role, password_hash, created_at, updated_at) VALUES ('owner', 'owner', 'owner', 'hash', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(state.db().pool())
            .await
            .unwrap();
        (dir, state)
    }

    fn session() -> AuthenticatedSession {
        AuthenticatedSession(crate::auth::SessionInfo {
            session_id: "session".to_owned(),
            user_id: "owner".to_owned(),
            username: "owner".to_owned(),
            role: "owner".to_owned(),
            created_at: time::OffsetDateTime::now_utc(),
            last_seen_at: time::OffsetDateTime::now_utc(),
            expires_at: time::OffsetDateTime::now_utc(),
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
        RequestId(std::sync::Arc::from("req-ops-1"))
    }

    async fn body_json(response: Response) -> Value {
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    fn json_body(value: &impl Serialize) -> axum::body::Bytes {
        axum::body::Bytes::from(serde_json::to_vec(value).unwrap())
    }

    /// Compose the impact preview the Admin page confirms (issue #210).
    async fn preview_retention(state: &AppState, families: Option<Vec<String>>) -> Value {
        let response = retention_preview(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&RetentionPreviewRequest { families }),
        )
        .await;
        let status = response.status();
        let body = body_json(response).await;
        assert_eq!(status, StatusCode::OK, "the preview was refused: {body}");
        body
    }

    /// Compose a preview and confirm the run it authorizes: the two steps a
    /// retention run always performs, so a test can never queue a free-form one.
    /// A fresh Owner command identity, the way a browser mints one per
    /// confirmation.
    fn command_request_id() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    async fn queue_retention_run(state: &AppState, families: Option<Vec<String>>) -> Response {
        let preview = preview_retention(state, families).await;
        let preview_id = preview["previewId"].as_str().unwrap().to_owned();
        queue_retention_run_once(state, &preview_id, &command_request_id()).await
    }

    /// Queue a run for one explicit preview under one explicit command
    /// identity: the shape a browser retry, a doubled click, or a second tab
    /// produces.
    async fn queue_retention_run_once(
        state: &AppState,
        preview_id: &str,
        command_id: &str,
    ) -> Response {
        retention_run(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&RetentionRunRequest {
                preview_id: preview_id.to_owned(),
                request_id: command_id.to_owned(),
            }),
        )
        .await
    }

    /// The persisted plan of one Operation, the authority on what it released.
    async fn recorded_plan(state: &AppState, operation_id: &str) -> Value {
        let params: String =
            sqlx::query_scalar("SELECT params_json FROM operations WHERE operation_id = $1")
                .bind(operation_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        serde_json::from_str(&params).unwrap()
    }

    async fn seed_old_data(state: &AppState) {
        let pool = state.db().pool();
        // Rows are seeded relative to the real clock because the retention
        // endpoints and worker use `now_utc()` at execution time.
        let real_now = crate::auth::now_utc();
        let old = crate::auth::format_rfc3339(real_now - time::Duration::days(400));
        let now = crate::auth::format_rfc3339(real_now);
        sqlx::query("INSERT INTO agents (agent_id, agent_epoch, created_at, updated_at) VALUES ('ops-agent', 1, $1, $2)")
            .bind(&old).bind(&old).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO networks (network_key, display_name, genesis_hash, chain_id, p2p_network_id, address_hrp, created_at, updated_at) VALUES ('ops-network', 'Ops', '0xgenesis', 1, 1, 'lat', $1, $2)")
            .bind(&old).bind(&old).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO nodes (node_id, agent_id, network_key, rpc_endpoint, lifecycle, visibility, inventory_revision, first_seen_at, updated_at) VALUES ('ops-node', 'ops-agent', 'ops-network', 'ws://127.0.0.1:1', 'active', 'private', 1, $1, $2)")
            .bind(&old).bind(&old).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO block_summaries (node_id, block_number, block_hash, parent_hash, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp, block_timestamp_ms, observed_at, transaction_count, source, coinbase, seal_signer_match, protocol_proposer_kind, attribution_reason, accepted_at) VALUES ('ops-node', 1, '0xhash', '0xparent', '0xgenesis', 1, 1, 'lat', 1, $1, 2, 'subscription', '0x0000000000000000000000000000000000000000', 'unknown', 'unknown', 'test', $2)")
            .bind(&old).bind(&old).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO block_summaries (node_id, block_number, block_hash, parent_hash, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp, block_timestamp_ms, observed_at, transaction_count, source, coinbase, seal_signer_match, protocol_proposer_kind, attribution_reason, accepted_at) VALUES ('ops-node', 2, '0xhash2', '0xparent2', '0xgenesis', 1, 1, 'lat', 1, $1, 2, 'subscription', '0x0000000000000000000000000000000000000000', 'unknown', 'unknown', 'test', $2)")
            .bind(&now).bind(&now).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO block_history_state (node_id, historical_high_watermark, cumulative_block_count, cumulative_transaction_count, cumulative_self_seal_count, updated_at) VALUES ('ops-node', 2, 2, 4, 0, $1)")
            .bind(&now).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO block_coverage_intervals (node_id, first_height, last_height, status, created_at, updated_at) VALUES ('ops-node', 0, 2, 'covered', $1, $2)")
            .bind(&old).bind(&old).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO block_history_gaps (node_id, from_height, to_height, kind, resolved_at, created_at) VALUES ('ops-node', 10, 20, 'server_rejected', $1, $2)")
            .bind(&old).bind(&old).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO block_history_gaps (node_id, from_height, to_height, kind, created_at) VALUES ('ops-node', 30, 40, 'permanent_gap', $1)")
            .bind(&old).execute(pool).await.unwrap();
        // An old Incident and its notification event; incidents are immutable.
        sqlx::query("INSERT INTO alert_incidents (incident_id, rule_key, rule_version, subject_kind, subject_key, severity, state, sequence, opened_at, opened_evidence_json) VALUES ('inc-old', 'node.rpc_unreachable', 1, 'node', 'ops-node', 'critical', 'open', 1, $1, '{}')")
            .bind(&old).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO notification_events (event_id, event_kind, incident_id, rule_key, subject_kind, subject_key, severity, summary, created_at) VALUES ('ev-old', 'incident', 'inc-old', 'node.rpc_unreachable', 'node', 'ops-node', 'critical', 'old event', $1)")
            .bind(&old).execute(pool).await.unwrap();
        // An old Audit row not referenced by any Operation (removable) and
        // one referenced by an Operation (protected).
        sqlx::query("INSERT INTO audit_events (actor_user_id, event_kind, target_kind, target_id, created_at) VALUES ('owner', 'test_old', 'test', 't1', $1)")
            .bind(&old).execute(pool).await.unwrap();
        let (operation_id, audit_event_id) = crate::operations::create_operation(
            pool,
            "doctor_run",
            &json!({}),
            "req-seed",
            "owner",
            "doctor_started",
        )
        .await
        .unwrap();
        sqlx::query("INSERT INTO audit_events (actor_user_id, event_kind, target_kind, target_id, created_at) VALUES ('owner', 'linked_old', 'test', 't2', $1)")
            .bind(&old).execute(pool).await.unwrap();
        sqlx::query("UPDATE operations SET audit_event_id = (SELECT MAX(audit_event_id) FROM audit_events), status = 'succeeded', finished_at = $1 WHERE operation_id = $2")
            .bind(&now).bind(&operation_id).execute(pool).await.unwrap();
        let _ = audit_event_id;
    }

    #[tokio::test]
    async fn retention_overview_lists_seeded_policies_with_bounds() {
        let (_dir, state) = test_state().await;
        let response =
            retention_overview(State(state), Extension(session()), Extension(request_id())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let policies = body["policies"].as_array().unwrap();
        assert_eq!(policies.len(), crate::retention::POLICY_CATALOG.len());
        let raw = policies
            .iter()
            .find(|policy| policy["family"] == "raw_block_summary")
            .unwrap();
        assert_eq!(raw["retentionDays"], 7);
        assert_eq!(raw["minDays"], 1);
        assert_eq!(raw["maxDays"], 30);
        assert_eq!(raw["supported"], true);
        assert!(body["protectedState"].as_array().unwrap().len() >= 6);
    }

    #[tokio::test]
    async fn a_preview_binds_its_scope_versions_and_cutoffs() {
        let (_dir, state) = test_state().await;
        seed_old_data(&state).await;

        // A keep-forever family is reported instead of silently ignored.
        let preview = preview_retention(
            &state,
            Some(vec![
                "report_receipt_body".to_owned(),
                "validator_daily_snapshot".to_owned(),
            ]),
        )
        .await;
        assert_eq!(preview["estimatedRows"], 0);
        assert_eq!(preview["families"].as_array().unwrap().len(), 1);
        assert_eq!(preview["families"][0]["family"], "report_receipt_body");
        let skipped = preview["skipped"].as_array().unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0]["family"], "validator_daily_snapshot");
        assert_eq!(skipped[0]["code"], "retention_keep_forever");
        assert!(preview["expiresAt"].as_str().unwrap() > preview["createdAt"].as_str().unwrap());
        assert!(preview["protectedState"].as_array().unwrap().len() >= 6);
        assert_eq!(
            preview["notes"].as_array().unwrap().len(),
            crate::retention::preview_notes().len()
        );

        // An empty or unknown scope is a client error, not a silent no-op.
        for families in [Vec::<String>::new(), vec!["nope".to_owned()]] {
            let response = retention_preview(
                State(state.clone()),
                mutation_headers(),
                Extension(session()),
                Extension(request_id()),
                json_body(&RetentionPreviewRequest {
                    families: Some(families),
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = body_json(response).await;
            assert_eq!(body["error"]["code"], "invalid_query");
            assert_eq!(body["error"]["fields"][0], "families");
        }

        // The newest live preview stays reachable, so a reloaded page executes
        // the plan it already reviewed.
        let overview = retention_overview(
            State(state.clone()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        let overview = body_json(overview).await;
        assert_eq!(overview["preview"]["previewId"], preview["previewId"]);
    }

    #[tokio::test]
    async fn a_run_requires_a_live_preview_and_queues_nothing_otherwise() {
        let (_dir, state) = test_state().await;
        seed_old_data(&state).await;

        let response = retention_run(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&RetentionRunRequest {
                preview_id: "rp-missing".to_owned(),
                request_id: command_request_id(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "retention_preview_not_found");
        assert_eq!(body["error"]["fields"][0], "previewId");

        // A policy edit after the preview invalidates it.
        let preview = preview_retention(&state, Some(vec!["raw_block_summary".to_owned()])).await;
        crate::retention::update_policy(state.db().pool(), "raw_block_summary", 10, "owner")
            .await
            .unwrap();
        let response = queue_retention_run(&state, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let queued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM operations WHERE kind = 'retention_run'")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(queued, 1);

        // The stale preview is refused, and a refused run queues nothing.
        let preview_id = preview["previewId"].as_str().unwrap().to_owned();
        let response = queue_retention_run_once(&state, &preview_id, &command_request_id()).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "retention_preview_stale");
        assert_eq!(body["error"]["fields"][0], "previewId");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("raw_block_summary")
        );
    }

    /// Story 39: a repeated confirmation - a doubled click, a re-sent request, a
    /// retry after a lost response - reconciles to the run already recorded
    /// instead of releasing the same history twice.
    #[tokio::test]
    async fn a_repeated_retention_confirmation_reconciles_to_the_recorded_run() {
        let (_dir, state) = test_state().await;
        let preview = preview_retention(&state, None).await;
        let preview_id = preview["previewId"].as_str().unwrap().to_owned();
        let command = command_request_id();
        let first = body_json(queue_retention_run_once(&state, &preview_id, &command).await).await;
        assert_eq!(first["deduplicated"], false);
        assert_eq!(first["requestId"], command.as_str());
        let operation_id = first["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        let second = body_json(queue_retention_run_once(&state, &preview_id, &command).await).await;
        assert_eq!(second["deduplicated"], true);
        assert_eq!(
            second["operation"]["operation"]["operationId"],
            operation_id
        );
        let queued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM operations WHERE kind = 'retention_run'")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(queued, 1, "a replay must not queue a second cleanup");
        let audits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE event_kind = 'retention_started'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(
            audits, 1,
            "a replay must not record a second command in Audit"
        );
    }

    /// Story 39: the intent is the confirmed preview, not the browser's id, so a
    /// second tab that minted its own identity still confirms one run.
    #[tokio::test]
    async fn a_second_tab_confirms_the_same_preview_without_queueing_twice() {
        let (_dir, state) = test_state().await;
        let preview = preview_retention(&state, None).await;
        let preview_id = preview["previewId"].as_str().unwrap().to_owned();
        let first =
            body_json(queue_retention_run_once(&state, &preview_id, &command_request_id()).await)
                .await;
        let operation_id = first["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        let second =
            body_json(queue_retention_run_once(&state, &preview_id, &command_request_id()).await)
                .await;
        assert_eq!(second["deduplicated"], true);
        assert_eq!(
            second["operation"]["operation"]["operationId"],
            operation_id
        );
        let queued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM operations WHERE kind = 'retention_run'")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(queued, 1);
    }

    /// Story 39: one confirmation authorizes one cleanup release, so a different
    /// preview cannot queue a second run while the first is still open.
    #[tokio::test]
    async fn a_second_open_retention_run_is_refused() {
        let (_dir, state) = test_state().await;
        let first = body_json(queue_retention_run(&state, None).await).await;
        let operation_id = first["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        // A different scope is a different preview - and therefore a different
        // intent - while the first run is still open.
        let response =
            queue_retention_run(&state, Some(vec!["raw_block_summary".to_owned()])).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "retention_run_in_progress");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&operation_id)
        );
        let queued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM operations WHERE kind = 'retention_run'")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(queued, 1);
    }

    /// Story 39: a request id must never quietly mean something else, or the
    /// Operator would believe the second confirmation replaced the first.
    #[tokio::test]
    async fn reusing_a_request_id_for_a_different_command_is_a_conflict() {
        let (_dir, state) = test_state().await;
        let preview = preview_retention(&state, None).await;
        let preview_id = preview["previewId"].as_str().unwrap().to_owned();
        let command = command_request_id();
        let first = body_json(queue_retention_run_once(&state, &preview_id, &command).await).await;
        let operation_id = first["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        // A different scope is a different preview, and a preview id is
        // deterministic per scope/version/second: this is genuinely another
        // command under the same browser id.
        let other = preview_retention(&state, Some(vec!["raw_block_summary".to_owned()])).await;
        let other_id = other["previewId"].as_str().unwrap().to_owned();
        assert_ne!(other_id, preview_id);
        let response = queue_retention_run_once(&state, &other_id, &command).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "operation_request_id_conflict");
        assert_eq!(body["error"]["fields"][0], "requestId");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&operation_id)
        );
    }

    /// Story 39: the command identity is validated before any work, because an
    /// unrecordable command must never reach the queue.
    #[tokio::test]
    async fn a_command_without_a_usable_request_id_is_refused_before_any_work() {
        let (_dir, state) = test_state().await;
        for unusable in ["", "   ", &"r".repeat(129)] {
            let response = queue_retention_run_once(&state, "rp-missing", unusable).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = body_json(response).await;
            assert_eq!(body["error"]["code"], "operation_request_id_invalid");
            assert_eq!(body["error"]["fields"][0], "requestId");
        }
        let queued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM operations WHERE kind = 'retention_run'")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(queued, 0);
    }

    /// Story 38: a policy edit after the confirmation moves the ground the run
    /// was authorized on. The plan is frozen, but the preview no longer binds, so
    /// the run stops before its first batch and releases nothing.
    #[tokio::test]
    async fn a_run_refuses_to_execute_when_its_confirmed_policy_moved() {
        let (_dir, state) = test_state().await;
        seed_old_data(&state).await;
        let body = body_json(queue_retention_run(&state, None).await).await;
        let operation_id = body["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM block_summaries")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        crate::retention::update_policy(state.db().pool(), "raw_block_summary", 10, "owner")
            .await
            .unwrap();
        crate::operations::process_operations(&state).await.unwrap();
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT status, errors_json FROM operations WHERE operation_id=$1")
                .bind(&operation_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(row.0, "failed");
        let errors: Value = serde_json::from_str(&row.1.unwrap()).unwrap();
        assert_eq!(errors[0]["code"], "retention_preview_stale");
        assert!(
            errors[0]["message"]
                .as_str()
                .unwrap()
                .contains("nothing was executed")
        );
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM block_summaries")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(
            before, after,
            "a run whose preview stopped binding releases nothing"
        );
        // The refusal is durable: the run cannot be resumed into a release later.
        crate::operations::process_operations(&state).await.unwrap();
        let status: String =
            sqlx::query_scalar("SELECT status FROM operations WHERE operation_id=$1")
                .bind(&operation_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(status, "failed");
    }

    #[tokio::test]
    async fn a_repeated_confirmation_reconciles_even_after_its_policy_moved() {
        let (_dir, state) = test_state().await;
        seed_old_data(&state).await;
        let preview = preview_retention(&state, None).await;
        let preview_id = preview["previewId"].as_str().unwrap().to_owned();
        let command_id = command_request_id();
        let first = queue_retention_run_once(&state, &preview_id, &command_id).await;
        assert_eq!(first.status(), StatusCode::OK);
        let operation_id = body_json(first).await["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        // The policy moves between the confirmation and the retry. The recorded
        // command is still the command this identity recorded (issue #211,
        // story 39): reporting "nothing was queued" here would be a lie about
        // work that already happened.
        crate::retention::update_policy(state.db().pool(), "raw_block_summary", 10, "owner")
            .await
            .unwrap();
        let retry = queue_retention_run_once(&state, &preview_id, &command_id).await;
        assert_eq!(
            retry.status(),
            StatusCode::OK,
            "a retry of an accepted command reconciles instead of turning stale"
        );
        let body = body_json(retry).await;
        assert_eq!(body["deduplicated"], true);
        assert_eq!(body["operation"]["operation"]["operationId"], operation_id);
        assert_eq!(body["requestId"], command_id);
        // A second tab sends the same intent under its own identity: that is the
        // same command too, not a second cleanup.
        let second_tab = queue_retention_run_once(&state, &preview_id, &command_request_id()).await;
        assert_eq!(second_tab.status(), StatusCode::OK);
        let second_body = body_json(second_tab).await;
        assert_eq!(second_body["deduplicated"], true);
        assert_eq!(
            second_body["operation"]["operation"]["operationId"],
            operation_id
        );
    }

    #[tokio::test]
    async fn policy_update_rejects_a_version_that_was_never_reviewed() {
        let (_dir, state) = test_state().await;
        let response = retention_overview(
            State(state.clone()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        let overview = body_json(response).await;
        let stale = overview["policies"]
            .as_array()
            .unwrap()
            .iter()
            .find(|policy| policy["family"] == "raw_block_summary")
            .unwrap()["policyVersion"]
            .as_str()
            .unwrap()
            .to_owned();

        // Another session changes the policy between the read and the save.
        crate::retention::update_policy(state.db().pool(), "raw_block_summary", 21, "owner")
            .await
            .unwrap();
        let response = update_retention_policy(
            State(state.clone()),
            Path("raw_block_summary".to_owned()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&RetentionPolicyUpdateRequest {
                retention_days: 14,
                expected_policy_version: stale,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "retention_policy_version_conflict");
        assert_eq!(body["error"]["fields"][0], "expectedPolicyVersion");
        let days: i64 = sqlx::query_scalar(
            "SELECT retention_days FROM retention_policies WHERE family = 'raw_block_summary'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(days, 21, "the rejected save must not be applied");
    }

    #[tokio::test]
    async fn policy_update_within_bounds_is_audited_and_out_of_bounds_is_rejected() {
        let (_dir, state) = test_state().await;
        // The edit form always submits the version it read, so a save can never
        // overwrite a value the operator did not review (#210).
        let response = retention_overview(
            State(state.clone()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let overview = body_json(response).await;
        assert!(overview["preview"].is_null());
        let current_version = overview["policies"]
            .as_array()
            .unwrap()
            .iter()
            .find(|policy| policy["family"] == "raw_block_summary")
            .unwrap()["policyVersion"]
            .as_str()
            .unwrap()
            .to_owned();

        let response = update_retention_policy(
            State(state.clone()),
            Path("raw_block_summary".to_owned()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&RetentionPolicyUpdateRequest {
                retention_days: 14,
                expected_policy_version: current_version.clone(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["policy"]["retentionDays"], 14);
        assert_ne!(body["policy"]["policyVersion"], json!(current_version));
        assert!(body["auditEventId"].as_i64().unwrap() > 0);
        let audit: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE event_kind='retention_policy_updated' AND target_id='raw_block_summary'")
                .fetch_one(state.db().pool()).await.unwrap();
        assert_eq!(audit, 1);

        let response = update_retention_policy(
            State(state),
            Path("raw_block_summary".to_owned()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            // Bounds are validated before the version check, so a stale version
            // can never turn a rejected value into an accepted one.
            json_body(&RetentionPolicyUpdateRequest {
                retention_days: 999,
                expected_policy_version: current_version,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn history_window_is_bounded_confirmed_and_audited() {
        let (_dir, state) = test_state().await;
        let response = history_window(
            State(state.clone()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["windowDays"], 7);
        assert_eq!(body["defaultDays"], 7);
        assert_eq!(body["minDays"], 1);
        assert_eq!(body["maxDays"], 30);

        let response = update_history_window(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&HistoryWindowUpdateRequest {
                window_days: 14,
                confirmed: true,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["window"]["windowDays"], 14);
        assert!(body["auditEventId"].as_i64().unwrap() > 0);

        let stored: i64 = sqlx::query_scalar(
            "SELECT retention_days FROM retention_policies WHERE family = 'raw_block_summary'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(stored, 14);
        let audit: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE event_kind = 'history_window_updated' AND target_id = 'global'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(audit, 1);

        let response = update_history_window(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&HistoryWindowUpdateRequest {
                window_days: 31,
                confirmed: true,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = update_history_window(
            State(state),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&HistoryWindowUpdateRequest {
                window_days: 15,
                confirmed: false,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn retention_run_deletes_only_old_rows_and_preserves_protected_state() {
        let (_dir, state) = test_state().await;
        seed_old_data(&state).await;
        let pool = state.db().pool();

        // Impact preview counts exactly the old raw rows.
        let response = retention_impact(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&RetentionImpactRequest {
                family: "raw_block_summary".to_owned(),
                retention_days: 30,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["estimatedRows"], 1);
        assert_eq!(body["unsupported"], false);

        // The preview is what the Operator confirms: it binds one policy version
        // and one cutoff per family, and it counts without writing anything.
        let audit_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events")
            .fetch_one(pool)
            .await
            .unwrap();
        let preview = preview_retention(&state, None).await;
        assert!(preview["previewId"].as_str().unwrap().starts_with("rp-"));
        assert_eq!(preview["createdBy"], "owner");
        assert_eq!(preview["skipped"].as_array().unwrap().len(), 0);
        // The old raw Block Summary, the resolved gap, the old notification
        // event, and the old unreferenced Audit Event: four rows are in scope.
        assert_eq!(preview["estimatedRows"], 4);
        let raw_preview = preview["families"]
            .as_array()
            .unwrap()
            .iter()
            .find(|family| family["family"] == "raw_block_summary")
            .unwrap();
        assert_eq!(raw_preview["retentionDays"], 7);
        assert_eq!(raw_preview["estimatedRows"], 1);
        let audit_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(audit_before, audit_after, "a preview must never audit");

        // Queue the run the preview authorizes and execute it through the worker
        // until idle.
        let response = queue_retention_run(&state, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let operation_id = body["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(body["operation"]["operation"]["status"], "queued");
        assert!(body["auditEventId"].as_i64().unwrap() > 0);

        let mut guard = 0;
        while crate::operations::process_operations(&state).await.unwrap() > 0 && guard < 200 {
            guard += 1;
        }
        let summary = load_operation_summary(pool, &operation_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(summary.status, "succeeded");

        // Old raw row gone; fresh row and every protected structure intact.
        let old_raw: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM block_summaries WHERE block_number = 1")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(old_raw, 0);
        let fresh_raw: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM block_summaries WHERE block_number = 2")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(fresh_raw, 1);
        let protected: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT historical_high_watermark, cumulative_block_count, cumulative_transaction_count, cumulative_self_seal_count FROM block_history_state WHERE node_id='ops-node'",
        )
        .fetch_one(pool).await.unwrap();
        assert_eq!(protected, (2, 2, 4, 0));
        let coverage: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM block_coverage_intervals")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(coverage, 1);
        // The resolved gap is removable under the 180d policy; the
        // permanent gap is never touched.
        let resolved: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM block_history_gaps WHERE kind='server_rejected'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(resolved, 0);
        let permanent: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM block_history_gaps WHERE kind='permanent_gap'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(permanent, 1);
        // Incidents are immutable; notification events follow their policy.
        let incidents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM alert_incidents")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(incidents, 1);
        let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notification_events")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(events, 0);
        // Unreferenced old audit rows are removed; the one linked to an
        // Operation survives (plus the run's own creation and completion
        // Audit Events: doctor_started, linked_old, retention_started,
        // operation_finished).
        let audit: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(audit, 4);
        let linked: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE event_kind='linked_old'")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(linked, 1);
    }

    #[cfg_attr(
        storage_postgres,
        ignore = "it builds an offline SQLite backup with VACUUM INTO"
    )]
    #[tokio::test]
    async fn offline_created_backup_exposes_sanitized_metadata_and_verifies() {
        if !crate::test_support::skip_unless_sqlite(
            "it builds an offline SQLite backup with VACUUM INTO",
        ) {
            return;
        }
        let (_dir, state) = test_state().await;
        seed_old_data(&state).await;
        let pool = state.db().pool();

        // Creation is offline (ADR 0008); the Admin surface only lists,
        // details and verifies the resulting artifact.
        crate::backup::create_offline(&state).await.unwrap();
        let artifact_id = sqlx::query_scalar::<_, String>(
            "SELECT artifact_id FROM backup_artifacts ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(pool)
        .await
        .unwrap();

        // The artifact file exists next to its metadata row; metadata is
        // sanitized (no paths, no contents).
        let detail = backup_artifact_detail(
            State(state.clone()),
            Path(artifact_id.clone()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        let body = body_json(detail).await;
        assert_eq!(
            body["artifact"]["filename"],
            format!("platpulse-{artifact_id}.db")
        );
        assert_eq!(body["artifact"]["sha256"].as_str().unwrap().len(), 64);
        assert_eq!(
            body["artifact"]["schemaVersion"],
            crate::database::SERVER_SCHEMA_VERSION
        );
        assert_eq!(body["artifact"]["verification"], "pending");
        // No verification task has ever recorded an outcome for this artifact,
        // so the linkage is absent rather than a fabricated id.
        assert!(body["artifact"]["verifyOperationId"].is_null());
        assert!(
            !body["artifact"]["serverVersion"]
                .as_str()
                .unwrap()
                .is_empty()
        );
        assert!(!body["artifact"]["filename"].as_str().unwrap().contains('/'));
        let file = _dir
            .path()
            .join("backups")
            .join(format!("platpulse-{artifact_id}.db"));
        assert!(file.exists());

        // A caller can re-read the same recorded artifact at any time; the
        // page drives this read, so the test drives it too.
        let read_detail = || {
            let state = state.clone();
            let artifact_id = artifact_id.clone();
            async move {
                body_json(
                    backup_artifact_detail(
                        State(state),
                        Path(artifact_id),
                        Extension(session()),
                        Extension(request_id()),
                    )
                    .await,
                )
                .await
            }
        };

        // Verify through the worker. The command only queues the Operation: the
        // artifact keeps its recorded state until the worker writes the
        // outcome, so acceptance and result are separable facts.
        let response = backup_verify(
            State(state.clone()),
            Path(artifact_id.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let queued = body_json(response).await;
        let first_operation = queued["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(read_detail().await["artifact"]["verification"], "pending");

        while crate::operations::process_operations(&state).await.unwrap() > 0 {}
        let verification: (String, Option<String>) = sqlx::query_as(
            "SELECT verification, verification_error FROM backup_artifacts WHERE artifact_id = $1",
        )
        .bind(&artifact_id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(verification.0, "ok");
        assert!(verification.1.is_none());

        // The recorded outcome is linked to the task that produced it, on the
        // detail and on the list the Owner reads first.
        let verified = read_detail().await;
        assert_eq!(verified["artifact"]["verification"], "ok");
        assert!(verified["artifact"]["verifiedAt"].is_string());
        assert_eq!(
            verified["artifact"]["verifyOperationId"].as_str(),
            Some(first_operation.as_str())
        );
        let list = body_json(
            backups_list(
                State(state.clone()),
                Extension(session()),
                Extension(request_id()),
            )
            .await,
        )
        .await;
        assert_eq!(
            list[0]["verifyOperationId"].as_str(),
            Some(first_operation.as_str())
        );

        // Corrupting the snapshot must fail verification without deleting
        // the artifact or its metadata.
        std::fs::write(&file, b"tampered").unwrap();
        let response = backup_verify(
            State(state.clone()),
            Path(artifact_id.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let queued = body_json(response).await;
        let corrupt_operation = queued["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        while crate::operations::process_operations(&state).await.unwrap() > 0 {}
        let verification: (String, Option<String>) = sqlx::query_as(
            "SELECT verification, verification_error FROM backup_artifacts ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(pool).await.unwrap();
        assert_eq!(verification.0, "failed");
        assert!(verification.1.unwrap().contains("checksum"));
        let corrupted = read_detail().await;
        assert_eq!(corrupted["artifact"]["verification"], "failed");
        assert_eq!(
            corrupted["artifact"]["verifyOperationId"].as_str(),
            Some(corrupt_operation.as_str())
        );
        assert!(
            corrupted["verificationError"]
                .as_str()
                .unwrap()
                .contains("checksum")
        );

        // An artifact the Server can no longer read is a third, distinct
        // recorded outcome: the row and its metadata survive, and the recorded
        // reason names the unreadable file instead of claiming a pass.
        std::fs::remove_file(&file).unwrap();
        let response = backup_verify(
            State(state.clone()),
            Path(artifact_id.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        while crate::operations::process_operations(&state).await.unwrap() > 0 {}
        let verification: (String, Option<String>) = sqlx::query_as(
            "SELECT verification, verification_error FROM backup_artifacts WHERE artifact_id = $1",
        )
        .bind(&artifact_id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(verification.0, "failed");
        assert!(verification.1.unwrap().contains("cannot open"));
        assert!(read_detail().await["artifact"]["verifyOperationId"].is_string());
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM backup_artifacts")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn offline_backup_requires_a_configured_directory() {
        let dir = tempdir().unwrap();
        let database = crate::test_support::test_database_in(dir.path()).await;
        let pepper_path = dir.path().join("pepper");
        crate::secrets::create_pepper_file(&pepper_path).unwrap();
        let auth = crate::auth::AuthConfig::development(
            crate::secrets::load_pepper_file(&pepper_path).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        );
        let state = AppState::new_with_proxy_policy(
            database,
            None,
            auth,
            Vec::new(),
            None,
            crate::config::NotificationChannels::default(),
        );
        let error = crate::backup::create_offline(&state).await.unwrap_err();
        assert!(
            error.to_string().contains("backup_dir is not configured"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    // Backup artifacts are a SQLite-only surface: the PostgreSQL Storage
    // Backend keeps them with the database operator, so every backup check
    // reports not_applicable instead of reading this artifact table.
    #[cfg_attr(
        storage_postgres,
        ignore = "backup artifact checks are not applicable on the PostgreSQL Storage Backend"
    )]
    async fn doctor_reports_backup_age_and_partial_residue_without_touching_readiness() {
        let (dir, state) = test_state().await;
        let backups = dir.path().join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        std::fs::write(backups.join("platpulse-stale.db.part"), vec![0u8; 2048]).unwrap();
        let created_at =
            crate::auth::format_rfc3339(crate::auth::now_utc() - time::Duration::days(2));
        sqlx::query(
            "INSERT INTO backup_artifacts (artifact_id, filename, bytes, sha256, schema_version, server_version, created_at, verification, verified_at) VALUES ('b-old', 'platpulse-b-old.db', 10, $1, $2, $3, $4, 'ok', $5)",
        )
        .bind("a".repeat(64))
        .bind(crate::database::SERVER_SCHEMA_VERSION)
        .bind(crate::VERSION)
        .bind(&created_at)
        .bind(&created_at)
        .execute(state.db().pool())
        .await
        .unwrap();

        let response = doctor_run(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        while crate::operations::process_operations(&state).await.unwrap() > 0 {}

        let (_, result) = crate::doctor::last_run(&state).await.unwrap().unwrap();
        let checks = crate::doctor::checks_from_result(result.as_deref());
        let age = checks
            .iter()
            .find(|check| check["checkId"] == "backup_age")
            .expect("backup_age check");
        assert_eq!(age["status"], "pass");
        assert!(
            age["detail"].as_str().unwrap().contains("2d"),
            "unexpected age detail: {age}"
        );
        let residue = checks
            .iter()
            .find(|check| check["checkId"] == "backup_residue")
            .expect("backup_residue check");
        assert_eq!(residue["status"], "warning");
        let detail = residue["detail"].as_str().unwrap();
        assert!(
            detail.contains("1 partial"),
            "unexpected residue detail: {detail}"
        );
        assert!(
            detail.contains("2.0 KiB"),
            "unexpected residue detail: {detail}"
        );
        // Doctor is read-only: it never changes a readiness-affecting flag.
        assert!(!state.is_corrupt());
    }

    #[tokio::test]
    async fn doctor_run_reports_distinct_statuses_without_mutating() {
        let (_dir, state) = test_state().await;
        let pool = state.db().pool();
        let response = doctor_run(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        while crate::operations::process_operations(&state).await.unwrap() > 0 {}

        let overview = doctor_overview(
            State(state.clone()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(overview.status(), StatusCode::OK);
        let body = body_json(overview).await;
        let checks = body["checks"].as_array().unwrap();
        assert!(checks.len() >= 8);
        let statuses: std::collections::HashSet<&str> = checks
            .iter()
            .map(|check| check["status"].as_str().unwrap())
            .collect();
        let postgres = matches!(
            state.db().backend(),
            crate::database::StorageBackend::Postgres
        );
        assert!(statuses.contains("pass"));
        if postgres {
            // Backup artifacts and capacity protection belong to the database
            // operator, so the checks that could warn about them declare
            // themselves inapplicable instead of inventing a warning.
            assert!(statuses.contains("not_applicable"));
            assert!(statuses.contains("not_configured")); // no notification channels
            // A skipped check is legitimate on both backends (the Agent Spool
            // backlog check has nothing to judge until an Agent reports), so
            // the backend distinction is asserted on the Backup checks that
            // the PostgreSQL operator owns.
            for check in checks {
                let check_id = check["checkId"].as_str().unwrap();
                if matches!(
                    check_id,
                    "backup_storage" | "latest_backup" | "backup_age" | "backup_residue"
                ) {
                    assert_eq!(
                        check["status"], "not_applicable",
                        "a {check_id} check must defer to the PostgreSQL operator: {body}"
                    );
                }
            }
        } else {
            assert!(statuses.contains("warning")); // backup dir missing at this point
            assert!(statuses.contains("not_configured")); // no notification channels
            assert!(statuses.contains("skipped")); // no backup artifact yet
        }
        // Capacity protection is reported here as well, in the disabled shape a
        // deployment without the policy truthfully has.
        let capacity = checks
            .iter()
            .find(|check| check["checkId"] == "storage_capacity")
            .expect("the capacity check is part of every run");
        assert_eq!(
            capacity["status"],
            if postgres {
                "not_applicable"
            } else {
                "not_configured"
            }
        );
        // The run itself never writes business data.
        let audits: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events")
            .fetch_one(pool)
            .await
            .unwrap();
        // one creation audit + one completion audit
        assert_eq!(audits, 2);
        // A check that is not Pass is a warning for the run itself, and both
        // backends here run at least one check that is not Pass.
        assert_eq!(body["lastRun"]["status"], "succeeded_with_warnings");
    }

    #[tokio::test]
    async fn doctor_overview_exposes_the_in_flight_run() {
        let (_dir, state) = test_state().await;
        let response = doctor_run(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let operation_id = body["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();

        // A queued run has no result yet, so lastRun stays absent while
        // currentRun keeps the in-flight run visible after a refresh.
        let body = body_json(
            doctor_overview(
                State(state.clone()),
                Extension(session()),
                Extension(request_id()),
            )
            .await,
        )
        .await;
        assert!(body["lastRun"].is_null());
        assert_eq!(body["currentRun"]["status"], "queued");
        assert_eq!(body["currentRun"]["operationId"], operation_id);
        assert_eq!(body["currentRun"]["kind"], "doctor_run");

        while crate::operations::process_operations(&state).await.unwrap() > 0 {}
        let body = body_json(
            doctor_overview(
                State(state.clone()),
                Extension(session()),
                Extension(request_id()),
            )
            .await,
        )
        .await;
        // Once the run is terminal the page falls back to the stored report.
        assert!(body["currentRun"].is_null());
        assert_eq!(body["lastRun"]["status"], "succeeded_with_warnings");
        assert!(!body["checks"].as_array().unwrap().is_empty());
    }

    #[cfg_attr(
        storage_postgres,
        ignore = "capacity protection does not apply to the PostgreSQL Storage Backend (ADR 0013)"
    )]
    #[tokio::test]
    async fn doctor_fails_the_storage_capacity_check_while_history_is_paused() {
        if !crate::test_support::skip_unless_sqlite(
            "capacity protection does not apply to the PostgreSQL Storage Backend (ADR 0013)",
        ) {
            return;
        }
        let (_dir, state) = test_state().await;
        let capacity = forced_capacity(&state);
        capacity.check_now(state.db().pool()).await.unwrap();
        let state = state.with_capacity(capacity);
        let response = doctor_run(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        while crate::operations::process_operations(&state).await.unwrap() > 0 {}
        let body = body_json(
            doctor_overview(
                State(state.clone()),
                Extension(session()),
                Extension(request_id()),
            )
            .await,
        )
        .await;
        let checks = body["checks"].as_array().unwrap();
        let capacity = checks
            .iter()
            .find(|check| check["checkId"] == "storage_capacity")
            .expect("the capacity check is part of every run");
        assert_eq!(capacity["status"], "fail");
        assert!(
            capacity["detail"]
                .as_str()
                .unwrap()
                .contains("optional history is paused")
        );
        // A failed check never reports a clean run.
        assert_eq!(body["lastRun"]["status"], "succeeded_with_warnings");
    }

    /// Force protection with a floor no filesystem reaches: the same policy
    /// shape an Operator configures, set high enough to guarantee pressure.
    fn forced_capacity(state: &AppState) -> std::sync::Arc<crate::capacity::CapacityProtection> {
        let config = crate::capacity::CapacityConfig::from_declared(
            true,
            Some(crate::capacity::CapacityConfig::MAX_PERSISTED_BYTES),
            Some(crate::capacity::CapacityConfig::MAX_PERSISTED_BYTES),
            None,
            None,
        )
        .unwrap();
        std::sync::Arc::new(crate::capacity::CapacityProtection::new(
            config,
            state.db().path(),
        ))
    }

    #[cfg_attr(
        storage_postgres,
        ignore = "capacity protection does not apply to the PostgreSQL Storage Backend (ADR 0013)"
    )]
    #[tokio::test]
    async fn capacity_overview_reports_a_disabled_policy_without_inventing_thresholds() {
        if !crate::test_support::skip_unless_sqlite(
            "capacity protection does not apply to the PostgreSQL Storage Backend (ADR 0013)",
        ) {
            return;
        }
        let (dir, state) = test_state().await;
        let response = capacity_overview(
            State(state.clone()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["enabled"], false);
        assert_eq!(body["protected"], false);
        // A disabled policy has no floor to report, so it reports none.
        assert!(body["pauseBelowBytes"].is_null());
        assert!(body["resumeAboveBytes"].is_null());
        assert!(body["policyOrigin"].is_null());
        assert!(body["activeIntervalId"].is_null());
        assert!(body["recentIntervals"].as_array().unwrap().is_empty());
        // The measurement is still real: the Operator sees the mount and its size.
        assert!(body["sample"]["totalBytes"].as_u64().unwrap() > 0);
        assert!(
            body["sample"]["availableBytes"].as_u64().unwrap()
                <= body["sample"]["totalBytes"].as_u64().unwrap()
        );
        assert_eq!(
            body["sample"]["mountPath"].as_str().unwrap(),
            dir.path().display().to_string()
        );
    }

    #[cfg_attr(
        storage_postgres,
        ignore = "capacity protection does not apply to the PostgreSQL Storage Backend (ADR 0013)"
    )]
    #[tokio::test]
    async fn capacity_overview_surfaces_protection_and_the_visible_gap() {
        if !crate::test_support::skip_unless_sqlite(
            "capacity protection does not apply to the PostgreSQL Storage Backend (ADR 0013)",
        ) {
            return;
        }
        let (_dir, state) = test_state().await;
        let capacity = forced_capacity(&state);
        capacity.check_now(state.db().pool()).await.unwrap();
        let interval_id = capacity
            .status()
            .active_interval_id
            .expect("the forced floor opens an interval");
        let state = state.with_capacity(capacity.clone());

        // One optional series, skipped twice inside the ingestion transaction.
        let mut tx = crate::database::begin(state.db().pool()).await.unwrap();
        for observed_at in ["2026-08-12T00:00:00Z", "2026-08-12T00:01:00Z"] {
            crate::capacity::record_skipped_series(
                &mut tx,
                &interval_id,
                crate::capacity::SkippedScope::Node,
                "node-a",
                "process_cpu_percent",
                "",
                observed_at,
            )
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();

        let response = capacity_overview(
            State(state.clone()),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["enabled"], true);
        assert_eq!(body["protected"], true);
        assert_eq!(body["activeIntervalId"], interval_id);
        assert_eq!(
            body["pauseBelowBytes"],
            crate::capacity::CapacityConfig::MAX_PERSISTED_BYTES
        );
        let intervals = body["recentIntervals"].as_array().unwrap();
        assert_eq!(intervals.len(), 1);
        let interval = &intervals[0];
        assert_eq!(interval["startedReason"], "low_space");
        assert!(interval["endedAt"].is_null());
        assert_eq!(interval["skippedSampleCount"], 2);
        assert_eq!(interval["skippedSeriesTotal"], 1);
        assert_eq!(interval["skippedSeries"][0]["scopeKind"], "node");
        assert_eq!(interval["skippedSeries"][0]["scopeKey"], "node-a");
        assert_eq!(
            interval["skippedSeries"][0]["metric"],
            "process_cpu_percent"
        );
        assert_eq!(
            interval["skippedSeries"][0]["firstSkippedAt"],
            "2026-08-12T00:00:00Z"
        );
        assert_eq!(
            interval["skippedSeries"][0]["lastSkippedAt"],
            "2026-08-12T00:01:00Z"
        );
    }

    #[tokio::test]
    async fn operations_list_filters_and_cancel_terminal_conflicts() {
        let (_dir, state) = test_state().await;
        let response = doctor_run(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let operation_id = body["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        while crate::operations::process_operations(&state).await.unwrap() > 0 {}

        // Filtered list shows the finished doctor run.
        let response = operations_list(
            State(state.clone()),
            Query(OperationsQuery {
                status: Some("succeeded_with_warnings".to_owned()),
                kind: Some("doctor_run".to_owned()),
                limit: None,
            }),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body.as_array().unwrap().len(), 1);
        assert_eq!(body[0]["operationId"], operation_id);

        // Invalid filters are rejected.
        let response = operations_list(
            State(state.clone()),
            Query(OperationsQuery {
                status: Some("nonsense".to_owned()),
                kind: None,
                limit: None,
            }),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // Terminal operations cannot be cancelled.
        let response = cancel_operation(
            State(state.clone()),
            Path(operation_id.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);

        // Detail exposes request id and audit link.
        let response = operation_detail(
            State(state),
            Path(operation_id),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["operation"]["requestId"], "req-ops-1");
        assert!(body["operation"]["auditEventId"].as_i64().unwrap() > 0);
        assert_eq!(body["cancellable"], false);
    }

    #[tokio::test]
    async fn queued_operation_cancels_immediately_and_is_audited() {
        let (_dir, state) = test_state().await;
        let response = queue_retention_run(&state, None).await;
        let body = body_json(response).await;
        let operation_id = body["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();

        let response = cancel_operation(
            State(state.clone()),
            Path(operation_id.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["operation"]["operation"]["status"], "cancelled");
        assert!(body["auditEventId"].as_i64().unwrap() > 0);
        // Story 40: a run cancelled while queued records that it executed
        // nothing and how much work it stopped short of, against the plan it was
        // authorized to execute.
        assert_eq!(body["operation"]["result"]["cancelled"]["phase"], "queued");
        assert_eq!(body["operation"]["result"]["cancelled"]["releasedRows"], 0);
        let plan = recorded_plan(&state, &operation_id).await;
        let planned = plan["plan"].as_array().unwrap().len() as i64;
        assert!(planned > 0);
        assert_eq!(
            body["operation"]["result"]["cancelled"]["remainingTargets"],
            planned
        );
        assert_eq!(body["operation"]["result"]["previewId"], plan["previewId"]);
        assert!(
            body["operation"]["result"]["cancelled"]["note"]
                .as_str()
                .unwrap()
                .contains("never rolls a release back")
        );
        let audit: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE event_kind='operation_cancelled' AND target_id=$1")
                .bind(&operation_id)
                .fetch_one(state.db().pool()).await.unwrap();
        assert_eq!(audit, 1);
        // The worker must not resurrect the cancelled operation.
        let processed = crate::operations::process_operations(&state).await.unwrap();
        assert_eq!(processed, 0);
        let status: String =
            sqlx::query_scalar("SELECT status FROM operations WHERE operation_id=$1")
                .bind(&operation_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(status, "cancelled");
    }

    #[tokio::test]
    async fn coverage_state_stays_inspectable_while_a_run_is_running() {
        let (_dir, state) = test_state().await;
        seed_old_data(&state).await;
        let pool = state.db().pool();
        let response = queue_retention_run(&state, None).await;
        let body = body_json(response).await;
        let operation_id = body["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        // One worker step claims the operation and deletes one batch; the
        // run stays `running` with more batches to go.
        crate::operations::process_operations(&state).await.unwrap();
        let status: String =
            sqlx::query_scalar("SELECT status FROM operations WHERE operation_id=$1")
                .bind(&operation_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(status, "running");
        // The coverage clarification: aggregate projections and their
        // freshness/coverage state remain inspectable mid-run — high-water
        // mark, coverage interval, and counters are untouched and readable.
        let protected: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT historical_high_watermark, cumulative_block_count, cumulative_transaction_count, cumulative_self_seal_count FROM block_history_state WHERE node_id='ops-node'",
        )
        .fetch_one(pool).await.unwrap();
        assert_eq!(protected, (2, 2, 4, 0));
        let coverage: (i64, i64, String) = sqlx::query_as(
            "SELECT first_height, last_height, status FROM block_coverage_intervals WHERE node_id='ops-node'",
        )
        .fetch_one(pool).await.unwrap();
        assert_eq!(coverage, (0, 2, "covered".to_owned()));
        // Mid-run, the raw family has not been reached yet (families run in
        // catalog order); the key fact is that the protected projections
        // above stayed readable and unchanged while the run is in flight.
        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM block_summaries WHERE block_number = 1")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(remaining, 1);
        // Let the run finish; the protected state still holds.
        while crate::operations::process_operations(&state).await.unwrap() > 0 {}
        let protected: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT historical_high_watermark, cumulative_block_count, cumulative_transaction_count, cumulative_self_seal_count FROM block_history_state WHERE node_id='ops-node'",
        )
        .fetch_one(pool).await.unwrap();
        assert_eq!(protected, (2, 2, 4, 0));
    }

    #[tokio::test]
    async fn retention_run_slims_old_receipt_bodies_without_touching_identity_or_recent_rows() {
        let (_dir, state) = test_state().await;
        let pool = state.db().pool();
        let now = crate::auth::now_utc();
        let old = crate::auth::format_rfc3339(now - time::Duration::days(31));
        let fresh = crate::auth::format_rfc3339(now - time::Duration::days(1));
        sqlx::query("INSERT INTO agents (agent_id, agent_epoch, created_at, updated_at) VALUES ('slim-agent', 1, $1, $2)")
            .bind(&fresh)
            .bind(&fresh)
            .execute(pool)
            .await
            .unwrap();
        let body = |tag: &str| {
            serde_json::to_vec(&json!({
                "report_id": tag,
                "disposition": "accepted",
                "report_body_sha256": "a".repeat(64),
                "server_version": "x",
                "supported_protocol_majors": [1, 2],
                "server_time": "2026-01-01T00:00:00Z",
                "rotation_hint": null,
                "inventory": "accepted",
                "rejections": [],
                "nodes": [{"node_id": "node-a"}],
                "samples": [{"kind": "block"}],
            }))
            .unwrap()
        };
        let insert = "INSERT INTO agent_report_receipts (report_id, agent_id, agent_epoch, boot_id, report_sequence, report_body_sha256, disposition, receipt_body, received_at) VALUES ($1, 'slim-agent', 1, 'boot-a', $2, $3, 'accepted', $4, $5)";
        for (report_id, sequence, received_at) in
            [("slim-old", 1_i64, &old), ("slim-fresh", 2_i64, &fresh)]
        {
            sqlx::query(insert)
                .bind(report_id)
                .bind(sequence)
                .bind("a".repeat(64))
                .bind(body(report_id))
                .bind(received_at)
                .execute(pool)
                .await
                .unwrap();
        }

        let response =
            queue_retention_run(&state, Some(vec!["report_receipt_body".to_owned()])).await;
        assert_eq!(response.status(), StatusCode::OK);
        while crate::operations::process_operations(&state).await.unwrap() > 0 {}

        let (slimmed, disposition, hash, body_bytes): (Option<String>, String, String, Vec<u8>) =
            sqlx::query_as("SELECT receipt_slimmed_at, disposition, report_body_sha256, receipt_body FROM agent_report_receipts WHERE report_id = 'slim-old'")
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(slimmed.is_some(), "the old receipt body was not slimmed");
        assert_eq!(disposition, "accepted");
        assert_eq!(hash, "a".repeat(64));
        let body_text = String::from_utf8(body_bytes).expect("a receipt body is UTF-8 JSON");
        let value: Value = serde_json::from_str(&body_text).unwrap();
        assert_eq!(value["nodes"], json!([]));
        assert_eq!(value["samples"], json!([]));

        let (fresh_slimmed, fresh_bytes): (Option<String>, Vec<u8>) = sqlx::query_as(
            "SELECT receipt_slimmed_at, receipt_body FROM agent_report_receipts WHERE report_id = 'slim-fresh'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let fresh_body = String::from_utf8(fresh_bytes).expect("a receipt body is UTF-8 JSON");
        assert!(fresh_slimmed.is_none());
        assert!(
            !serde_json::from_str::<Value>(&fresh_body).unwrap()["nodes"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn running_backup_and_doctor_cancellations_are_honoured() {
        let (_dir, state) = test_state().await;
        let pool = state.db().pool();
        let now = crate::auth::format_rfc3339(crate::auth::now_utc());
        // Simulate the race: the operation is already running when the
        // Owner's cancellation lands (cancel_requested set mid-step). The
        // domain functions must finalize Cancelled, never overwrite it.
        sqlx::query("INSERT INTO operations (operation_id, kind, status, cancel_requested, created_at, params_json, warnings_json, errors_json) VALUES ('race-backup', 'backup_create', 'running', 1, $1, '{}', '[]', '[]')")
            .bind(&now).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO operations (operation_id, kind, status, cancel_requested, created_at, params_json, warnings_json, errors_json) VALUES ('race-doctor', 'doctor_run', 'running', 1, $1, '{}', '[]', '[]')")
            .bind(&now).execute(pool).await.unwrap();
        crate::operations::process_operations(&state).await.unwrap();
        crate::operations::process_operations(&state).await.unwrap();
        let cancelled: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM operations WHERE status='cancelled' AND operation_id IN ('race-backup', 'race-doctor')",
        )
        .fetch_one(pool).await.unwrap();
        assert_eq!(cancelled, 2);
        // A cancelled backup never leaves an artifact behind.
        let artifacts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM backup_artifacts")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(artifacts, 0);
    }

    #[tokio::test]
    async fn running_operation_cancel_flag_stops_the_next_batch() {
        let (_dir, state) = test_state().await;
        seed_old_data(&state).await;
        let response = queue_retention_run(&state, None).await;
        let body = body_json(response).await;
        let operation_id = body["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        // Start the run (mark running + first batch).
        crate::operations::process_operations(&state).await.unwrap();
        let response = cancel_operation(
            State(state.clone()),
            Path(operation_id.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        // The next worker step honours the cancel flag.
        crate::operations::process_operations(&state).await.unwrap();
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT status, result_json FROM operations WHERE operation_id=$1")
                .bind(&operation_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(row.0, "cancelled");
        // Story 40: a run stopped mid-plan records the rows it already released
        // and the work it stopped short of, so a partial release is never read as
        // a finished run and never silently rolled back.
        let outcome: Value = serde_json::from_str(&row.1.unwrap()).unwrap();
        assert_eq!(outcome["cancelled"]["phase"], "running");
        let plan = recorded_plan(&state, &operation_id).await;
        let entries = plan["plan"].as_array().unwrap();
        let released: i64 = entries
            .iter()
            .map(|entry| entry["deleted"].as_i64().unwrap_or(0))
            .sum();
        assert_eq!(outcome["cancelled"]["releasedRows"], released);
        let remaining = entries
            .iter()
            .filter(|entry| entry["done"] != Value::Bool(true))
            .count() as i64;
        assert_eq!(outcome["cancelled"]["remainingTargets"], remaining);
        assert!(
            remaining >= 1,
            "the run must be stopped with work still recorded as pending"
        );
        assert_eq!(outcome["previewId"], plan["previewId"]);
        assert!(
            outcome["cancelled"]["note"]
                .as_str()
                .unwrap()
                .contains("never rolls a release back")
        );
    }

    #[cfg_attr(
        storage_postgres,
        ignore = "it builds an offline SQLite backup with VACUUM INTO"
    )]
    #[tokio::test]
    async fn restore_validate_and_submit_refuse_while_the_server_runs() {
        if !crate::test_support::skip_unless_sqlite(
            "it builds an offline SQLite backup with VACUUM INTO",
        ) {
            return;
        }
        let (_dir, state) = test_state().await;
        let pool = state.db().pool();

        // Produce a real backup artifact through the offline creation path.
        crate::backup::create_offline(&state).await.unwrap();
        let artifact_id = sqlx::query_scalar::<_, String>(
            "SELECT artifact_id FROM backup_artifacts ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let filename = format!("platpulse-{artifact_id}.db");
        let artifact_path = _dir.path().join("backups").join(&filename);

        // Read-only validation passes for the untouched artifact.
        let response = restore_validate(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&RestoreValidateRequest {
                artifact_id: artifact_id.clone(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["checksumOk"], true);
        assert_eq!(body["integrityOk"], true);
        assert_eq!(body["schemaCompatible"], true);
        assert_eq!(body["filename"], filename.as_str());
        assert_eq!(
            body["currentSchemaVersion"],
            crate::database::SERVER_SCHEMA_VERSION
        );
        assert!(body["error"].is_null());

        // Unknown identity is a typed 404.
        let response = restore_validate(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&RestoreValidateRequest {
                artifact_id: "unknown".to_owned(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "restore_artifact_not_found");

        // The typed confirmation must equal the artifact file base name.
        let response = restore_submit(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&RestoreSubmitRequest {
                artifact_id: artifact_id.clone(),
                confirmation: "wrong-name.db".to_owned(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "restore_confirmation_mismatch");

        // A correct submission queues the `restore` Operation immediately.
        let response = restore_submit(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&RestoreSubmitRequest {
                artifact_id: artifact_id.clone(),
                confirmation: filename.clone(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let operation_id = body["operation"]["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(body["operation"]["operation"]["kind"], "restore");
        assert!(body["auditEventId"].as_i64().unwrap() > 0);

        // Run the worker: the restore validates, then is refused before any
        // mutation (exclusive stopped-Server condition); the current
        // database stays authoritative.
        while crate::operations::process_operations(&state).await.unwrap() > 0 {}
        let detail = load_operation_detail(pool, &operation_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(detail.operation.status, "failed");
        assert_eq!(detail.errors[0].code, crate::restore::ERROR_SERVER_RUNNING);
        let result = detail.result.unwrap();
        assert_eq!(result["validation"]["checksum"], "ok");
        assert_eq!(result["refusal"], crate::restore::ERROR_SERVER_RUNNING);
        // No safety copy or replacement happened; the Owner still exists
        // and the artifact metadata is untouched.
        let owners: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE role='owner'")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(owners, 1);
        let verification: String =
            sqlx::query_scalar("SELECT verification FROM backup_artifacts WHERE artifact_id = $1")
                .bind(&artifact_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(verification, "pending");
        // The attempt is audited end-to-end (started + finished).
        let audits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE target_id = $1 AND event_kind IN ('restore_started', 'operation_finished')",
        )
        .bind(&operation_id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(audits, 2);

        // A tampered artifact reports the checksum failure as a validation
        // outcome (200), never as a mutation.
        std::fs::write(&artifact_path, b"tampered").unwrap();
        let response = restore_validate(
            State(state.clone()),
            mutation_headers(),
            Extension(session()),
            Extension(request_id()),
            json_body(&RestoreValidateRequest {
                artifact_id: artifact_id.clone(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["checksumOk"], false);
        assert_eq!(body["error"], "restore_checksum_mismatch");
        assert!(body["message"].as_str().unwrap().contains("checksum"));
        // The short-circuited checks are reported as not reached (null),
        // never as passing.
        assert!(body["integrityOk"].is_null());
        assert!(body["schemaCompatible"].is_null());
    }

    #[tokio::test]
    async fn cancel_operation_concurrent_with_finalize_never_reverts_succeeded_to_running() {
        let (_dir, state) = test_state().await;
        let pool = state.db().pool();

        for round in 0..40 {
            let op_id = format!("op-cancel-race-{round}");
            let req_id = format!("req-cancel-race-{round}");
            let now = "2026-01-01T00:00:00Z";
            sqlx::query(
                "INSERT INTO operations (operation_id, kind, status, progress_percent, request_id, params_json, warnings_json, errors_json, created_by_user_id, created_at, started_at) VALUES ($1, 'backup_create', 'running', 50, $2, '{}', '[]', '[]', 'owner', $3, $3)",
            )
            .bind(&op_id)
            .bind(&req_id)
            .bind(now)
            .execute(pool)
            .await
            .unwrap();

            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
            let cancel_fut = {
                let state = state.clone();
                let op_id = op_id.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                tokio::spawn(async move {
                    barrier.wait().await;
                    cancel_operation(
                        State(state),
                        Path(op_id),
                        mutation_headers(),
                        Extension(session()),
                        Extension(request_id()),
                    )
                    .await
                })
            };
            let finalize_fut = {
                let state = state.clone();
                let op_id = op_id.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                tokio::spawn(async move {
                    barrier.wait().await;
                    crate::operations::finalize(
                        &state,
                        &op_id,
                        crate::operations::STATUS_SUCCEEDED,
                        Some(&json!({ "ok": true })),
                        &[],
                    )
                    .await
                    .unwrap();
                })
            };

            let (cancel_res, finalize_res) = tokio::join!(cancel_fut, finalize_fut);
            let cancel_response = cancel_res.unwrap();
            finalize_res.unwrap();

            let (db_status, cancel_requested): (String, i64) = sqlx::query_as(
                "SELECT status, cancel_requested FROM operations WHERE operation_id = $1",
            )
            .bind(&op_id)
            .fetch_one(pool)
            .await
            .unwrap();

            assert_eq!(
                db_status,
                crate::operations::STATUS_SUCCEEDED,
                "round {round}: cancel_operation must never overwrite 'succeeded' back to 'running' (cancel status={}, cancel_requested={cancel_requested})",
                cancel_response.status()
            );
            assert!(
                matches!(
                    cancel_response.status(),
                    StatusCode::OK | StatusCode::CONFLICT
                ),
                "unexpected cancel status: {}",
                cancel_response.status()
            );
            let cancel_audits: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM audit_events WHERE target_id = $1 AND event_kind = 'operation_cancelled'",
            )
            .bind(&op_id)
            .fetch_one(pool)
            .await
            .unwrap();
            if cancel_response.status() == StatusCode::CONFLICT {
                assert_eq!(cancel_audits, 0);
                assert_eq!(cancel_requested, 0);
            } else {
                assert_eq!(cancel_audits, 1);
                assert_eq!(cancel_requested, 1);
            }
        }
    }

    #[tokio::test]
    async fn concurrent_update_retention_policy_enforces_cas() {
        let (_dir, state) = test_state().await;
        let pool = state.db().pool();

        for round in 0..15 {
            let overview_res = retention_overview(
                State(state.clone()),
                Extension(session()),
                Extension(request_id()),
            )
            .await;
            let overview = body_json(overview_res).await;
            let expected_version = overview["policies"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["family"] == "peer_presence_interval")
                .unwrap()["policyVersion"]
                .as_str()
                .unwrap()
                .to_owned();

            let days_a = 15 + round;
            let days_b = 45 + round;
            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
            let t1 = tokio::spawn({
                let state = state.clone();
                let ver = expected_version.clone();
                let b = std::sync::Arc::clone(&barrier);
                async move {
                    b.wait().await;
                    update_retention_policy(
                        State(state),
                        Path("peer_presence_interval".to_owned()),
                        mutation_headers(),
                        Extension(session()),
                        Extension(request_id()),
                        json_body(&RetentionPolicyUpdateRequest {
                            retention_days: days_a,
                            expected_policy_version: ver,
                        }),
                    )
                    .await
                }
            });
            let t2 = tokio::spawn({
                let state = state.clone();
                let ver = expected_version;
                let b = std::sync::Arc::clone(&barrier);
                async move {
                    b.wait().await;
                    update_retention_policy(
                        State(state),
                        Path("peer_presence_interval".to_owned()),
                        mutation_headers(),
                        Extension(session()),
                        Extension(request_id()),
                        json_body(&RetentionPolicyUpdateRequest {
                            retention_days: days_b,
                            expected_policy_version: ver,
                        }),
                    )
                    .await
                }
            });
            let (r1, r2) = tokio::join!(t1, t2);
            let (r1, r2) = (r1.unwrap(), r2.unwrap());
            let mut statuses = [r1.status(), r2.status()];
            statuses.sort_by_key(|s| s.as_u16());
            assert_eq!(
                statuses,
                [StatusCode::OK, StatusCode::CONFLICT],
                "round {round}: concurrent update_retention_policy must yield 200 + 409"
            );

            let audits: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM audit_events WHERE event_kind = 'retention_policy_updated' AND target_id = 'peer_presence_interval'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            assert_eq!(
                audits,
                round + 1,
                "round {round}: only winning policy update may write audit"
            );
        }
    }
}
