//! Owner-only access management (issue #47, design §10.2, §8.4):
//! People and role controls, coarse Human Session review and revoke, the
//! immutable redacted Audit listing, and the anonymous Home (Guest) toggle.
//!
//! Every mutation revalidates the browser trust boundary (JSON content
//! type, exact Origin, session CSRF token), commits atomically with its
//! Audit row, and publishes an Admin invalidation so other Owner tabs
//! refetch authoritative REST. The final valid Owner is never disabled or
//! demoted; password/role/disabled mutations revoke the affected user's
//! Sessions immediately. People DTOs never carry password hashes,
//! credentials, session tokens, or raw network data; the Audit listing is
//! allowlisted and its details are redacted by construction.

use crate::http::realtime::{AdminResource, ResetReason};
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::{
    IdentityError, SiteAccessMode, authorization_generation, count_enabled_owners, format_rfc3339,
    hash_password_async, now_utc, revoke_user_sessions, site_access_mode, validate_password,
    validate_username,
};
use crate::http::admin::{mutation_error, mutation_guard_ok, storage_failure};
use crate::http::{AppState, AuthenticatedSession, ROUTE_GROUP_HEADER, RequestId};

/// One allowlisted Person row. Passwords, hashes, and credentials never
/// leave the Server (design §10.2: People review is safe on ordinary
/// screens).
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Person {
    pub user_id: String,
    pub username: String,
    pub role: String,
    pub disabled: bool,
    pub created_at: String,
    /// Active (non-revoked, non-expired) Session count; never session material.
    pub session_count: i64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PeopleResponse {
    pub users: Vec<Person>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreatePersonRequest {
    pub username: String,
    pub password: String,
    pub role: String,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PersonRoleRequest {
    pub role: String,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PersonStatusRequest {
    pub disabled: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResetPasswordRequest {
    pub password: String,
}

/// One coarse, non-sensitive Session row (design §10.2): creation, last
/// activity, expiry, and a coarse client hint — never the token, a full
/// User-Agent, or a raw IP. `lastSeenAt` is activity evidence only;
/// `expiresAt` alone decides when the Session ends.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionItem {
    pub session_id: String,
    pub user_id: String,
    pub username: String,
    pub role: String,
    pub client_hint: String,
    pub created_at: String,
    pub last_seen_at: String,
    pub expires_at: String,
    pub current: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionsResponse {
    pub sessions: Vec<SessionItem>,
}

/// Explicit JSON body for Session revoke mutations. The revoke carries no
/// parameters, but declaring a body keeps the browser trust boundary
/// uniform: every Admin mutation is a JSON request with the synchronizer
/// CSRF header (design §10.2), including bodyless ones.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RevokeSessionRequest {}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RevokeSessionResponse {
    pub session_id: String,
    pub revoked_at: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RevokeOthersResponse {
    pub revoked_count: i64,
}

/// One immutable, redacted Audit row. `details` is the stored `after_json`
/// body, which is redacted by construction (ids, instants, and counts only
/// — never passwords, tokens, credentials, endpoints, raw peer IPs, or
/// complete request bodies).
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuditItem {
    pub audit_event_id: i64,
    pub event_kind: String,
    pub actor_username: Option<String>,
    pub target_kind: String,
    pub target_id: String,
    pub created_at: String,
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuditResponse {
    pub items: Vec<AuditItem>,
    /// Cursor for the next older page; absent when the listing is complete.
    pub next_before: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    pub limit: Option<i64>,
    pub event_kind: Option<String>,
    pub target_kind: Option<String>,
    pub before: Option<i64>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AccessSettingsResponse {
    pub mode: String,
    pub authorization_generation: i64,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AccessSettingsRequest {
    pub mode: String,
    pub confirmed: bool,
}

#[derive(Debug, sqlx::FromRow)]
struct PersonRow {
    user_id: String,
    username: String,
    role: String,
    disabled_at: Option<String>,
    created_at: String,
    session_count: i64,
}

fn person_dto(row: PersonRow) -> Person {
    Person {
        user_id: row.user_id,
        username: row.username,
        role: row.role,
        disabled: row.disabled_at.is_some(),
        created_at: row.created_at,
        session_count: row.session_count,
    }
}

/// Owner-only People listing (design §10.2): every human principal with
/// role, disabled state, and active Session count. Passwords and
/// credentials are never projected.
#[utoipa::path(
    get,
    path = "/api/admin/v1/people",
    tag = "admin",
    responses((status = 200, body = PeopleResponse), (status = 403, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn people_list(
    State(state): State<AppState>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    let now_text = format_rfc3339(now_utc());
    let rows = sqlx::query_as::<_, PersonRow>(
        "SELECT u.user_id, u.username, u.role, u.disabled_at, u.created_at,
                COUNT(s.session_id) AS session_count
           FROM users u
           LEFT JOIN sessions s ON s.user_id = u.user_id AND s.revoked_at IS NULL AND s.expires_at > $1
          GROUP BY u.user_id
          ORDER BY u.created_at, u.username",
    )
    .bind(&now_text)
    .fetch_all(state.db().pool())
    .await;
    match rows {
        Ok(rows) => Json(PeopleResponse {
            users: rows.into_iter().map(person_dto).collect(),
        })
        .into_response(),
        Err(error) => storage_failure(&state, &request_id.0, &error),
    }
}

/// Owner-only user creation (design §10.2: Owners may create accounts; no
/// public registration). The password is hashed with Argon2id and never
/// stored or returned in plaintext; the Audit row carries only the
/// username and role.
#[utoipa::path(
    post,
    path = "/api/admin/v1/people",
    tag = "admin",
    request_body = CreatePersonRequest,
    responses((status = 200, body = Person), (status = 400, body = crate::http::ApiErrorBody), (status = 403, body = crate::http::ApiErrorBody), (status = 409, body = crate::http::ApiErrorBody), (status = 500, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn create_person(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if !mutation_guard_ok(&headers, &state, &principal) {
        return mutation_error(
            &request_id.0,
            StatusCode::FORBIDDEN,
            "csrf_validation_failed",
            "mutation validation failed",
        );
    }
    let body: CreatePersonRequest = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(_) => {
            return mutation_error(
                &request_id.0,
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "request body is invalid",
            );
        }
    };
    if let Err(reason) = validate_username(&body.username) {
        return field_error(&request_id.0, "invalid_username", reason, &["username"]);
    }
    if let Err(reason) = validate_password(&body.password) {
        return field_error(&request_id.0, "invalid_password", reason, &["password"]);
    }
    if body.role != "owner" && body.role != "viewer" {
        return field_error(
            &request_id.0,
            "invalid_role",
            "role must be owner or viewer",
            &["role"],
        );
    }
    let password_hash = match hash_password_async(body.password.as_bytes().to_vec()).await {
        Ok(hash) => hash,
        Err(error) => {
            tracing::error!(error = %error, "password hashing failed");
            return mutation_error(
                &request_id.0,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Server could not complete the request",
            );
        }
    };
    match crate::auth::create_user(
        state.db(),
        &principal.0.user_id,
        &body.username,
        &body.role,
        &password_hash,
    )
    .await
    {
        Ok(user_id) => {
            state
                .admin_realtime()
                .publish(AdminResource::Access, None::<String>);
            // The user row committed with zero Sessions; return the same
            // allowlisted DTO the listing would produce.
            Json(Person {
                user_id,
                username: body.username,
                role: body.role,
                disabled: false,
                created_at: format_rfc3339(now_utc()),
                session_count: 0,
            })
            .into_response()
        }
        Err(IdentityError::UsernameTaken(_)) => mutation_error(
            &request_id.0,
            StatusCode::CONFLICT,
            "username_taken",
            "this username is already in use",
        ),
        Err(IdentityError::Database(error)) => storage_failure(&state, &request_id.0, &error),
        Err(IdentityError::InvalidRole) => mutation_error(
            &request_id.0,
            StatusCode::BAD_REQUEST,
            "invalid_role",
            "role must be owner or viewer",
        ),
    }
}

/// The mutation outcomes shared by role/status/password changes.
enum PersonMutation {
    Role,
    Disabled,
    PasswordReset,
    Protected,
}

/// Outcomes of a Session revoke: success carries the revoked instant;
/// `AlreadyRevoked` and `NotFound` distinguish a revoke race from an
/// unknown Session.
enum RevokeOutcome {
    Revoked { revoked_at: String },
    AlreadyRevoked,
    NotFound,
}

/// Load a user row inside a transaction and apply the final-Owner guard:
/// the last enabled Owner cannot be disabled or demoted (design §10.2).
/// Returns `None` when the user does not exist.
async fn load_user_for_mutation(
    tx: &mut sqlx::AnyConnection,
    user_id: &str,
) -> Result<Option<(String, String, Option<String>)>, sqlx::Error> {
    sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT username, role, disabled_at FROM users WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
}

/// Fetch one Person DTO after a mutation committed (allowlisted view).
/// Ok(None) means the user no longer exists; a failed read stays an error.
async fn person_after_mutation(
    state: &AppState,
    user_id: &str,
) -> Result<Option<Person>, sqlx::Error> {
    let now_text = format_rfc3339(now_utc());
    sqlx::query_as::<_, PersonRow>(
        "SELECT u.user_id, u.username, u.role, u.disabled_at, u.created_at,
                COUNT(s.session_id) AS session_count
           FROM users u
           LEFT JOIN sessions s ON s.user_id = u.user_id AND s.revoked_at IS NULL AND s.expires_at > $2
          WHERE u.user_id = $1
          GROUP BY u.user_id",
    )
    .bind(user_id)
    .bind(&now_text)
    .fetch_optional(state.db().pool())
    .await
    .map(|row| row.map(person_dto))
}

/// Owner-only role change (design §10.2). The final valid Owner is
/// protected; a role change revokes every Session of the affected user
/// immediately, which closes their bound Public/Admin streams on the next
/// revalidation.
#[utoipa::path(
    put,
    path = "/api/admin/v1/people/{user_id}/role",
    tag = "admin",
    params(("user_id" = String, Path, description = "User ID")),
    request_body = PersonRoleRequest,
    responses((status = 200, body = Person), (status = 400, body = crate::http::ApiErrorBody), (status = 403, body = crate::http::ApiErrorBody), (status = 404, body = crate::http::ApiErrorBody), (status = 409, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn set_person_role(
    State(state): State<AppState>,
    Path(user_id): Path<String>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if !mutation_guard_ok(&headers, &state, &principal) {
        return mutation_error(
            &request_id.0,
            StatusCode::FORBIDDEN,
            "csrf_validation_failed",
            "mutation validation failed",
        );
    }
    let body: PersonRoleRequest = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(_) => {
            return mutation_error(
                &request_id.0,
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "request body is invalid",
            );
        }
    };
    if body.role != "owner" && body.role != "viewer" {
        return mutation_error(
            &request_id.0,
            StatusCode::BAD_REQUEST,
            "invalid_role",
            "role must be owner or viewer",
        );
    }
    let owner_fence = state.write_fences().access_owners.lock().await;
    let mut tx = match crate::database::begin(state.db().pool()).await {
        Ok(tx) => tx,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let outcome: Result<Option<PersonMutation>, sqlx::Error> = async {
        let Some((username, current_role, disabled_at)) =
            load_user_for_mutation(&mut tx, &user_id).await?
        else {
            return Ok(None);
        };
        if current_role == "owner"
            && disabled_at.is_none()
            && body.role == "viewer"
            && count_enabled_owners(&mut *tx).await? <= 1
        {
            return Ok(Some(PersonMutation::Protected));
        }
        sqlx::query("UPDATE users SET role = $1, updated_at = $2 WHERE user_id = $3")
            .bind(&body.role)
            .bind(format_rfc3339(now_utc()))
            .bind(&user_id)
            .execute(&mut *tx)
            .await?;
        revoke_user_sessions(&mut tx, &user_id).await?;
        let after = serde_json::json!({ "username": username, "role": body.role });
        crate::auth::insert_audit_event(
            &mut *tx,
            Some(&principal.0.user_id),
            "user_role_changed",
            "user",
            &username,
            Some(&after),
        )
        .await?;
        Ok(Some(PersonMutation::Role))
    }
    .await;
    match outcome {
        Ok(Some(PersonMutation::Protected)) => {
            let _ = tx.rollback().await;
            mutation_error(
                &request_id.0,
                StatusCode::CONFLICT,
                "final_owner_protected",
                "the final valid Owner cannot be demoted",
            )
        }
        Ok(Some(PersonMutation::Role)) => {
            if let Err(error) = tx.commit().await {
                return storage_failure(&state, &request_id.0, &error);
            }
            drop(owner_fence);
            state.db().notify_auth_changed();
            state
                .admin_realtime()
                .publish(AdminResource::Access, None::<String>);
            match person_after_mutation(&state, &user_id).await {
                Ok(Some(person)) => Json(person).into_response(),
                Err(error) => storage_failure(&state, &request_id.0, &error),
                Ok(None) => mutation_error(
                    &request_id.0,
                    StatusCode::NOT_FOUND,
                    "user_not_found",
                    "user not found",
                ),
            }
        }
        Ok(None) => {
            let _ = tx.rollback().await;
            mutation_error(
                &request_id.0,
                StatusCode::NOT_FOUND,
                "user_not_found",
                "user not found",
            )
        }
        Ok(Some(PersonMutation::Disabled)) | Ok(Some(PersonMutation::PasswordReset)) => {
            unreachable!("role mutation only produces role outcomes")
        }
        Err(error) => {
            let _ = tx.rollback().await;
            storage_failure(&state, &request_id.0, &error)
        }
    }
}

/// Owner-only enable/disable (design §10.2). The final valid Owner cannot
/// be disabled; disabling a user revokes all of their Sessions
/// immediately, which closes their bound streams.
#[utoipa::path(
    put,
    path = "/api/admin/v1/people/{user_id}/status",
    tag = "admin",
    params(("user_id" = String, Path, description = "User ID")),
    request_body = PersonStatusRequest,
    responses((status = 200, body = Person), (status = 400, body = crate::http::ApiErrorBody), (status = 403, body = crate::http::ApiErrorBody), (status = 404, body = crate::http::ApiErrorBody), (status = 409, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn set_person_status(
    State(state): State<AppState>,
    Path(user_id): Path<String>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if !mutation_guard_ok(&headers, &state, &principal) {
        return mutation_error(
            &request_id.0,
            StatusCode::FORBIDDEN,
            "csrf_validation_failed",
            "mutation validation failed",
        );
    }
    let body: PersonStatusRequest = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(_) => {
            return mutation_error(
                &request_id.0,
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "request body is invalid",
            );
        }
    };
    let owner_fence = state.write_fences().access_owners.lock().await;
    let mut tx = match crate::database::begin(state.db().pool()).await {
        Ok(tx) => tx,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let outcome: Result<Option<PersonMutation>, sqlx::Error> = async {
        let Some((username, current_role, disabled_at)) =
            load_user_for_mutation(&mut tx, &user_id).await?
        else {
            return Ok(None);
        };
        if body.disabled
            && current_role == "owner"
            && disabled_at.is_none()
            && count_enabled_owners(&mut *tx).await? <= 1
        {
            return Ok(Some(PersonMutation::Protected));
        }
        let disabled_value = if body.disabled {
            Some(format_rfc3339(now_utc()))
        } else {
            None
        };
        sqlx::query("UPDATE users SET disabled_at = $1, updated_at = $2 WHERE user_id = $3")
            .bind(&disabled_value)
            .bind(format_rfc3339(now_utc()))
            .bind(&user_id)
            .execute(&mut *tx)
            .await?;
        if body.disabled {
            revoke_user_sessions(&mut tx, &user_id).await?;
        }
        let after = serde_json::json!({ "username": username, "disabled": body.disabled });
        crate::auth::insert_audit_event(
            &mut *tx,
            Some(&principal.0.user_id),
            if body.disabled {
                "user_disabled"
            } else {
                "user_enabled"
            },
            "user",
            &username,
            Some(&after),
        )
        .await?;
        Ok(Some(PersonMutation::Disabled))
    }
    .await;
    match outcome {
        Ok(Some(PersonMutation::Protected)) => {
            let _ = tx.rollback().await;
            mutation_error(
                &request_id.0,
                StatusCode::CONFLICT,
                "final_owner_protected",
                "the final valid Owner cannot be disabled",
            )
        }
        Ok(Some(PersonMutation::Disabled)) => {
            if let Err(error) = tx.commit().await {
                return storage_failure(&state, &request_id.0, &error);
            }
            drop(owner_fence);
            state.db().notify_auth_changed();
            state
                .admin_realtime()
                .publish(AdminResource::Access, None::<String>);
            match person_after_mutation(&state, &user_id).await {
                Ok(Some(person)) => Json(person).into_response(),
                Err(error) => storage_failure(&state, &request_id.0, &error),
                Ok(None) => mutation_error(
                    &request_id.0,
                    StatusCode::NOT_FOUND,
                    "user_not_found",
                    "user not found",
                ),
            }
        }
        Ok(None) => {
            let _ = tx.rollback().await;
            mutation_error(
                &request_id.0,
                StatusCode::NOT_FOUND,
                "user_not_found",
                "user not found",
            )
        }
        Ok(Some(PersonMutation::Role)) | Ok(Some(PersonMutation::PasswordReset)) => {
            unreachable!("status mutation only produces status outcomes")
        }
        Err(error) => {
            let _ = tx.rollback().await;
            storage_failure(&state, &request_id.0, &error)
        }
    }
}

/// Owner-only password reset (design §10.2: Owners may reset accounts).
/// The new password is hashed and never returned; all Sessions of the
/// user are revoked immediately so old state cannot continue.
#[utoipa::path(
    post,
    path = "/api/admin/v1/people/{user_id}/reset-password",
    tag = "admin",
    params(("user_id" = String, Path, description = "User ID")),
    request_body = ResetPasswordRequest,
    responses((status = 204, description = "Password reset and Sessions revoked"), (status = 400, body = crate::http::ApiErrorBody), (status = 403, body = crate::http::ApiErrorBody), (status = 404, body = crate::http::ApiErrorBody), (status = 500, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn reset_person_password(
    State(state): State<AppState>,
    Path(user_id): Path<String>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if !mutation_guard_ok(&headers, &state, &principal) {
        return mutation_error(
            &request_id.0,
            StatusCode::FORBIDDEN,
            "csrf_validation_failed",
            "mutation validation failed",
        );
    }
    let body: ResetPasswordRequest = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(_) => {
            return mutation_error(
                &request_id.0,
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "request body is invalid",
            );
        }
    };
    if let Err(reason) = validate_password(&body.password) {
        return field_error(&request_id.0, "invalid_password", reason, &["password"]);
    }
    let password_hash = match hash_password_async(body.password.as_bytes().to_vec()).await {
        Ok(hash) => hash,
        Err(error) => {
            tracing::error!(error = %error, "password hashing failed");
            return mutation_error(
                &request_id.0,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Server could not complete the request",
            );
        }
    };
    let mut tx = match crate::database::begin(state.db().pool()).await {
        Ok(tx) => tx,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let outcome: Result<Option<PersonMutation>, sqlx::Error> = async {
        let Some((username, _, _)) = load_user_for_mutation(&mut tx, &user_id).await? else {
            return Ok(None);
        };
        sqlx::query("UPDATE users SET password_hash = $1, updated_at = $2 WHERE user_id = $3")
            .bind(&password_hash)
            .bind(format_rfc3339(now_utc()))
            .bind(&user_id)
            .execute(&mut *tx)
            .await?;
        revoke_user_sessions(&mut tx, &user_id).await?;
        let after = serde_json::json!({ "username": username });
        crate::auth::insert_audit_event(
            &mut *tx,
            Some(&principal.0.user_id),
            "password_reset",
            "user",
            &username,
            Some(&after),
        )
        .await?;
        Ok(Some(PersonMutation::PasswordReset))
    }
    .await;
    match outcome {
        Ok(Some(PersonMutation::PasswordReset)) => {
            if let Err(error) = tx.commit().await {
                return storage_failure(&state, &request_id.0, &error);
            }
            state.db().notify_auth_changed();
            state
                .admin_realtime()
                .publish(AdminResource::Access, None::<String>);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(None) => mutation_error(
            &request_id.0,
            StatusCode::NOT_FOUND,
            "user_not_found",
            "user not found",
        ),
        Ok(Some(PersonMutation::Role)) | Ok(Some(PersonMutation::Disabled)) => {
            unreachable!("password mutation only produces a password outcome")
        }
        Ok(Some(PersonMutation::Protected)) => {
            unreachable!("password reset never triggers final-Owner protection")
        }
        Err(error) => storage_failure(&state, &request_id.0, &error),
    }
}

/// Owner-only coarse Session listing (design §10.2). Only active
/// (non-revoked, non-expired) Sessions appear, with creation/last-activity/
/// expiry and the coarse client hint — never tokens, full User-Agents, or raw IPs.
#[utoipa::path(
    get,
    path = "/api/admin/v1/sessions",
    tag = "admin",
    responses((status = 200, body = SessionsResponse), (status = 403, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn sessions_list(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    let now_text = format_rfc3339(now_utc());
    let rows = sqlx::query_as::<
        _,
        (
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
        ),
    >(
        "SELECT s.session_id, u.user_id, u.username, u.role, s.client_hint,
                s.created_at, s.last_seen_at, s.expires_at
           FROM sessions s JOIN users u ON u.user_id = s.user_id
          WHERE s.revoked_at IS NULL AND s.expires_at > $1
          ORDER BY s.last_seen_at DESC LIMIT 200",
    )
    .bind(&now_text)
    .fetch_all(state.db().pool())
    .await;
    match rows {
        Ok(rows) => Json(SessionsResponse {
            sessions: rows
                .into_iter()
                .map(
                    |(
                        session_id,
                        user_id,
                        username,
                        role,
                        client_hint,
                        created_at,
                        last_seen_at,
                        expires_at,
                    )| {
                        let current = session_id == principal.0.session_id;
                        SessionItem {
                            session_id,
                            user_id,
                            username,
                            role,
                            client_hint,
                            created_at,
                            last_seen_at,
                            expires_at,
                            current,
                        }
                    },
                )
                .collect(),
        })
        .into_response(),
        Err(error) => storage_failure(&state, &request_id.0, &error),
    }
}

/// Owner-only Session revoke (design §10.2: an Owner may revoke any
/// Session). The revoked user's bound Public/Admin streams close on their
/// next revalidation, and their tabs receive the access-generation
/// transition without any token or DTO being broadcast.
#[utoipa::path(
    post,
    path = "/api/admin/v1/sessions/{session_id}/revoke",
    tag = "admin",
    params(("session_id" = String, Path, description = "Session ID")),
    request_body = RevokeSessionRequest,
    responses((status = 200, body = RevokeSessionResponse), (status = 403, body = crate::http::ApiErrorBody), (status = 404, body = crate::http::ApiErrorBody), (status = 409, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn revoke_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    if !mutation_guard_ok(&headers, &state, &principal) {
        return mutation_error(
            &request_id.0,
            StatusCode::FORBIDDEN,
            "csrf_validation_failed",
            "mutation validation failed",
        );
    }
    let mut tx = match crate::database::begin(state.db().pool()).await {
        Ok(tx) => tx,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let outcome: Result<RevokeOutcome, sqlx::Error> = async {
        let username = sqlx::query_scalar::<_, String>(
            "SELECT u.username FROM sessions s JOIN users u ON u.user_id = s.user_id WHERE s.session_id = $1",
        )
        .bind(&session_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(username) = username else {
            return Ok(RevokeOutcome::NotFound);
        };
        let revoked_at = format_rfc3339(now_utc());
        let result = sqlx::query(
            "UPDATE sessions SET revoked_at = $1 WHERE session_id = $2 AND revoked_at IS NULL",
        )
        .bind(&revoked_at)
        .bind(&session_id)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(RevokeOutcome::AlreadyRevoked);
        }
        crate::auth::bump_authorization_generation(&mut tx).await?;
        let before = serde_json::json!({ "revokedAt": null });
        let after = serde_json::json!({
            "username": username,
            "sessionId": session_id,
            "revokedAt": revoked_at,
        });
        crate::auth::insert_audit_change(
            &mut *tx,
            Some(&principal.0.user_id),
            "session_revoked",
            "session",
            &session_id,
            Some(&before),
            Some(&after),
        )
        .await?;
        Ok(RevokeOutcome::Revoked { revoked_at })
    }
    .await;
    match outcome {
        Ok(RevokeOutcome::Revoked { revoked_at }) => {
            if let Err(error) = tx.commit().await {
                return storage_failure(&state, &request_id.0, &error);
            }
            state.db().notify_auth_changed();
            state
                .admin_realtime()
                .publish(AdminResource::Access, None::<String>);
            Json(RevokeSessionResponse {
                session_id,
                revoked_at,
            })
            .into_response()
        }
        Ok(RevokeOutcome::AlreadyRevoked) => mutation_error(
            &request_id.0,
            StatusCode::CONFLICT,
            "session_already_revoked",
            "this session is already revoked",
        ),
        Ok(RevokeOutcome::NotFound) => mutation_error(
            &request_id.0,
            StatusCode::NOT_FOUND,
            "session_not_found",
            "session not found",
        ),
        Err(error) => storage_failure(&state, &request_id.0, &error),
    }
}

/// Owner-only "revoke my other Sessions" (design §10.2: keeping the
/// current Session and revoking all others are distinct operations).
#[utoipa::path(
    post,
    path = "/api/admin/v1/sessions/revoke-others",
    tag = "admin",
    request_body = RevokeSessionRequest,
    responses((status = 200, body = RevokeOthersResponse), (status = 403, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn revoke_other_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    if !mutation_guard_ok(&headers, &state, &principal) {
        return mutation_error(
            &request_id.0,
            StatusCode::FORBIDDEN,
            "csrf_validation_failed",
            "mutation validation failed",
        );
    }
    let mut tx = match crate::database::begin(state.db().pool()).await {
        Ok(tx) => tx,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let outcome: Result<i64, sqlx::Error> = async {
        let result = sqlx::query(
            "UPDATE sessions SET revoked_at = $1 WHERE user_id = $2 AND session_id != $3 AND revoked_at IS NULL",
        )
        .bind(format_rfc3339(now_utc()))
        .bind(&principal.0.user_id)
        .bind(&principal.0.session_id)
        .execute(&mut *tx)
        .await?;
        let count = result.rows_affected();
        if count > 0 {
            crate::auth::bump_authorization_generation(&mut tx).await?;
        }
        let before = serde_json::json!({ "activeOtherSessionCount": count });
        let after = serde_json::json!({
            "username": principal.0.username,
            "revokedCount": count,
            "activeOtherSessionCount": 0,
        });
        crate::auth::insert_audit_change(
            &mut *tx,
            Some(&principal.0.user_id),
            "sessions_revoked",
            "session",
            &principal.0.session_id,
            Some(&before),
            Some(&after),
        )
        .await?;
        Ok(count as i64)
    }
    .await;
    match outcome {
        Ok(count) => {
            if let Err(error) = tx.commit().await {
                return storage_failure(&state, &request_id.0, &error);
            }
            if count > 0 {
                state.db().notify_auth_changed();
            }
            state
                .admin_realtime()
                .publish(AdminResource::Access, None::<String>);
            Json(RevokeOthersResponse {
                revoked_count: count,
            })
            .into_response()
        }
        Err(error) => storage_failure(&state, &request_id.0, &error),
    }
}

/// Owner-only immutable Audit listing (issue #47): newest
/// first, bounded, with optional `event_kind`/`target_kind` filters and an
/// `audit_event_id` cursor for older pages. Details are the redacted
/// `after_json` bodies written by construction.
#[utoipa::path(
    get,
    path = "/api/admin/v1/audit",
    tag = "admin",
    params(
        ("limit" = Option<i64>, Query, description = "Page size, 1..=100 (default 50)"),
        ("event_kind" = Option<String>, Query, description = "Filter by event kind"),
        ("target_kind" = Option<String>, Query, description = "Filter by target kind"),
        ("before" = Option<i64>, Query, description = "Return events older than this audit_event_id"),
    ),
    responses((status = 200, body = AuditResponse), (status = 403, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn audit_list(
    State(state): State<AppState>,
    Query(params): Query<AuditQuery>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    let limit = params.limit.unwrap_or(50).clamp(1, 100);
    let rows = sqlx::query_as::<_, (i64, String, Option<String>, String, String, String, Option<String>)>(
        "SELECT a.audit_event_id, a.event_kind, u.username, a.target_kind, a.target_id, a.created_at, a.after_json
           FROM audit_events a LEFT JOIN users u ON u.user_id = a.actor_user_id
          WHERE ($1 IS NULL OR a.event_kind = $1)
            AND ($2 IS NULL OR a.target_kind = $2)
            AND ($3 IS NULL OR a.audit_event_id < $3)
          ORDER BY a.audit_event_id DESC LIMIT $4",
    )
    .bind(params.event_kind.as_deref())
    .bind(params.target_kind.as_deref())
    .bind(params.before)
    .bind(limit)
    .fetch_all(state.db().pool())
    .await;
    match rows {
        Ok(rows) => {
            let items: Vec<AuditItem> = rows
                .into_iter()
                .map(
                    |(
                        audit_event_id,
                        event_kind,
                        actor_username,
                        target_kind,
                        target_id,
                        created_at,
                        after_json,
                    )| AuditItem {
                        audit_event_id,
                        event_kind,
                        actor_username: actor_username
                            .map(|username| crate::redaction::redact_sensitive(&username)),
                        target_kind,
                        target_id: crate::redaction::redact_sensitive(&target_id),
                        created_at,
                        details: after_json
                            .as_deref()
                            .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok())
                            .map(|value| crate::redaction::redact_json_value(&value)),
                    },
                )
                .collect();
            let next_before = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item.audit_event_id))
                .flatten();
            Json(AuditResponse { items, next_before }).into_response()
        }
        Err(error) => storage_failure(&state, &request_id.0, &error),
    }
}

/// Owner-only read of the Server-wide Site Access Mode.
#[utoipa::path(
    get,
    path = "/api/admin/v1/access-mode",
    tag = "admin",
    responses((status = 200, description = "The current Site Access Mode and authorization generation", body = AccessSettingsResponse), (status = 403, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn get_access_settings(
    State(state): State<AppState>,
    Extension(_session): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    match tokio::try_join!(
        site_access_mode(state.db()),
        authorization_generation(state.db())
    ) {
        Ok((mode, generation)) => Json(AccessSettingsResponse {
            mode: mode.as_str().to_owned(),
            authorization_generation: generation,
        })
        .into_response(),
        Err(error) => storage_failure(&state, &request_id.0, &error),
    }
}

/// Owner-only Site Access Mode transition. It requires explicit confirmation,
/// records old/new values in one Audit transaction, advances the durable
/// authorization generation, and publishes a Public reset.
#[utoipa::path(
    put,
    path = "/api/admin/v1/access-mode",
    tag = "admin",
    request_body = AccessSettingsRequest,
    responses((status = 200, body = AccessSettingsResponse), (status = 400, body = crate::http::ApiErrorBody), (status = 403, body = crate::http::ApiErrorBody), (status = 503, body = crate::http::ApiErrorBody))
)]
pub(crate) async fn set_access_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthenticatedSession>,
    Extension(request_id): Extension<RequestId>,
    body: axum::body::Bytes,
) -> Response {
    if !mutation_guard_ok(&headers, &state, &principal) {
        return mutation_error(
            &request_id.0,
            StatusCode::FORBIDDEN,
            "csrf_validation_failed",
            "mutation validation failed",
        );
    }
    let body: AccessSettingsRequest = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(_) => {
            return mutation_error(
                &request_id.0,
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "request body is invalid",
            );
        }
    };
    let Some(mode) = SiteAccessMode::parse(&body.mode) else {
        return mutation_error(
            &request_id.0,
            StatusCode::BAD_REQUEST,
            "invalid_site_access_mode",
            "mode must be public or private",
        );
    };
    if !body.confirmed {
        return mutation_error(
            &request_id.0,
            StatusCode::BAD_REQUEST,
            "confirmation_required",
            "changing Site Access Mode requires confirmation",
        );
    }
    let mut tx = match crate::database::begin(state.db().pool()).await {
        Ok(tx) => tx,
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    let outcome: Result<Option<i64>, sqlx::Error> = async {
        let current = sqlx::query_scalar::<_, String>(
            "SELECT setting_value FROM server_settings WHERE setting_key = $1",
        )
        .bind(crate::auth::SETTING_SITE_ACCESS_MODE)
        .fetch_one(&mut *tx)
        .await?;
        let current = SiteAccessMode::parse(&current).unwrap_or(SiteAccessMode::Private);
        let generation = sqlx::query_scalar::<_, String>(
            "SELECT setting_value FROM server_settings WHERE setting_key = $1",
        )
        .bind(crate::auth::SETTING_AUTHORIZATION_GENERATION)
        .fetch_one(&mut *tx)
        .await?
        .parse::<i64>()
        .unwrap_or(0);
        if current == mode {
            return Ok(Some(generation));
        }
        let now = format_rfc3339(now_utc());
        sqlx::query(
            "UPDATE server_settings SET setting_value = $1, updated_at = $2 WHERE setting_key = $3",
        )
        .bind(mode.as_str())
        .bind(&now)
        .bind(crate::auth::SETTING_SITE_ACCESS_MODE)
        .execute(&mut *tx)
        .await?;
        let next_generation = crate::auth::bump_authorization_generation(&mut tx).await?;
        let before = serde_json::json!({
            "mode": current.as_str(),
            "authorizationGeneration": generation,
        });
        let after = serde_json::json!({
            "mode": mode.as_str(),
            "authorizationGeneration": next_generation,
        });
        crate::auth::insert_audit_change(
            &mut *tx,
            Some(&principal.0.user_id),
            "site_access_mode_changed",
            "access",
            crate::auth::SETTING_SITE_ACCESS_MODE,
            Some(&before),
            Some(&after),
        )
        .await?;
        Ok(Some(next_generation))
    }
    .await;
    let generation = match outcome {
        Ok(Some(generation)) => generation,
        Ok(None) => unreachable!("access transition always returns a generation"),
        Err(error) => return storage_failure(&state, &request_id.0, &error),
    };
    if let Err(error) = tx.commit().await {
        return storage_failure(&state, &request_id.0, &error);
    }
    state.db().notify_auth_changed();
    state
        .admin_realtime()
        .publish(AdminResource::Access, None::<String>);
    state
        .public_realtime()
        .publish_reset(ResetReason::SiteAccessMode);
    Json(AccessSettingsResponse {
        mode: mode.as_str().to_owned(),
        authorization_generation: generation,
    })
    .into_response()
}

/// Field-level mutation error: the unified envelope carries the offending
/// field names so forms can mark the exact input (webui.md §10.3: field
/// errors plus page summary; issue #47: forms support field/page errors).
fn field_error(
    request_id: &str,
    code: &'static str,
    message: &'static str,
    fields: &[&str],
) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(crate::http::ApiErrorBody::with_fields(
            code,
            message,
            request_id,
            fields.iter().map(|field| (*field).to_owned()).collect(),
        )),
    )
        .into_response()
}

pub fn router() -> Router<AppState> {
    Router::<AppState>::new()
        .route("/people", get(people_list))
        .route("/people", post(create_person))
        .route("/people/{user_id}/role", put(set_person_role))
        .route("/people/{user_id}/status", put(set_person_status))
        .route(
            "/people/{user_id}/reset-password",
            post(reset_person_password),
        )
        .route("/sessions", get(sessions_list))
        .route("/sessions/{session_id}/revoke", post(revoke_session))
        .route("/sessions/revoke-others", post(revoke_other_sessions))
        .route("/audit", get(audit_list))
        .route("/access-mode", get(get_access_settings))
        .route("/access-mode", put(set_access_settings))
        .layer(axum::middleware::from_fn(group_middleware))
}

async fn group_middleware(request: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        ROUTE_GROUP_HEADER,
        axum::http::HeaderValue::from_static("admin"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use serde_json::Value;
    use tempfile::tempdir;

    use crate::auth::{AuthConfig, create_owner, hash_password, login};

    async fn test_state() -> (tempfile::TempDir, AppState) {
        let dir = tempdir().unwrap();
        let database = crate::test_support::test_database_in(dir.path()).await;
        let pepper_path = dir.path().join("pepper");
        crate::secrets::create_pepper_file(&pepper_path).unwrap();
        let auth = AuthConfig::development(
            crate::secrets::load_pepper_file(&pepper_path).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        );
        (dir, AppState::new(database, None, auth))
    }

    fn session(user_id: &str, username: &str, role: &str) -> AuthenticatedSession {
        AuthenticatedSession(crate::auth::SessionInfo {
            session_id: format!("session-{username}"),
            user_id: user_id.to_owned(),
            username: username.to_owned(),
            role: role.to_owned(),
            created_at: time::OffsetDateTime::now_utc(),
            last_seen_at: time::OffsetDateTime::now_utc(),
            expires_at: time::OffsetDateTime::now_utc(),
            csrf_token: "csrf".to_owned(),
        })
    }

    fn mutation_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        headers.insert(
            axum::http::header::ORIGIN,
            "http://127.0.0.1:8080".parse().unwrap(),
        );
        headers.insert("x-csrf-token", "csrf".parse().unwrap());
        headers
    }

    /// An independent development auth policy for login flows in tests
    /// (the pepper is loaded into memory, so the temp directory may drop).
    fn dev_auth_config() -> AuthConfig {
        let dir = tempdir().unwrap();
        let pepper_path = dir.path().join("pepper");
        crate::secrets::create_pepper_file(&pepper_path).unwrap();
        AuthConfig::development(
            crate::secrets::load_pepper_file(&pepper_path).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        )
    }

    async fn seed_owner_with_session(state: &AppState) -> (String, String) {
        let hash = hash_password(b"correct horse battery").unwrap();
        create_owner(state.db(), "admin", &hash).await.unwrap();
        let user_id =
            sqlx::query_scalar::<_, String>("SELECT user_id FROM users WHERE username = 'admin'")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        (user_id, "admin".to_owned())
    }

    #[tokio::test]
    async fn people_list_never_exposes_password_material() {
        let (_dir, state) = test_state().await;
        let (user_id, _) = seed_owner_with_session(&state).await;
        let response = people_list(
            State(state),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        let user = &value["users"][0];
        assert_eq!(user["username"], "admin");
        assert_eq!(user["role"], "owner");
        for forbidden in ["password", "passwordHash", "hash", "token", "csrf"] {
            assert!(
                user.get(forbidden).is_none(),
                "People DTO leaked: {forbidden}"
            );
        }
    }

    #[tokio::test]
    async fn final_owner_cannot_be_disabled_or_demoted() {
        let (_dir, state) = test_state().await;
        let (owner_id, _) = seed_owner_with_session(&state).await;
        let (user_id, _) = (owner_id.clone(), ());

        // Demote the final Owner.
        let response = set_person_role(
            State(state.clone()),
            Path(owner_id.clone()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(br#"{"role":"viewer"}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["code"], "final_owner_protected");

        // Disable the final Owner.
        let response = set_person_status(
            State(state),
            Path(owner_id),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(br#"{"disabled":true}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn second_owner_can_be_disabled_and_demoted_but_sessions_revoke() {
        let (_dir, state) = test_state().await;
        let (user_id, _) = seed_owner_with_session(&state).await;
        let hash = hash_password(b"second owner password").unwrap();
        create_owner(state.db(), "ops", &hash).await.unwrap();
        let ops_id =
            sqlx::query_scalar::<_, String>("SELECT user_id FROM users WHERE username = 'ops'")
                .fetch_one(state.db().pool())
                .await
                .unwrap();

        // Give ops an active Session, then demote them: the Session must be
        // revoked immediately (design §10.2: role changes revoke sessions).
        sqlx::query(
            "INSERT INTO sessions (session_id, user_id, token_digest, csrf_token_digest, created_at, last_seen_at, expires_at, revoked_at) VALUES ('ops-session', $1, $2, $3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2099-01-01T00:00:00Z', NULL)",
        )
        .bind(&ops_id)
        .bind(vec![1u8])
        .bind(vec![2u8])
        .execute(state.db().pool())
        .await
        .unwrap();

        let response = set_person_role(
            State(state.clone()),
            Path(ops_id.clone()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(br#"{"role":"viewer"}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let revoked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sessions WHERE session_id = 'ops-session' AND revoked_at IS NOT NULL",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(revoked, 1, "role change must revoke the user's Sessions");

        // Re-promote ops to Owner, then disable them: Sessions revoke again
        // and the DTO reports the disabled state.
        let response = set_person_role(
            State(state.clone()),
            Path(ops_id.clone()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(br#"{"role":"owner"}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        sqlx::query(
            "INSERT INTO sessions (session_id, user_id, token_digest, csrf_token_digest, created_at, last_seen_at, expires_at, revoked_at) VALUES ('ops-session-2', $1, $2, $3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2099-01-01T00:00:00Z', NULL)",
        )
        .bind(&ops_id)
        .bind(vec![3u8])
        .bind(vec![4u8])
        .execute(state.db().pool())
        .await
        .unwrap();
        let response = set_person_status(
            State(state.clone()),
            Path(ops_id),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(br#"{"disabled":true}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["disabled"], true);
        let revoked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sessions WHERE session_id = 'ops-session-2' AND revoked_at IS NOT NULL",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(revoked, 1, "disabling must revoke the user's Sessions");
    }

    #[tokio::test]
    async fn create_person_validates_and_audits() {
        let (_dir, state) = test_state().await;
        let (user_id, _) = seed_owner_with_session(&state).await;

        let response = create_person(
            State(state.clone()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(
                br#"{"username":"newuser","password":"a long enough password","role":"viewer"}"#,
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE username = 'newuser'")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(count, 1);
        let audit: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE event_kind = 'viewer_created' AND actor_user_id IS NOT NULL",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(audit, 1, "user creation must be audited with the actor");

        // A duplicate username is a typed conflict.
        let response = create_person(
            State(state.clone()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(
                br#"{"username":"newuser","password":"a long enough password","role":"viewer"}"#,
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["code"], "username_taken");

        // A short password is a field error that names the offending
        // field, not a database write (issue #47: forms surface field
        // errors; webui.md §10.3).
        let response = create_person(
            State(state),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(
                br#"{"username":"shorty","password":"short","role":"viewer"}"#,
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["code"], "invalid_password");
        assert_eq!(value["error"]["fields"][0], "password");
    }

    #[tokio::test]
    async fn sessions_list_is_coarse_and_current_is_marked() {
        let (_dir, state) = test_state().await;
        let (user_id, _) = seed_owner_with_session(&state).await;
        let config = dev_auth_config();
        login(
            state.db(),
            &config,
            "admin",
            "correct horse battery",
            None,
            "Chrome · desktop",
        )
        .await
        .unwrap();

        let response = sessions_list(
            State(state),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        let items = value["sessions"].as_array().unwrap();
        assert!(!items.is_empty());
        assert_eq!(items[0]["clientHint"], "Chrome · desktop");
        for forbidden in ["token", "csrfToken", "digest", "ip"] {
            assert!(
                items[0].get(forbidden).is_none(),
                "Session listing leaked: {forbidden}"
            );
        }
    }

    #[tokio::test]
    async fn revoke_session_is_idempotent_conflict_and_audited() {
        let (_dir, state) = test_state().await;
        let (user_id, _) = seed_owner_with_session(&state).await;
        sqlx::query(
            "INSERT INTO sessions (session_id, user_id, token_digest, csrf_token_digest, created_at, last_seen_at, expires_at, revoked_at) VALUES ('victim-session', (SELECT user_id FROM users WHERE username = 'admin'), $1, $2, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2099-01-01T00:00:00Z', NULL)",
        )
        .bind(vec![5u8])
        .bind(vec![6u8])
        .execute(state.db().pool())
        .await
        .unwrap();

        let response = revoke_session(
            State(state.clone()),
            Path("victim-session".to_owned()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        // Revoking the same Session again is a typed conflict (revoke race).
        let response = revoke_session(
            State(state.clone()),
            Path("victim-session".to_owned()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);

        // Unknown Sessions are 404.
        let response = revoke_session(
            State(state.clone()),
            Path("ghost-session".to_owned()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let audit: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE event_kind = 'session_revoked'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(audit, 1, "only the successful revoke is audited");
        let (before, after, actor): (String, String, String) = sqlx::query_as(
            "SELECT before_json, after_json, actor_user_id FROM audit_events WHERE event_kind = 'session_revoked'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert!(before.contains("revokedAt"));
        assert!(after.contains("revokedAt"));
        assert!(after.contains("victim-session"));
        assert_eq!(actor, user_id);
    }

    #[tokio::test]
    async fn audit_listing_filters_redacts_and_paginates() {
        let (_dir, state) = test_state().await;
        let (user_id, _) = seed_owner_with_session(&state).await;
        // Seed events: one user creation and one login failure.
        create_person(
            State(state.clone()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(
                br#"{"username":"audit-user","password":"a long enough password","role":"viewer"}"#,
            ),
        )
        .await;

        let response = audit_list(
            State(state.clone()),
            Query(AuditQuery {
                limit: Some(10),
                event_kind: None,
                target_kind: None,
                before: None,
            }),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        let kinds: Vec<&str> = value["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["eventKind"].as_str().unwrap())
            .collect();
        assert!(
            kinds.contains(&"viewer_created"),
            "listing must include the creation event: {kinds:?}"
        );
        // Redaction: the whole listing body must not contain sensitive keys.
        let body_text = String::from_utf8_lossy(&bytes).to_lowercase();
        for forbidden in ["password", "token", "credential", "csrf"] {
            assert!(
                !body_text.contains(forbidden),
                "Audit output leaked: {forbidden}"
            );
        }

        // Filter by event kind.
        let response = audit_list(
            State(state.clone()),
            Query(AuditQuery {
                limit: Some(10),
                event_kind: Some("login_failed".to_owned()),
                target_kind: None,
                before: None,
            }),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
        )
        .await;
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["items"].as_array().unwrap().len(), 0);

        // Bounded paging: limit 1 yields exactly one item and a cursor.
        let response = audit_list(
            State(state),
            Query(AuditQuery {
                limit: Some(1),
                event_kind: None,
                target_kind: None,
                before: None,
            }),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
        )
        .await;
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["items"].as_array().unwrap().len(), 1);
        assert!(value["nextBefore"].is_i64());
    }

    #[tokio::test]
    async fn site_access_mode_requires_confirmation_and_audits_generation_transition() {
        let (_dir, state) = test_state().await;
        let (user_id, _) = seed_owner_with_session(&state).await;
        assert!(
            crate::auth::site_access_mode(state.db()).await.unwrap() == SiteAccessMode::Private,
            "Guest access must be disabled by default"
        );

        let response = set_access_settings(
            State(state.clone()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(br#"{"mode":"public","confirmed":false}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "confirmation_required");

        let response = set_access_settings(
            State(state.clone()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(br#"{"mode":"public","confirmed":true}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(crate::auth::site_access_mode(state.db()).await.unwrap() == SiteAccessMode::Public);

        let response = set_access_settings(
            State(state.clone()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(br#"{"mode":"private","confirmed":true}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            crate::auth::site_access_mode(state.db()).await.unwrap() == SiteAccessMode::Private
        );

        let audit: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE event_kind = 'site_access_mode_changed'",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(audit, 2);
        let (before, after): (String, String) = sqlx::query_as(
            "SELECT before_json, after_json FROM audit_events
             WHERE event_kind = 'site_access_mode_changed' ORDER BY audit_event_id LIMIT 1",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert!(before.contains("private"));
        assert!(after.contains("public"));
        assert_eq!(
            crate::auth::authorization_generation(state.db())
                .await
                .unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn reset_password_revokes_sessions_and_never_returns_the_password() {
        let (_dir, state) = test_state().await;
        let (user_id, _) = seed_owner_with_session(&state).await;
        let viewer_hash = hash_password(b"viewer password 123456").unwrap();
        create_owner(state.db(), "v1", &viewer_hash).await.unwrap();
        let v1_id =
            sqlx::query_scalar::<_, String>("SELECT user_id FROM users WHERE username = 'v1'")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO sessions (session_id, user_id, token_digest, csrf_token_digest, created_at, last_seen_at, expires_at, revoked_at) VALUES ('v1-session', $1, $2, $3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2099-01-01T00:00:00Z', NULL)",
        )
        .bind(&v1_id)
        .bind(vec![7u8])
        .bind(vec![8u8])
        .execute(state.db().pool())
        .await
        .unwrap();

        let response = reset_person_password(
            State(state.clone()),
            Path(v1_id),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(br#"{"password":"brand new password 123"}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let revoked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sessions WHERE session_id = 'v1-session' AND revoked_at IS NOT NULL",
        )
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(revoked, 1, "password reset must revoke the user's Sessions");
        let stored: Option<String> =
            sqlx::query_scalar("SELECT password_hash FROM users WHERE username = 'v1'")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        let stored = stored.unwrap();
        assert_ne!(stored, viewer_hash);
        // The stored value is an Argon2id PHC string, never the plaintext.
        assert!(stored.starts_with("$argon2id$"));
    }

    #[tokio::test]
    async fn revoke_others_keeps_the_current_session() {
        let (_dir, state) = test_state().await;
        let (user_id, _) = seed_owner_with_session(&state).await;
        // The acting session exists in storage; revoke-others must keep it.
        sqlx::query(
            "INSERT INTO sessions (session_id, user_id, token_digest, csrf_token_digest, created_at, last_seen_at, expires_at, revoked_at) VALUES ('session-admin', $1, $2, $3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2099-01-01T00:00:00Z', NULL)",
        )
        .bind(&user_id)
        .bind(vec![12u8])
        .bind(vec![10u8])
        .execute(state.db().pool())
        .await
        .unwrap();
        for (id, digest) in [("other-1", 0x09u8), ("other-2", 0x0bu8)] {
            sqlx::query(
                "INSERT INTO sessions (session_id, user_id, token_digest, csrf_token_digest, created_at, last_seen_at, expires_at, revoked_at) VALUES ($1, $2, $3, $4, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2099-01-01T00:00:00Z', NULL)",
            )
            .bind(id)
            .bind(&user_id)
            .bind(vec![digest])
            .bind(vec![0x0au8])
            .execute(state.db().pool())
            .await
            .unwrap();
        }
        let response = revoke_other_sessions(
            State(state.clone()),
            mutation_headers(),
            Extension(session(&user_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["revokedCount"], 2);
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sessions WHERE user_id = $1 AND revoked_at IS NULL",
        )
        .bind(&user_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(active, 1, "the current Session must be kept");
    }

    #[tokio::test]
    async fn concurrent_demote_and_disable_never_leaves_zero_enabled_owners() {
        let (_dir, state) = test_state().await;
        let (admin_id, _) = seed_owner_with_session(&state).await;
        let hash = hash_password(b"second owner password").unwrap();
        create_owner(state.db(), "ops", &hash).await.unwrap();
        let ops_id: String = sqlx::query_scalar("SELECT user_id FROM users WHERE username = 'ops'")
            .fetch_one(state.db().pool())
            .await
            .unwrap();

        for round in 0..20 {
            sqlx::query(
                "UPDATE users SET role = 'owner', disabled_at = NULL WHERE user_id IN ($1, $2)",
            )
            .bind(&admin_id)
            .bind(&ops_id)
            .execute(state.db().pool())
            .await
            .unwrap();

            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
            let demote = {
                let state = state.clone();
                let admin_id = admin_id.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                tokio::spawn(async move {
                    barrier.wait().await;
                    set_person_role(
                        State(state),
                        Path(admin_id.clone()),
                        mutation_headers(),
                        Extension(session(&admin_id, "admin", "owner")),
                        Extension(RequestId(std::sync::Arc::from("test"))),
                        axum::body::Bytes::from_static(br#"{"role":"viewer"}"#),
                    )
                    .await
                })
            };
            let disable = {
                let state = state.clone();
                let admin_id = admin_id.clone();
                let ops_id = ops_id.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                tokio::spawn(async move {
                    barrier.wait().await;
                    set_person_status(
                        State(state),
                        Path(ops_id),
                        mutation_headers(),
                        Extension(session(&admin_id, "admin", "owner")),
                        Extension(RequestId(std::sync::Arc::from("test"))),
                        axum::body::Bytes::from_static(br#"{"disabled":true}"#),
                    )
                    .await
                })
            };

            let (demote_res, disable_res) = tokio::join!(demote, disable);
            let s1 = demote_res.unwrap().status();
            let s2 = disable_res.unwrap().status();
            let owners = count_enabled_owners(state.db().pool()).await.unwrap();
            assert!(
                owners >= 1,
                "round {round}: concurrent demote/disable left {owners} enabled owners (statuses: {s1}, {s2})"
            );
            assert!(
                (s1 == StatusCode::OK && s2 == StatusCode::CONFLICT)
                    || (s1 == StatusCode::CONFLICT && s2 == StatusCode::OK),
                "round {round}: expected one 200 and one 409, got ({s1}, {s2})"
            );
        }
    }

    #[tokio::test]
    async fn expired_unrevoked_sessions_are_excluded_from_sessions_list_and_people_counts() {
        let (_dir, state) = test_state().await;
        let (admin_id, _) = seed_owner_with_session(&state).await;
        sqlx::query(
            "INSERT INTO sessions (session_id, user_id, token_digest, csrf_token_digest, created_at, last_seen_at, expires_at, revoked_at) VALUES ('active-sess', $1, $2, $3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2099-01-01T00:00:00Z', NULL)",
        )
        .bind(&admin_id)
        .bind(vec![1u8])
        .bind(vec![2u8])
        .execute(state.db().pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sessions (session_id, user_id, token_digest, csrf_token_digest, created_at, last_seen_at, expires_at, revoked_at) VALUES ('expired-sess', $1, $2, $3, '2020-01-01T00:00:00Z', '2020-01-01T00:00:00Z', '2020-01-02T00:00:00Z', NULL)",
        )
        .bind(&admin_id)
        .bind(vec![3u8])
        .bind(vec![4u8])
        .execute(state.db().pool())
        .await
        .unwrap();

        let list_res = sessions_list(
            State(state.clone()),
            Extension(session(&admin_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
        )
        .await;
        assert_eq!(list_res.status(), StatusCode::OK);
        let list_val: Value =
            serde_json::from_slice(&to_bytes(list_res.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        let sessions = list_val["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["sessionId"], "active-sess");

        let people_res = people_list(
            State(state.clone()),
            Extension(session(&admin_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
        )
        .await;
        assert_eq!(people_res.status(), StatusCode::OK);
        let people_val: Value =
            serde_json::from_slice(&to_bytes(people_res.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(people_val["users"][0]["sessionCount"], 1);

        let status_res = set_person_status(
            State(state.clone()),
            Path(admin_id.clone()),
            mutation_headers(),
            Extension(session(&admin_id, "admin", "owner")),
            Extension(RequestId(std::sync::Arc::from("test"))),
            axum::body::Bytes::from_static(br#"{"disabled":false}"#),
        )
        .await;
        assert_eq!(status_res.status(), StatusCode::OK);
        let status_val: Value =
            serde_json::from_slice(&to_bytes(status_res.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(status_val["sessionCount"], 1);
    }
}
