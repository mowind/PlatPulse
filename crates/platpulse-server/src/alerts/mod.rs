//! Typed Alert Rules, evaluation state machine, Incidents, Silence, and
//! Maintenance (issue #48).
//!
//! Rules are Server-owned typed conditions over accepted projection facts.
//! Agents never create Alerts; the Server evaluates. Evaluation state and
//! Incident history are persisted in the same SQLite transactions that
//! accept reports, so timers survive restarts and Unknown/Stale inputs can
//! never silently resolve an Open Incident. Silence and Maintenance are
//! time-bounded policies that suppress delivery/marking without changing
//! evaluation facts.

use serde::{Deserialize, Serialize};

use std::collections::HashMap;
use std::time::Duration;
use time::OffsetDateTime;
use utoipa::ToSchema;

use crate::auth::{format_rfc3339, now_utc, parse_rfc3339};

/// Cadence of the background evaluation sweep. Report ingestion also
/// evaluates the affected subjects in its own transaction.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// The typed catalog of rule subjects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjectKind {
    Agent,
    Host,
    Node,
    Network,
    Validator,
    Server,
}

impl SubjectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SubjectKind::Agent => "agent",
            SubjectKind::Host => "host",
            SubjectKind::Node => "node",
            SubjectKind::Network => "network",
            SubjectKind::Validator => "validator",
            SubjectKind::Server => "server",
        }
    }

    pub fn parse_str(value: &str) -> Option<Self> {
        match value {
            "agent" => Some(SubjectKind::Agent),
            "host" => Some(SubjectKind::Host),
            "node" => Some(SubjectKind::Node),
            "network" => Some(SubjectKind::Network),
            "validator" => Some(SubjectKind::Validator),
            "server" => Some(SubjectKind::Server),
            _ => None,
        }
    }
}

/// Allowed rule severities in severity order.
pub const SEVERITIES: &[&str] = &["info", "warning", "critical"];

pub fn severity_rank(severity: &str) -> u8 {
    match severity {
        "info" => 0,
        "warning" => 1,
        "critical" => 2,
        _ => 0,
    }
}

/// Typed per-rule condition parameters (`for`, recovery
/// threshold/hysteresis, and an optional typed threshold). `for_secs` is
/// the sustained firing duration before an Incident opens;
/// `recovery_for_secs` is the sustained fresh recovery duration before it
/// resolves. Boolean-fact rules fix their internal threshold at 0.5 and do
/// not accept a user threshold.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct RuleCondition {
    pub for_secs: u64,
    pub recovery_for_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
}

impl RuleCondition {
    pub const fn boolean(for_secs: u64, recovery_for_secs: u64) -> Self {
        Self {
            for_secs,
            recovery_for_secs,
            threshold: None,
        }
    }

    pub const fn with_threshold(for_secs: u64, recovery_for_secs: u64, threshold: f64) -> Self {
        Self {
            for_secs,
            recovery_for_secs,
            threshold: Some(threshold),
        }
    }

    /// The numeric threshold used for `Known(value)` comparisons. Boolean
    /// facts map to 1.0/0.0 with an internal 0.5 threshold.
    pub fn effective_threshold(&self) -> f64 {
        self.threshold.unwrap_or(0.5)
    }
}

/// Editor schema for one condition parameter, sent to the WebUI so the
/// typed rule form renders per-rule fields (no free-form DSL ever).
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ParamSchema {
    pub key: &'static str,
    pub label: &'static str,
    pub unit: &'static str,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub description: &'static str,
}

/// One typed catalog entry. The key is the immutable rule
/// identity; parameters are validated against `params` at the trust
/// boundary.
pub struct RuleDefinition {
    pub key: &'static str,
    pub subject_kind: SubjectKind,
    pub default_severity: &'static str,
    pub default_condition: RuleCondition,
    /// Optional configurable threshold schema (None = boolean-fact rule).
    pub threshold_param: Option<ParamSchema>,
}

const fn seconds_param(default: f64) -> ParamSchema {
    ParamSchema {
        key: "for_secs",
        label: "Sustained firing",
        unit: "s",
        min: 1.0,
        max: 604_800.0,
        default,
        description: "How long the condition must hold before an Incident opens.",
    }
}

const fn recovery_param(default: f64) -> ParamSchema {
    ParamSchema {
        key: "recovery_for_secs",
        label: "Sustained recovery",
        unit: "s",
        min: 1.0,
        max: 604_800.0,
        default,
        description: "How long fresh recovery must hold before an Incident resolves.",
    }
}

const fn threshold_param(
    label: &'static str,
    unit: &'static str,
    min: f64,
    max: f64,
    default: f64,
) -> ParamSchema {
    ParamSchema {
        key: "threshold",
        label,
        unit,
        min,
        max,
        default,
        description: "The typed threshold this rule compares its fact against.",
    }
}

/// The first rule catalog. `host.*` rules use the Agent's
/// host as subject (host observations are collected once per Agent).
pub static CATALOG: &[RuleDefinition] = &[
    RuleDefinition {
        key: "agent.offline",
        subject_kind: SubjectKind::Agent,
        default_severity: "warning",
        default_condition: RuleCondition::with_threshold(60, 120, 120.0),
        threshold_param: Some(threshold_param("Offline after", "s", 10.0, 86_400.0, 120.0)),
    },
    RuleDefinition {
        key: "node.rpc_unreachable",
        subject_kind: SubjectKind::Node,
        default_severity: "warning",
        default_condition: RuleCondition::boolean(60, 120),
        threshold_param: None,
    },
    RuleDefinition {
        key: "node.head_subscription_disconnected",
        subject_kind: SubjectKind::Node,
        default_severity: "warning",
        default_condition: RuleCondition::with_threshold(60, 120, 180.0),
        threshold_param: Some(threshold_param("Silent after", "s", 10.0, 86_400.0, 180.0)),
    },
    // Measures when the Node's evidence last *arrived* (its newest value
    // receipt instant), so an Owner learns that Reports stopped coming. It is
    // not Node Currency, which judges when the evidence was taken against the
    // fixed Server window; tuning this threshold never changes a Node's Health.
    RuleDefinition {
        key: "node.observation_stale",
        subject_kind: SubjectKind::Node,
        default_severity: "warning",
        default_condition: RuleCondition::with_threshold(60, 120, 120.0),
        threshold_param: Some(threshold_param("Stale after", "s", 10.0, 86_400.0, 120.0)),
    },
    RuleDefinition {
        key: "node.process_not_running",
        subject_kind: SubjectKind::Node,
        default_severity: "critical",
        default_condition: RuleCondition::boolean(30, 120),
        threshold_param: None,
    },
    RuleDefinition {
        key: "node.block_stalled",
        subject_kind: SubjectKind::Node,
        default_severity: "critical",
        default_condition: RuleCondition::with_threshold(120, 180, 10.0),
        threshold_param: Some(threshold_param("Lag", "blocks", 1.0, 10_000.0, 10.0)),
    },
    RuleDefinition {
        key: "node.sync_lag",
        subject_kind: SubjectKind::Node,
        default_severity: "warning",
        default_condition: RuleCondition::with_threshold(120, 180, 10.0),
        threshold_param: Some(threshold_param("Lag", "blocks", 1.0, 10_000.0, 10.0)),
    },
    RuleDefinition {
        key: "node.network_identity_mismatch",
        subject_kind: SubjectKind::Node,
        default_severity: "critical",
        default_condition: RuleCondition::boolean(30, 120),
        threshold_param: None,
    },
    RuleDefinition {
        key: "node.consensus_stalled",
        subject_kind: SubjectKind::Node,
        default_severity: "warning",
        default_condition: RuleCondition::boolean(120, 180),
        threshold_param: None,
    },
    RuleDefinition {
        key: "host.disk_pressure",
        subject_kind: SubjectKind::Host,
        default_severity: "warning",
        default_condition: RuleCondition::with_threshold(120, 300, 90.0),
        threshold_param: Some(threshold_param("Usage", "%", 1.0, 100.0, 90.0)),
    },
    RuleDefinition {
        key: "host.memory_pressure",
        subject_kind: SubjectKind::Host,
        default_severity: "warning",
        default_condition: RuleCondition::with_threshold(120, 300, 90.0),
        threshold_param: Some(threshold_param("Usage", "%", 1.0, 100.0, 90.0)),
    },
    RuleDefinition {
        key: "validator.ranking_changed",
        subject_kind: SubjectKind::Validator,
        default_severity: "warning",
        default_condition: RuleCondition::boolean(0, 120),
        threshold_param: None,
    },
    RuleDefinition {
        key: "validator.counter_reset",
        subject_kind: SubjectKind::Validator,
        default_severity: "critical",
        default_condition: RuleCondition::boolean(0, 120),
        threshold_param: None,
    },
];

pub fn catalog_rule(key: &str) -> Option<&'static RuleDefinition> {
    CATALOG.iter().find(|rule| rule.key == key)
}

/// Build the editor schema for a rule: the common duration params plus the
/// rule's optional typed threshold.
pub fn rule_schema(rule: &RuleDefinition) -> Vec<ParamSchema> {
    let mut schema = vec![
        seconds_param(rule.default_condition.for_secs as f64),
        recovery_param(rule.default_condition.recovery_for_secs as f64),
    ];
    if rule.subject_kind == SubjectKind::Validator {
        // Validator transitions are provider-confirmed facts. Their catalog
        // defaults are immediate, while the common rules still require at
        // least one second of sustained evidence.
        schema[0].min = 0.0;
        schema[0].description =
            "How long the confirmed condition must hold before an Incident opens.";
    }
    if let Some(param) = &rule.threshold_param {
        schema.push(param.clone());
    }
    schema
}

/// Validate a condition against the typed catalog entry. Rejects unknown
/// parameters (serde `deny_unknown_fields`), out-of-range durations, and
/// thresholds the rule does not define or that leave the allowed range.
pub fn validate_condition(rule_key: &str, condition: &RuleCondition) -> Result<(), String> {
    let Some(rule) = catalog_rule(rule_key) else {
        return Err(format!("unknown alert rule `{rule_key}`"));
    };
    let min_for_secs = if rule.subject_kind == SubjectKind::Validator {
        0
    } else {
        1
    };
    if condition.for_secs < min_for_secs || condition.for_secs > 604_800 {
        return Err(format!(
            "`for_secs` must be between {min_for_secs} and 604800"
        ));
    }
    if !(1..=604_800).contains(&condition.recovery_for_secs) {
        return Err("`recovery_for_secs` must be between 1 and 604800".to_owned());
    }
    match (&rule.threshold_param, condition.threshold) {
        (None, Some(_)) => Err(format!(
            "rule `{rule_key}` is a boolean-fact rule and accepts no `threshold`"
        )),
        (Some(param), Some(value)) => {
            if (param.min..=param.max).contains(&value) {
                Ok(())
            } else {
                Err(format!(
                    "`threshold` must be between {} and {} {}",
                    param.min, param.max, param.unit
                ))
            }
        }
        (Some(_), None) => Err(format!("rule `{rule_key}` requires a `threshold`")),
        (None, None) => Ok(()),
    }
}

/// Insert the typed catalog into a fresh database. Idempotent: existing
/// rows (possibly Owner-edited) are never overwritten.
pub async fn seed_catalog(executor: &mut sqlx::AnyConnection) -> Result<(), sqlx::Error> {
    let created = format_rfc3339(now_utc());
    for rule in CATALOG {
        let condition =
            serde_json::to_string(&rule.default_condition).expect("catalog conditions serialize");
        sqlx::query(
            "INSERT INTO alert_rules (rule_key, enabled, severity, version, condition_json, created_at, updated_at) VALUES ($1, 1, $2, 1, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(rule.key)
        .bind(rule.default_severity)
        .bind(&condition)
        .bind(&created)
        .bind(&created)
        .execute(&mut *executor)
        .await?;
        // The initial seed is version 1 and belongs in the immutable
        // version history so Incident retention can always be traced.
        sqlx::query(
            "INSERT INTO alert_rule_versions (rule_key, version, severity, condition_json, created_at) VALUES ($1, 1, $2, $3, $4) ON CONFLICT DO NOTHING",
        )
        .bind(rule.key)
        .bind(rule.default_severity)
        .bind(&condition)
        .bind(&created)
        .execute(&mut *executor)
        .await?;
    }
    Ok(())
}

/// Invalidate recovery windows that were in flight when the previous Server
/// process stopped. A restart is an observation gap: neither the downtime nor
/// the moment before it can count as continuously sustained recovery, so only
/// fresh Known evidence collected by the new process may complete a recovery.
/// Open Incidents, their evidence, and their acknowledgments are untouched
/// (issue #203 review B2).
pub async fn invalidate_recovery_windows_on_startup(
    executor: &mut sqlx::AnyConnection,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE alert_rule_state SET recovering_since = NULL, evaluation_unavailable = 1 \
         WHERE state = 'recovering'",
    )
    .execute(&mut *executor)
    .await?;
    Ok(())
}

/// Invalidate the in-flight recovery window for every subject of one Rule.
///
/// Changing a Rule's effective configuration — its global enabled flag, or a
/// Network/Node override that can flip enabled — is an observation gap
/// exactly like a restart: continuity recorded before the change must not
/// complete a recovery after it. A disabled Rule is not evaluated at all, so if
/// the Admin mutation did not invalidate here, disabling and re-enabling a Rule
/// between two evaluations would leave a window to mature while nothing was
/// observed (issue #203 review R1). Incidents, their evidence, and their
/// acknowledgments are untouched.
pub async fn invalidate_recovery_windows_for_rule(
    executor: &mut sqlx::AnyConnection,
    rule_key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE alert_rule_state SET recovering_since = NULL, evaluation_unavailable = 1 WHERE rule_key = $1 AND state = 'recovering'",
    )
    .bind(rule_key)
    .execute(&mut *executor)
    .await?;
    Ok(())
}

/// Same as invalidate_recovery_windows_for_rule, limited to one Node subject
/// (Network/Node override scope_kind = "node").
pub async fn invalidate_recovery_windows_for_subject(
    executor: &mut sqlx::AnyConnection,
    rule_key: &str,
    subject_key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE alert_rule_state SET recovering_since = NULL, evaluation_unavailable = 1 WHERE rule_key = $1 AND subject_key = $2 AND state = 'recovering'",
    )
    .bind(rule_key)
    .bind(subject_key)
    .execute(&mut *executor)
    .await?;
    Ok(())
}

/// Same as invalidate_recovery_windows_for_rule, limited to every Node in one
/// Network (override scope_kind = "network") — the subjects such an override
/// resolves for.
pub async fn invalidate_recovery_windows_for_network(
    executor: &mut sqlx::AnyConnection,
    rule_key: &str,
    network_key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE alert_rule_state SET recovering_since = NULL, evaluation_unavailable = 1 WHERE rule_key = $1 AND state = 'recovering' AND subject_key IN (SELECT node_id FROM nodes WHERE network_key = $2)",
    )
    .bind(rule_key)
    .bind(network_key)
    .execute(&mut *executor)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Evaluation input
// ---------------------------------------------------------------------------

/// The typed evaluation input. `Known(value)` facts are
/// compared against the rule threshold by the state machine; `Unknown` and
/// `Stale` never mean recovered; `Unsupported` never alerts.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvalInput {
    Known {
        value: f64,
        detail: String,
    },
    Unknown {
        reason: String,
    },
    Stale {
        value: f64,
        age_secs: i64,
        detail: String,
    },
    Unsupported {
        reason: String,
    },
    /// A Server-owned provider fact that is unavailable. It is kept distinct
    /// from generic Unsupported inputs so validator degradation can mark the
    /// evaluation unavailable without changing unrelated component semantics.
    ProviderUnavailable {
        reason: String,
    },
}

impl EvalInput {
    pub fn kind_str(&self) -> &'static str {
        match self {
            EvalInput::Known { .. } => "known",
            EvalInput::Unknown { .. } => "unknown",
            EvalInput::Stale { .. } => "stale",
            EvalInput::Unsupported { .. } | EvalInput::ProviderUnavailable { .. } => "unsupported",
        }
    }

    pub fn value(&self) -> Option<f64> {
        match self {
            EvalInput::Known { value, .. } => Some(*value),
            EvalInput::Stale { .. }
            | EvalInput::Unknown { .. }
            | EvalInput::Unsupported { .. }
            | EvalInput::ProviderUnavailable { .. } => None,
        }
    }

    pub fn detail(&self) -> &str {
        match self {
            EvalInput::Known { detail, .. } => detail,
            EvalInput::Unknown { reason } => reason,
            EvalInput::Stale { detail, .. } => detail,
            EvalInput::Unsupported { reason } | EvalInput::ProviderUnavailable { reason } => reason,
        }
    }

    /// Whether this input fires against a threshold. Only `Known` values
    /// are compared.
    pub fn fires(&self, threshold: f64) -> bool {
        match self {
            EvalInput::Known { value, .. } => *value >= threshold,
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Persisted evaluation state and the state machine
// ---------------------------------------------------------------------------

/// The persisted evaluation state row for one `(rule_key, subject_key)`.
#[derive(Debug, Clone)]
pub struct RuleState {
    pub state: String,
    pub since: String,
    pub pending_since: Option<String>,
    pub firing_since: Option<String>,
    pub recovering_since: Option<String>,
    pub input_kind: String,
    pub input_value: Option<f64>,
    pub input_detail: Option<String>,
    pub evidence_json: Option<String>,
    pub evaluation_unavailable: bool,
    pub last_evaluated_at: String,
}

fn elapsed_secs(since: &str, now: OffsetDateTime) -> Option<i64> {
    let since = parse_rfc3339(since)?;
    Some((now - since).whole_seconds())
}

/// The outcome of one state-machine transition, used both by the writer
/// (`evaluate_rule`) and the read-only preview.
#[derive(Debug, Clone)]
pub struct Transition {
    pub state: String,
    pub since: String,
    pub pending_since: Option<String>,
    pub firing_since: Option<String>,
    pub recovering_since: Option<String>,
    pub evaluation_unavailable: bool,
    /// `true` when this transition opens a new Incident sequence.
    pub opens_incident: bool,
    /// `true` when this transition resolves the Open Incident.
    pub resolves_incident: bool,
    /// Human-readable transition note for preview and audit.
    pub note: String,
}

/// The state machine:
///
/// ```text
/// Normal → Pending → Firing → Recovering → Normal
/// ```
///
/// - `Known` firing sustained for `for_secs` opens an Incident;
/// - `Known` recovered sustained for `recovery_for_secs` resolves it;
/// - Unknown/Stale never resolve an Open Incident (it stays Open and
///   evaluation is marked unavailable); timers restart so only fresh known
///   evidence can open or resolve;
/// - Unsupported never alerts and never changes state.
pub fn project_transition(
    state: &RuleState,
    input: &EvalInput,
    condition: &RuleCondition,
    now: OffsetDateTime,
) -> Transition {
    let now_text = format_rfc3339(now);
    let threshold = condition.effective_threshold();
    let mut transition = Transition {
        state: state.state.clone(),
        since: state.since.clone(),
        pending_since: state.pending_since.clone(),
        firing_since: state.firing_since.clone(),
        recovering_since: state.recovering_since.clone(),
        evaluation_unavailable: state.evaluation_unavailable,
        opens_incident: false,
        resolves_incident: false,
        note: String::new(),
    };

    match input {
        EvalInput::Unsupported { .. } => {
            // Unsupported input is not fresh Known evidence: it never fires
            // or resolves, and it restarts every timer so a later Known
            // interval cannot borrow evidence from before the unsupported
            // period (continuous-evidence contract).
            transition.pending_since = None;
            transition.firing_since = None;
            transition.recovering_since = None;
            transition.note = "unsupported input restarts evaluation timers".to_owned();
            return transition;
        }
        EvalInput::ProviderUnavailable { .. } => {
            transition.evaluation_unavailable = true;
            transition.pending_since = None;
            transition.firing_since = None;
            transition.recovering_since = None;
            transition.note =
                "provider input is unavailable; evaluation timers restarted".to_owned();
            return transition;
        }
        EvalInput::Known { .. } => {
            let firing = input.fires(threshold);
            transition.evaluation_unavailable = false;
            match transition.state.as_str() {
                "normal" | "pending" => {
                    if firing {
                        let pending_since = match transition.pending_since {
                            Some(since) if transition.state == "pending" => since,
                            _ => now_text.clone(),
                        };
                        let sustained = elapsed_secs(&pending_since, now).unwrap_or(0)
                            >= condition.for_secs as i64;
                        if sustained {
                            transition.state = "firing".to_owned();
                            transition.since = now_text.clone();
                            transition.pending_since = None;
                            transition.firing_since = Some(now_text.clone());
                            transition.opens_incident = true;
                            transition.note = format!(
                                "firing sustained for {}s; Incident opens",
                                condition.for_secs
                            );
                        } else {
                            transition.state = "pending".to_owned();
                            transition.since = pending_since.clone();
                            transition.pending_since = Some(pending_since);
                            transition.note =
                                "condition firing; waiting for sustained duration".to_owned();
                        }
                    } else {
                        transition.state = "normal".to_owned();
                        transition.since = now_text.clone();
                        transition.pending_since = None;
                        transition.note = "condition recovered before Incident opened".to_owned();
                    }
                }
                "firing" => {
                    if firing {
                        transition.note = "condition still firing".to_owned();
                    } else {
                        transition.state = "recovering".to_owned();
                        transition.since = now_text.clone();
                        transition.recovering_since = Some(now_text.clone());
                        transition.note =
                            "condition recovered; waiting for sustained recovery".to_owned();
                    }
                }
                "recovering" => {
                    if firing {
                        transition.state = "firing".to_owned();
                        transition.since = now_text.clone();
                        transition.firing_since = Some(now_text.clone());
                        transition.recovering_since = None;
                        // The original Incident is still open: re-firing during
                        // recovery must not create a second open Incident.
                        transition.note =
                            "condition re-fired during recovery; Incident stays open".to_owned();
                    } else if state.evaluation_unavailable || transition.recovering_since.is_none()
                    {
                        transition.recovering_since = Some(now_text.clone());
                        transition.since = now_text.clone();
                        transition.note =
                            "fresh Known recovery started after unavailable evidence".to_owned();
                    } else {
                        let sustained = transition
                            .recovering_since
                            .as_deref()
                            .and_then(|since| elapsed_secs(since, now))
                            .unwrap_or(0)
                            >= condition.recovery_for_secs as i64;
                        if sustained {
                            transition.state = "normal".to_owned();
                            transition.since = now_text.clone();
                            transition.recovering_since = None;
                            transition.resolves_incident = true;
                            transition.note = format!(
                                "recovery sustained for {}s; Incident resolves",
                                condition.recovery_for_secs
                            );
                        } else {
                            transition.note = "recovery in progress".to_owned();
                        }
                    }
                }
                _ => {}
            }
        }
        EvalInput::Unknown { .. } | EvalInput::Stale { .. } => {
            // Unknown/Stale never means recovered and never silently
            // resolves; an Open Incident stays Open and evaluation is
            // marked unavailable. Timers only advance on fresh Known
            // inputs, so stale evidence cannot open or resolve Incidents.
            match transition.state.as_str() {
                "pending" => {
                    transition.state = "normal".to_owned();
                    transition.since = now_text.clone();
                    transition.pending_since = None;
                    transition.note =
                        "input unknown/stale; pending timer reset, condition not confirmed"
                            .to_owned();
                }
                "firing" => {
                    transition.evaluation_unavailable = true;
                    transition.note = "input unknown/stale; Open Incident stays open".to_owned();
                }
                "recovering" => {
                    // Unknown/Stale is not fresh Known evidence: invalidate the
                    // in-flight recovery window entirely so a later Known input
                    // must sustain recovery from its own arrival, never from
                    // timestamps recorded before or during the unknown period
                    // (continuous-evidence contract).
                    transition.evaluation_unavailable = true;
                    transition.recovering_since = None;
                    transition.since = now_text.clone();
                    transition.note =
                        "input unknown/stale; recovery timer invalidated until fresh known evidence"
                            .to_owned();
                }
                _ => {
                    transition.note = "input unknown/stale; evaluation unchanged".to_owned();
                }
            }
        }
    }
    transition
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors surfaced by alert evaluation and administration.
#[derive(Debug, thiserror::Error)]
pub enum AlertError {
    #[error("alert database query failed: {0}")]
    Database(#[from] sqlx::Error),
    #[error("{0}")]
    Validation(String),
}

impl AlertError {
    /// Map an evaluation error onto the HTTP error envelope (the report
    /// ingestion transaction and the Admin API share this mapping).
    pub fn status(&self) -> axum::http::StatusCode {
        match self {
            AlertError::Validation(_) => axum::http::StatusCode::BAD_REQUEST,
            AlertError::Database(_) => axum::http::StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            AlertError::Validation(_) => "alert_validation",
            AlertError::Database(_) => "unavailable",
        }
    }

    pub fn message(&self) -> String {
        self.to_string()
    }
}

// ---------------------------------------------------------------------------
// Effective rule resolution (global default + Network/Node overrides)
// ---------------------------------------------------------------------------

/// The effective rule after Network/Node override resolution. Node
/// overrides win over Network overrides; unset override fields
/// inherit from the global rule.
#[derive(Debug, Clone)]
pub struct EffectiveRule {
    pub rule_key: String,
    pub enabled: bool,
    pub severity: String,
    pub condition: RuleCondition,
    pub version: i64,
}

/// Resolve the effective rule for one subject. Node subjects resolve their
/// Network override through the node's registered Network; Host/Agent
/// subjects only have the global rule.
pub async fn effective_rule(
    executor: &mut sqlx::AnyConnection,
    rule_key: &str,
    subject_kind: SubjectKind,
    subject_key: &str,
) -> Result<Option<EffectiveRule>, sqlx::Error> {
    let row = sqlx::query_as::<_, (i64, String, i64, String)>(
        "SELECT enabled, severity, version, condition_json FROM alert_rules WHERE rule_key = $1",
    )
    .bind(rule_key)
    .fetch_optional(&mut *executor)
    .await?;
    let Some((enabled, severity, version, condition_json)) = row else {
        return Ok(None);
    };
    // Flags are stored as 0/1 integers on every Storage Backend.
    let mut enabled = enabled != 0;
    let mut severity = severity;
    let mut condition: RuleCondition = match serde_json::from_str(&condition_json) {
        Ok(condition) => condition,
        Err(_) => return Ok(None),
    };

    // Network override applies to Node subjects only; Node override wins.
    let network_key = if subject_kind == SubjectKind::Node {
        sqlx::query_scalar::<_, Option<String>>("SELECT network_key FROM nodes WHERE node_id = $1")
            .bind(subject_key)
            .fetch_optional(&mut *executor)
            .await?
            .flatten()
    } else {
        None
    };
    if let Some(network_key) = network_key {
        if let Some((override_enabled, override_severity, override_condition_json)) =
            sqlx::query_as::<_, (Option<i64>, Option<String>, Option<String>)>(
                "SELECT enabled, severity, condition_json FROM alert_rule_overrides WHERE rule_key = $1 AND scope_kind = 'network' AND scope_value = $2",
            )
            .bind(rule_key)
            .bind(&network_key)
            .fetch_optional(&mut *executor)
            .await?
        {
            apply_override(
                &mut enabled,
                &mut severity,
                &mut condition,
                override_enabled.map(|flag| flag != 0),
                override_severity,
                override_condition_json.as_deref(),
            );
        }
    }
    if subject_kind == SubjectKind::Node {
        if let Some((override_enabled, override_severity, override_condition_json)) =
            sqlx::query_as::<_, (Option<i64>, Option<String>, Option<String>)>(
                "SELECT enabled, severity, condition_json FROM alert_rule_overrides WHERE rule_key = $1 AND scope_kind = 'node' AND scope_value = $2",
            )
            .bind(rule_key)
            .bind(subject_key)
            .fetch_optional(&mut *executor)
            .await?
        {
            apply_override(
                &mut enabled,
                &mut severity,
                &mut condition,
                override_enabled.map(|flag| flag != 0),
                override_severity,
                override_condition_json.as_deref(),
            );
        }
    }

    Ok(Some(EffectiveRule {
        rule_key: rule_key.to_owned(),
        enabled,
        severity,
        condition,
        version,
    }))
}

fn apply_override(
    enabled: &mut bool,
    severity: &mut String,
    condition: &mut RuleCondition,
    override_enabled: Option<bool>,
    override_severity: Option<String>,
    override_condition_json: Option<&str>,
) {
    if let Some(value) = override_enabled {
        *enabled = value;
    }
    if let Some(value) = override_severity {
        *severity = value;
    }
    if let Some(json) = override_condition_json {
        if let Ok(value) = serde_json::from_str::<RuleCondition>(json) {
            *condition = value;
        }
    }
}

// ---------------------------------------------------------------------------
// Input extraction from accepted projection facts
// ---------------------------------------------------------------------------

fn age_secs(received_at: Option<&str>, now: OffsetDateTime) -> Option<i64> {
    let received_at = parse_rfc3339(received_at?)?;
    Some((now - received_at).whole_seconds())
}

fn known(value: f64, detail: String) -> EvalInput {
    EvalInput::Known { value, detail }
}

/// Server-owned staleness bound for evaluation facts (only
/// fresh Known evidence opens or resolves Incidents). Follows the current
/// `node.observation_stale` threshold so Owners tune one number; defaults
/// to 120s when the rule is missing or unparseable.
pub(crate) async fn freshness_bound(
    executor: &mut sqlx::AnyConnection,
) -> Result<i64, sqlx::Error> {
    let json: Option<String> = sqlx::query_scalar(
        "SELECT condition_json FROM alert_rules WHERE rule_key = 'node.observation_stale'",
    )
    .fetch_optional(&mut *executor)
    .await?;
    let Some(json) = json else {
        return Ok(120);
    };
    let Ok(condition) = serde_json::from_str::<RuleCondition>(&json) else {
        return Ok(120);
    };
    Ok(condition.threshold.map(|t| t as i64).unwrap_or(120).max(1))
}

/// Why the Node's Current Projection cannot carry a lag figure, when it cannot.
///
/// A lag figure is a statement about the Node as it is now, so it is only as
/// good as the Node's Currency: a head-lag rule that skipped that judgement
/// could open an Incident against a Node the Owner's own view calls Stale, and
/// could call a Node "6,000 blocks behind" while its sync evidence alone was
/// fresh. `None` means the lag figure may stand; which Currency withholds it is
/// [`NodeCurrency::blocks_lag_figure`](crate::node_currency::NodeCurrency::blocks_lag_figure).
async fn lag_withheld_by_currency(
    executor: &mut sqlx::AnyConnection,
    node_id: &str,
    now: OffsetDateTime,
) -> Result<Option<EvalInput>, sqlx::Error> {
    let evidence = crate::node_currency::load(executor, &[node_id]).await?;
    let currency = evidence
        .get(node_id)
        .map_or(crate::node_currency::NodeCurrency::NeverObserved, |node| {
            node.currency(now)
        });
    if !currency.blocks_lag_figure() {
        return Ok(None);
    }
    let crate::node_currency::NodeCurrency::Stale {
        component,
        observed_at,
    } = currency
    else {
        return Ok(None);
    };
    let component = component.key();
    let age = (now - observed_at).whole_seconds();
    let detail = if age > 0 {
        format!("{component} observation is {age}s old")
    } else {
        format!("{component} observation is {}s in the future", -age)
    };
    Ok(Some(EvalInput::Stale {
        value: 0.0,
        age_secs: age,
        detail,
    }))
}

/// Extract the typed evaluation fact for one `(rule, subject)` from the
/// accepted Current Projection. Every rule maps onto honest
/// projection facts; missing facts are `Unknown`, never zero/Healthy.
///
/// Two kinds of age live here, and they are not interchangeable (ADR 0014,
/// issue #274). A rule that judges the Node's *state* reads the Server-clock
/// observation instant, so a Node being replayed from a backlog yields
/// `Stale` evidence and is neither opened nor resolved. A rule that asks
/// whether evidence is still *arriving* (`agent.offline`,
/// `node.observation_stale`, `node.head_subscription_disconnected`) reads the
/// receipt instant: a replay delivers old samples right now, so only the
/// receipt instant answers that question.
pub async fn extract_input(
    executor: &mut sqlx::AnyConnection,

    rule_key: &str,
    subject_kind: SubjectKind,
    subject_key: &str,
    now: OffsetDateTime,
    stale_after_secs: i64,
) -> Result<EvalInput, sqlx::Error> {
    match (subject_kind, rule_key) {
        (SubjectKind::Agent, "agent.offline") => {
            let last = sqlx::query_scalar::<_, Option<String>>(
                "SELECT MAX(received_at) FROM agent_report_receipts WHERE agent_id = $1",
            )
            .bind(subject_key)
            .fetch_one(&mut *executor)
            .await?;
            match last {
                Some(received_at) => {
                    let age = age_secs(Some(&received_at), now).unwrap_or(i64::MAX);
                    Ok(known(
                        age as f64,
                        format!("last report {}s ago", if age == i64::MAX { 0 } else { age }),
                    ))
                }
                None => Ok(EvalInput::Unknown {
                    reason: "Agent never reported".to_owned(),
                }),
            }
        }
        (SubjectKind::Node, "node.rpc_unreachable") => {
            let row = sqlx::query_as::<_, (Option<String>, Option<String>, Option<String>, Option<String>)>(
                "SELECT state, error_code, error_message, observation_at FROM component_status WHERE node_id = $1 AND component_key = 'rpc'",
            )
            .bind(subject_key)
            .fetch_optional(&mut *executor)
            .await?;
            Ok(match row {
                Some(row) => component_input(row, now, stale_after_secs),
                None => EvalInput::Unknown {
                    reason: "RPC never observed".to_owned(),
                },
            })
        }
        (SubjectKind::Node, "node.head_subscription_disconnected") => {
            let last = sqlx::query_scalar::<_, Option<String>>(
                "SELECT updated_at FROM block_history_state WHERE node_id = $1",
            )
            .bind(subject_key)
            .fetch_optional(&mut *executor)
            .await?;
            match last.flatten() {
                Some(updated_at) => {
                    let age = age_secs(Some(&updated_at), now).unwrap_or(i64::MAX);
                    Ok(known(
                        age as f64,
                        format!("block stream silent for {}s", age),
                    ))
                }
                None => Ok(EvalInput::Unknown {
                    reason: "No block history observed".to_owned(),
                }),
            }
        }
        (SubjectKind::Node, "node.observation_stale") => {
            let last = sqlx::query_scalar::<_, Option<String>>(
                "SELECT MAX(value_received_at) FROM component_status WHERE node_id = $1",
            )
            .bind(subject_key)
            .fetch_one(&mut *executor)
            .await?;
            match last {
                Some(received_at) => {
                    let age = age_secs(Some(&received_at), now).unwrap_or(i64::MAX);
                    Ok(known(age as f64, format!("last observation {}s ago", age)))
                }
                None => Ok(EvalInput::Unknown {
                    reason: "Node never observed".to_owned(),
                }),
            }
        }
        (SubjectKind::Node, "node.process_not_running") => {
            let row = sqlx::query_as::<_, (Option<String>, Option<String>, Option<String>, Option<String>)>(
                "SELECT state, error_code, error_message, observation_at FROM component_status WHERE node_id = $1 AND component_key = 'process'",
            )
            .bind(subject_key)
            .fetch_optional(&mut *executor)
            .await?;
            Ok(match row {
                Some(row) => component_input(row, now, stale_after_secs),
                None => EvalInput::Unknown {
                    reason: "Process never observed".to_owned(),
                },
            })
        }
        (SubjectKind::Node, "node.block_stalled") => {
            if let Some(stale) = lag_withheld_by_currency(executor, subject_key, now).await? {
                return Ok(stale);
            }
            let row = sqlx::query_as::<_, (Option<i64>, Option<String>, Option<String>)>(
                "SELECT h.current_head, n.network_key, COALESCE(h.observation_at, h.updated_at) FROM block_history_state h JOIN nodes n ON n.node_id = h.node_id WHERE h.node_id = $1",
            )
            .bind(subject_key)
            .fetch_optional(&mut *executor)
            .await?;
            let Some((node_head, network_key, observed_at)) = row else {
                return Ok(EvalInput::Unknown {
                    reason: "No block history observed".to_owned(),
                });
            };
            if let Some(age) = age_secs(observed_at.as_deref(), now) {
                if age > stale_after_secs {
                    return Ok(EvalInput::Stale {
                        value: 0.0,
                        age_secs: age,
                        detail: format!("block head evidence is {age}s old"),
                    });
                }
            }
            let Some(network_key) = network_key else {
                return Ok(EvalInput::Unknown {
                    reason: "Node has no registered Network".to_owned(),
                });
            };
            let Some(node_head) = node_head else {
                return Ok(EvalInput::Unknown {
                    reason: "No node head observed".to_owned(),
                });
            };
            let reference_head: Option<i64> = sqlx::query_scalar::<_, Option<i64>>(
                "SELECT block_number FROM network_reference_heads WHERE network_key = $1",
            )
            .bind(network_key)
            .fetch_optional(&mut *executor)
            .await?
            .flatten();
            match reference_head {
                Some(reference_head) => {
                    let lag = reference_head.saturating_sub(node_head);
                    Ok(known(
                        lag as f64,
                        format!(
                            "node head {node_head} is {lag} blocks behind the observed reference head {reference_head}"
                        ),
                    ))
                }
                None => Ok(EvalInput::Unknown {
                    reason: "No Network reference head observed".to_owned(),
                }),
            }
        }
        (SubjectKind::Node, "node.sync_lag") => {
            if let Some(stale) = lag_withheld_by_currency(executor, subject_key, now).await? {
                return Ok(stale);
            }
            let row = sqlx::query_as::<_, SyncRow>(
                "SELECT s.state, c.syncing, c.current_block, c.highest_block, s.observation_at FROM component_status s LEFT JOIN current_node_chain_observations c ON c.node_id = s.node_id WHERE s.node_id = $1 AND s.component_key = 'sync'",
            )
            .bind(subject_key)
            .fetch_optional(&mut *executor)
            .await?;
            Ok(sync_lag_input(row, now, stale_after_secs))
        }
        (SubjectKind::Node, "node.network_identity_mismatch") => {
            network_identity_input(executor, subject_key, now, stale_after_secs).await
        }
        (SubjectKind::Node, "node.consensus_stalled") => {
            let row = sqlx::query_as::<_, ConsensusRow>(
                "SELECT s.state, s.error_code, s.error_message, c.consensus_epoch, c.consensus_view_number, c.consensus_highest_commit_block, s.observation_at FROM component_status s LEFT JOIN current_node_chain_observations c ON c.node_id = s.node_id WHERE s.node_id = $1 AND s.component_key = 'consensus'",
            )
            .bind(subject_key)
            .fetch_optional(&mut *executor)
            .await?;
            Ok(consensus_input(row, now, stale_after_secs))
        }
        (SubjectKind::Validator, "validator.ranking_changed")
        | (SubjectKind::Validator, "validator.counter_reset") => {
            let row = sqlx::query_as::<_, (String, Option<String>, String, String)>(
                "SELECT outcome, last_good_received_at, change_state, counter_state FROM current_validator_insights WHERE validator_id = $1",
            )
            .bind(subject_key)
            .fetch_optional(&mut *executor)
            .await?;
            let Some((outcome, last_good_received_at, change_state, counter_state)) = row else {
                return Ok(EvalInput::Unknown {
                    reason: "Validator has never been observed".to_owned(),
                });
            };
            if outcome != "success" {
                return Ok(match outcome.as_str() {
                    "unsupported" => EvalInput::ProviderUnavailable {
                        reason: "Validator provider is unsupported".to_owned(),
                    },
                    "not_configured" => EvalInput::ProviderUnavailable {
                        reason: "Network has no configured Validator provider".to_owned(),
                    },
                    "not_found" => EvalInput::ProviderUnavailable {
                        reason: "Validator was not found by the provider".to_owned(),
                    },
                    "empty" => EvalInput::ProviderUnavailable {
                        reason: "Validator provider returned no observation".to_owned(),
                    },
                    "error" => EvalInput::ProviderUnavailable {
                        reason: "Validator provider failed".to_owned(),
                    },
                    _ => EvalInput::ProviderUnavailable {
                        reason: "Validator provider outcome is unavailable".to_owned(),
                    },
                });
            }
            let age = age_secs(last_good_received_at.as_deref(), now).unwrap_or(i64::MAX);
            if age > stale_after_secs {
                return Ok(EvalInput::ProviderUnavailable {
                    reason: format!("Validator observation is stale ({age}s old)"),
                });
            }
            let expected_state = if rule_key == "validator.ranking_changed" {
                "ranking_changed"
            } else {
                "counter_reset"
            };
            let current_state = if rule_key == "validator.ranking_changed" {
                change_state.as_str()
            } else {
                counter_state.as_str()
            };
            let detail =
                validator_alert_detail(executor, rule_key, subject_key, current_state, age).await?;
            Ok(known(
                if current_state == expected_state {
                    1.0
                } else {
                    0.0
                },
                detail,
            ))
        }
        (SubjectKind::Host, "host.disk_pressure") => {
            let row = sqlx::query_as::<_, (Option<f64>, Option<String>)>(
                // PostgreSQL computes MAX over a numeric expression as NUMERIC, which the
                // Any driver cannot decode; both backends accept this cast (ADR 0013).
                // Zero-capacity mounts (pseudo/FUSE filesystems) have no meaningful usage
                // ratio and must be skipped rather than dividing by zero on PostgreSQL.
                "SELECT CAST(MAX(CASE WHEN total_bytes > 0 THEN used_bytes * 1.0 / total_bytes END) AS DOUBLE PRECISION), MAX(updated_at) FROM current_host_disk_mounts WHERE agent_id = $1",
            )
            .bind(subject_key)
            .fetch_one(&mut *executor)
            .await?;
            match row {
                (Some(usage), updated_at) => {
                    if let Some(age) = age_secs(updated_at.as_deref(), now) {
                        if age > stale_after_secs {
                            return Ok(EvalInput::Stale {
                                value: 0.0,
                                age_secs: age,
                                detail: format!("disk observation is {age}s old"),
                            });
                        }
                    }
                    let percent = usage * 100.0;
                    Ok(known(
                        percent,
                        format!("worst mount at {percent:.1}% usage"),
                    ))
                }
                _ => Ok(EvalInput::Unknown {
                    reason: "No disk mounts observed".to_owned(),
                }),
            }
        }
        (SubjectKind::Host, "host.memory_pressure") => {
            let row = sqlx::query_as::<_, (Option<i64>, Option<i64>, Option<String>)>(
                "SELECT memory_used_bytes, memory_total_bytes, updated_at FROM current_host_observations WHERE agent_id = $1",
            )
            .bind(subject_key)
            .fetch_optional(&mut *executor)
            .await?;
            match row {
                Some((Some(used), Some(total), updated_at)) if total > 0 => {
                    if let Some(age) = age_secs(updated_at.as_deref(), now) {
                        if age > stale_after_secs {
                            return Ok(EvalInput::Stale {
                                value: 0.0,
                                age_secs: age,
                                detail: format!("memory observation is {age}s old"),
                            });
                        }
                    }
                    let percent = used as f64 / total as f64 * 100.0;
                    Ok(known(percent, format!("memory at {percent:.1}% usage")))
                }
                _ => Ok(EvalInput::Unknown {
                    reason: "No memory observation".to_owned(),
                }),
            }
        }
        _ => Ok(EvalInput::Unsupported {
            reason: format!("rule `{rule_key}` has no v1 input mapping for this subject"),
        }),
    }
}

async fn validator_alert_detail(
    executor: &mut sqlx::AnyConnection,
    rule_key: &str,
    validator_id: &str,
    current_state: &str,
    age_secs: i64,
) -> Result<String, sqlx::Error> {
    let evidence = if rule_key == "validator.ranking_changed" {
        let latest = sqlx::query_as::<_, (
            Option<i64>,
            i64,
            String,
            Option<String>,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        )>(
            "SELECT previous_rank, current_rank, observed_at, provider_timestamp, observation_key, candidate_observed_at, candidate_provider_timestamp, candidate_observation_key FROM validator_ranking_history WHERE validator_id = $1 ORDER BY observed_at DESC, history_id DESC LIMIT 1",
        )
        .bind(validator_id)
        .fetch_optional(&mut *executor)
        .await?;
        serde_json::json!({
            "classification": current_state,
            "freshness": "fresh",
            "age_secs": age_secs,
            "latest_change": latest.map(|(previous_rank, current_rank, observed_at, provider_timestamp, observation_key, candidate_observed_at, candidate_provider_timestamp, candidate_observation_key)| serde_json::json!({
                "previous_rank": previous_rank,
                "current_rank": current_rank,
                "observed_at": observed_at,
                "provider_timestamp": provider_timestamp,
                "observation_key": observation_key,
                "candidate_observed_at": candidate_observed_at,
                "candidate_provider_timestamp": candidate_provider_timestamp,
                "candidate_observation_key": candidate_observation_key,
            })),
        })
    } else {
        let latest = sqlx::query_as::<_, (
            String,
            String,
            String,
            Option<String>,
            String,
        )>(
            "SELECT counter_name, previous_value, current_value, provider_timestamp, observed_at FROM validator_counter_history WHERE validator_id = $1 ORDER BY observed_at DESC, history_id DESC LIMIT 1",
        )
        .bind(validator_id)
        .fetch_optional(&mut *executor)
        .await?;
        serde_json::json!({
            "classification": current_state,
            "freshness": "fresh",
            "age_secs": age_secs,
            "latest_change": latest.map(|(counter_name, previous_value, current_value, provider_timestamp, observed_at)| serde_json::json!({
                "counter_name": counter_name,
                "previous_value": previous_value,
                "current_value": current_value,
                "provider_timestamp": provider_timestamp,
                "observed_at": observed_at,
            })),
        })
    };
    Ok(evidence.to_string())
}

/// Turn a component row into an evaluation fact.
///
/// `row.3` is the Server-clock observation instant of the state being judged,
/// so retained state from a replayed Report ages from when it was observed.
fn component_input(
    row: (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ),
    now: OffsetDateTime,
    stale_after_secs: i64,
) -> EvalInput {
    let age = age_secs(row.3.as_deref(), now);
    if let Some(age) = age {
        if age > stale_after_secs {
            // Preserve last-good semantics: the stored state is retained but
            // stale evidence is never fresh recovery (and never fires).
            return EvalInput::Stale {
                value: 0.0,
                age_secs: age,
                detail: format!("observation is {age}s old"),
            };
        }
    }
    match row.0.as_deref() {
        Some("error") => known(
            1.0,
            format!(
                "{}: {}",
                row.1.unwrap_or_else(|| "component_error".to_owned()),
                row.2.unwrap_or_else(|| "component failed".to_owned())
            ),
        ),
        Some("ok") => known(0.0, "component ok".to_owned()),
        Some("starting") => EvalInput::Unknown {
            reason: "component still starting".to_owned(),
        },
        Some("disabled") => EvalInput::Unsupported {
            reason: "component disabled".to_owned(),
        },
        Some("unsupported") => EvalInput::Unsupported {
            reason: "component unsupported".to_owned(),
        },
        _ => EvalInput::Unknown {
            reason: "component never observed".to_owned(),
        },
    }
}

type SyncRow = (
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<String>,
);

/// Judge free-sync lag from the Current Projection.
///
/// The row's instant is the Server-clock observation instant, so a Node still
/// replaying a backlog ages out instead of reporting a false lag.
fn sync_lag_input(row: Option<SyncRow>, now: OffsetDateTime, stale_after_secs: i64) -> EvalInput {
    match row {
        Some((state, syncing, current, highest, observed_at)) => {
            if let Some(age) = age_secs(observed_at.as_deref(), now) {
                if age > stale_after_secs {
                    return EvalInput::Stale {
                        value: 0.0,
                        age_secs: age,
                        detail: format!("sync observation is {age}s old"),
                    };
                }
            }
            match state.as_deref() {
                Some("ok") => {
                    if let (Some(current), Some(highest)) = (current, highest) {
                        let lag = highest.saturating_sub(current);
                        known(
                            lag as f64,
                            format!(
                                "node head {current} is {lag} blocks behind its observed highest block {highest}"
                            ),
                        )
                    } else if syncing == Some(1) {
                        // The node declares it is synchronizing but exposes no
                        // head values; there is no measurable lag to compare.
                        known(1.0, "node reports it is synchronizing".to_owned())
                    } else {
                        known(0.0, "sync observation without head values".to_owned())
                    }
                }
                Some("error") => EvalInput::Unknown {
                    reason: "sync probe failed".to_owned(),
                },
                Some("starting") => EvalInput::Unknown {
                    reason: "sync probe starting".to_owned(),
                },
                Some("disabled") | Some("unsupported") => EvalInput::Unsupported {
                    reason: "sync probe not supported".to_owned(),
                },
                _ => EvalInput::Unknown {
                    reason: "sync never observed".to_owned(),
                },
            }
        }
        None => EvalInput::Unknown {
            reason: "sync never observed".to_owned(),
        },
    }
}

type ConsensusRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<String>,
);

/// Judge consensus activity from the Current Projection.
///
/// As with lag, the instant is the observation instant: replaying old reports
/// must not look like a live, stalled consensus.
fn consensus_input(
    row: Option<ConsensusRow>,
    now: OffsetDateTime,
    stale_after_secs: i64,
) -> EvalInput {
    match row {
        Some((state, error_code, error_message, epoch, view, commit, observed_at)) => {
            if let Some(age) = age_secs(observed_at.as_deref(), now) {
                if age > stale_after_secs {
                    return EvalInput::Stale {
                        value: 0.0,
                        age_secs: age,
                        detail: format!("consensus observation is {age}s old"),
                    };
                }
            }
            match state.as_deref() {
                Some("error") => known(
                    1.0,
                    format!(
                        "{}: {}",
                        error_code.unwrap_or_else(|| "consensus_error".to_owned()),
                        error_message.unwrap_or_else(|| "consensus probe failed".to_owned())
                    ),
                ),
                Some("ok") => known(
                    0.0,
                    format!(
                        "consensus ok (epoch {}, view {}, highest commit {})",
                        epoch.unwrap_or(-1),
                        view.unwrap_or(-1),
                        commit.unwrap_or(-1)
                    ),
                ),
                Some("starting") => EvalInput::Unknown {
                    reason: "consensus probe starting".to_owned(),
                },
                Some("disabled") | Some("unsupported") => EvalInput::Unsupported {
                    reason: "consensus probe not supported".to_owned(),
                },
                _ => EvalInput::Unknown {
                    reason: "consensus never observed".to_owned(),
                },
            }
        }
        None => EvalInput::Unknown {
            reason: "consensus never observed".to_owned(),
        },
    }
}

type NetworkIdentityRow = (
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<String>,
);

type ExpectedNetworkTuple = (Option<String>, Option<i64>, Option<i64>, Option<String>);

fn evaluate_network_identity_rows(
    status_and_observed: Option<&NetworkIdentityRow>,
    expected: Option<&ExpectedNetworkTuple>,
    now: OffsetDateTime,
    stale_after_secs: i64,
) -> EvalInput {
    let Some((state, value_revision, observed_at, genesis, chain, p2p, hrp)) = status_and_observed
    else {
        return EvalInput::Unknown {
            reason: "network identity never observed".to_owned(),
        };
    };
    if let Some(age) = age_secs(observed_at.as_deref(), now) {
        if age > stale_after_secs {
            return EvalInput::Stale {
                value: 0.0,
                age_secs: age,
                detail: format!("network identity observation is {age}s old"),
            };
        }
    }
    match state.as_deref() {
        Some("ok") if value_revision.unwrap_or_default() > 0 => {}
        Some("ok") => {
            return EvalInput::Unknown {
                reason: "network identity never observed".to_owned(),
            };
        }
        Some("error") => {
            return EvalInput::Unknown {
                reason: "network identity probe failed".to_owned(),
            };
        }
        Some("starting") => {
            return EvalInput::Unknown {
                reason: "network identity probe starting".to_owned(),
            };
        }
        Some("disabled") | Some("unsupported") => {
            return EvalInput::Unsupported {
                reason: "network identity probe not supported".to_owned(),
            };
        }
        _ => {
            return EvalInput::Unknown {
                reason: "network identity never observed".to_owned(),
            };
        }
    }
    match ((genesis, chain, p2p, hrp), expected) {
        (
            (Some(genesis), Some(chain), Some(p2p), Some(hrp)),
            Some((Some(exp_genesis), Some(exp_chain), Some(exp_p2p), Some(exp_hrp))),
        ) => {
            let mut mismatches = Vec::new();
            if genesis != exp_genesis {
                mismatches.push("genesis hash");
            }
            if chain != exp_chain {
                mismatches.push("chain id");
            }
            if p2p != exp_p2p {
                mismatches.push("p2p network id");
            }
            if hrp != exp_hrp {
                mismatches.push("address hrp");
            }
            if mismatches.is_empty() {
                known(
                    0.0,
                    "observed identity matches the registered Network".to_owned(),
                )
            } else {
                known(
                    1.0,
                    format!(
                        "observed identity mismatches the registered Network: {}",
                        mismatches.join(", ")
                    ),
                )
            }
        }
        _ => EvalInput::Unknown {
            reason: "identity partially observed or Network unregistered".to_owned(),
        },
    }
}

/// Compare the node's observed Network Identity tuple against the
/// registered Network (mirrors the Admin identity disposition; issue #45).
/// Only a fresh, `ok` `network_identity` component observation with a complete
/// four-field tuple can match or mismatch; missing, failed, starting,
/// disabled, stale, or partial observations never fire.
async fn network_identity_input(
    executor: &mut sqlx::AnyConnection,
    subject_key: &str,
    now: OffsetDateTime,
    stale_after_secs: i64,
) -> Result<EvalInput, sqlx::Error> {
    let status_and_observed = sqlx::query_as::<_, NetworkIdentityRow>(
        "SELECT s.state, s.value_revision, s.observation_at, c.network_genesis_hash, c.network_chain_id, c.network_p2p_network_id, c.network_address_hrp \
         FROM component_status s \
         LEFT JOIN current_node_chain_observations c ON c.node_id = s.node_id \
         WHERE s.node_id = $1 AND s.component_key = 'network_identity'",
    )
    .bind(subject_key)
    .fetch_optional(&mut *executor)
    .await?;
    let expected = if status_and_observed
        .as_ref()
        .is_some_and(|(state, rev, ..)| {
            state.as_deref() == Some("ok") && rev.unwrap_or_default() > 0
        }) {
        sqlx::query_as::<_, ExpectedNetworkTuple>(
            "SELECT n.genesis_hash, n.chain_id, n.p2p_network_id, n.address_hrp FROM nodes x JOIN networks n ON n.network_key = x.network_key WHERE x.node_id = $1",
        )
        .bind(subject_key)
        .fetch_optional(&mut *executor)
        .await?
    } else {
        None
    };
    Ok(evaluate_network_identity_rows(
        status_and_observed.as_ref(),
        expected.as_ref(),
        now,
        stale_after_secs,
    ))
}

// ---------------------------------------------------------------------------
// Evaluation (write path)
// ---------------------------------------------------------------------------

/// Result of evaluating one rule for one subject.
#[derive(Debug, Clone, Default)]
pub struct EvaluationOutcome {
    pub changed: bool,
    pub opened_incident: Option<String>,
    pub resolved_incident: Option<bool>,
    /// Severity the transition ran under (override-aware); carried so the
    /// Notification Event matches the Incident it records.
    pub transition_severity: Option<String>,
    pub state: String,
}

async fn load_state(
    executor: &mut sqlx::AnyConnection,
    rule_key: &str,
    subject_key: &str,
) -> Result<Option<RuleState>, sqlx::Error> {
    load_state_inner(executor, rule_key, subject_key).await
}

pub(crate) async fn load_state_public(
    executor: &mut sqlx::AnyConnection,
    rule_key: &str,
    subject_key: &str,
) -> Result<Option<RuleState>, sqlx::Error> {
    load_state_inner(executor, rule_key, subject_key).await
}

async fn load_state_inner(
    executor: &mut sqlx::AnyConnection,
    rule_key: &str,
    subject_key: &str,
) -> Result<Option<RuleState>, sqlx::Error> {
    let row = sqlx::query_as::<_, (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<f64>,
        Option<String>,
        Option<String>,
        i64,
        String,
    )>(
        "SELECT state, since, pending_since, firing_since, recovering_since, input_kind, input_value, input_detail, evidence_json, evaluation_unavailable, last_evaluated_at FROM alert_rule_state WHERE rule_key = $1 AND subject_key = $2",
    )
    .bind(rule_key)
    .bind(subject_key)
    .fetch_optional(&mut *executor)
    .await?;
    Ok(row.map(
        |(
            state,
            since,
            pending_since,
            firing_since,
            recovering_since,
            input_kind,
            input_value,
            input_detail,
            evidence_json,
            evaluation_unavailable,
            last_evaluated_at,
        )| RuleState {
            state,
            since,
            pending_since,
            firing_since,
            recovering_since,
            input_kind,
            input_value,
            input_detail,
            evidence_json,
            evaluation_unavailable: evaluation_unavailable != 0,
            last_evaluated_at,
        },
    ))
}

/// Evaluate one `(rule, subject)` and persist the resulting state machine
/// transition and any Incident open/resolve. A disabled rule receives no fresh
/// evidence: evaluation is skipped, but any in-flight recovery window is
/// invalidated so re-enabling cannot resolve on pre-disable continuity. The
/// Incident, its evidence, and its acknowledgment history are never deleted.
pub async fn evaluate_rule(
    executor: &mut sqlx::AnyConnection,

    rule_key: &str,
    subject_kind: SubjectKind,
    subject_key: &str,
    now: OffsetDateTime,
) -> Result<EvaluationOutcome, AlertError> {
    let mut outcome = EvaluationOutcome::default();
    let Some(effective) = effective_rule(executor, rule_key, subject_kind, subject_key).await?
    else {
        return Ok(outcome);
    };
    if !effective.enabled {
        // A disabled rule receives no fresh evidence. Invalidate any in-flight
        // recovery window so re-enabling the rule cannot resolve an Incident on
        // continuity recorded before evaluation stopped: only fresh Known
        // recovery evidence observed after re-enabling may resolve it. The
        // Incident, its opened evidence, and its acknowledgment are untouched.
        sqlx::query(
            "UPDATE alert_rule_state SET recovering_since = NULL, evaluation_unavailable = 1 \
             WHERE rule_key = $1 AND subject_key = $2 AND state = 'recovering'",
        )
        .bind(rule_key)
        .bind(subject_key)
        .execute(&mut *executor)
        .await?;
        return Ok(outcome);
    }
    let stale_after_secs = freshness_bound(&mut *executor).await?;
    let input = extract_input(
        executor,
        rule_key,
        subject_kind,
        subject_key,
        now,
        stale_after_secs,
    )
    .await?;
    let state = match load_state(executor, rule_key, subject_key).await? {
        Some(state) => state,
        None => RuleState {
            state: "normal".to_owned(),
            since: format_rfc3339(now),
            pending_since: None,
            firing_since: None,
            recovering_since: None,
            input_kind: "known".to_owned(),
            input_value: None,
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(now),
        },
    };
    let transition = project_transition(&state, &input, &effective.condition, now);
    outcome.state = transition.state.clone();
    outcome.changed = transition.state != state.state
        || transition.evaluation_unavailable != state.evaluation_unavailable;

    if transition.opens_incident {
        let sequence: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM alert_incidents WHERE rule_key = $1 AND subject_key = $2",
        )
        .bind(rule_key)
        .bind(subject_key)
        .fetch_one(&mut *executor)
        .await?;
        let incident_id = uuid::Uuid::new_v4().to_string();
        let evidence = evidence_json(&input, &effective, &transition, now);
        let opened_at = format_rfc3339(now);
        sqlx::query(
            "INSERT INTO alert_incidents (incident_id, rule_key, rule_version, subject_kind, subject_key, severity, state, sequence, opened_at, opened_evidence_json) VALUES ($1, $2, $3, $4, $5, $6, 'open', $7, $8, $9)",
        )
        .bind(&incident_id)
        .bind(rule_key)
        .bind(effective.version)
        .bind(subject_kind.as_str())
        .bind(subject_key)
        .bind(&effective.severity)
        .bind(sequence)
        .bind(&opened_at)
        .bind(&evidence)
        .execute(&mut *executor)
        .await?;
        outcome.changed = true;
        outcome.opened_incident = Some(incident_id);
        outcome.transition_severity = Some(effective.severity.clone());
    }
    if transition.resolves_incident {
        let resolved_at = format_rfc3339(now);
        let evidence = evidence_json(&input, &effective, &transition, now);
        let result = sqlx::query(
            "UPDATE alert_incidents SET state = 'resolved', resolved_at = $1, resolved_evidence_json = $2 WHERE rule_key = $3 AND subject_key = $4 AND state = 'open'",
        )
        .bind(&resolved_at)
        .bind(&evidence)
        .bind(rule_key)
        .bind(subject_key)
        .execute(&mut *executor)
        .await?;
        if result.rows_affected() > 0 {
            outcome.changed = true;
            outcome.resolved_incident = Some(true);
            outcome.transition_severity = Some(effective.severity.clone());
        }
    }

    // Persist the state row (upsert).
    let now_text = format_rfc3339(now);
    let (input_kind, input_value, input_detail) = match &input {
        EvalInput::Known { value, detail } => ("known", Some(*value), Some(detail.clone())),
        EvalInput::Unknown { reason } => ("unknown", None, Some(reason.clone())),
        EvalInput::Stale { detail, .. } => ("stale", None, Some(detail.clone())),
        EvalInput::Unsupported { reason } | EvalInput::ProviderUnavailable { reason } => {
            ("unsupported", None, Some(reason.clone()))
        }
    };
    let evidence = evidence_json(&input, &effective, &transition, now);
    sqlx::query(
        "INSERT INTO alert_rule_state (rule_key, subject_kind, subject_key, state, since, pending_since, firing_since, recovering_since, input_kind, input_value, input_detail, evidence_json, evaluation_unavailable, last_evaluated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) ON CONFLICT(rule_key, subject_key) DO UPDATE SET state=excluded.state, since=excluded.since, pending_since=excluded.pending_since, firing_since=excluded.firing_since, recovering_since=excluded.recovering_since, input_kind=excluded.input_kind, input_value=excluded.input_value, input_detail=excluded.input_detail, evidence_json=excluded.evidence_json, evaluation_unavailable=excluded.evaluation_unavailable, last_evaluated_at=excluded.last_evaluated_at",
    )
    .bind(rule_key)
    .bind(subject_kind.as_str())
    .bind(subject_key)
    .bind(&transition.state)
    .bind(&transition.since)
    .bind(&transition.pending_since)
    .bind(&transition.firing_since)
    .bind(&transition.recovering_since)
    .bind(input_kind)
    .bind(crate::database::NullableReal(input_value))
    .bind(input_detail)
    .bind(&evidence)
    .bind(transition.evaluation_unavailable as i64)
    .bind(&now_text)
    .execute(&mut *executor)
    .await?;
    Ok(outcome)
}

fn evidence_json(
    input: &EvalInput,
    effective: &EffectiveRule,
    transition: &Transition,
    now: OffsetDateTime,
) -> String {
    let evaluated_at = format_rfc3339(now);
    evidence_json_at(input, effective, transition, &evaluated_at)
}

#[derive(Serialize)]
struct EvidencePayload<'a> {
    evaluated_at: &'a str,
    firing: bool,
    input_detail: &'a str,
    input_kind: &'a str,
    input_value: Option<f64>,
    note: &'a str,
    rule_severity: &'a str,
    state: &'a str,
    threshold: f64,
}

fn evidence_json_at(
    input: &EvalInput,
    effective: &EffectiveRule,
    transition: &Transition,
    evaluated_at: &str,
) -> String {
    let threshold = effective.condition.effective_threshold();
    let payload = EvidencePayload {
        evaluated_at,
        firing: input.fires(threshold),
        input_detail: input.detail(),
        input_kind: input.kind_str(),
        input_value: input.value(),
        note: &transition.note,
        rule_severity: &effective.severity,
        state: &transition.state,
        threshold,
    };
    let mut buf = Vec::with_capacity(256);
    serde_json::to_writer(&mut buf, &payload).expect("alert evidence serializes");
    String::from_utf8(buf).expect("serde_json writes valid UTF-8")
}

/// Evaluate the subjects of one accepted Agent report. Called inside the
/// report ingestion transaction: the Agent's offline/host rules and every
/// reported Node's rules run on the freshly committed projection facts.
/// Returns the number of state transitions.
#[derive(Debug, Clone)]
pub(crate) struct RawRuleRow {
    enabled: bool,
    severity: String,
    version: i64,
    condition: Option<RuleCondition>,
}

#[derive(Debug, Clone)]
pub(crate) struct OverrideRow {
    enabled: Option<bool>,
    severity: Option<String>,
    condition_json: Option<String>,
}

pub(crate) type CachedAlertOverrides = HashMap<(String, String, String), OverrideRow>;

#[derive(Debug, Clone)]
pub(crate) struct ComponentRow {
    pub(crate) state: String,
    pub(crate) error_code: Option<String>,
    pub(crate) error_message: Option<String>,
    pub(crate) value_revision: i64,
    pub(crate) observation_at: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ChainObsRow {
    pub(crate) syncing: Option<i64>,
    pub(crate) current_block: Option<i64>,
    pub(crate) highest_block: Option<i64>,
    pub(crate) consensus_epoch: Option<i64>,
    pub(crate) consensus_view_number: Option<i64>,
    pub(crate) consensus_highest_commit_block: Option<i64>,
    pub(crate) network_genesis_hash: Option<String>,
    pub(crate) network_chain_id: Option<i64>,
    pub(crate) network_p2p_network_id: Option<i64>,
    pub(crate) network_address_hrp: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct BlockStateRow {
    pub(crate) current_head: Option<i64>,
    pub(crate) observed_at: Option<String>,
    pub(crate) updated_at: Option<String>,
}

/// Fresh intra-transaction values and cached prior `RuleState`s passed from
/// Report Ingestion into [`evaluate_report_with_preload`] to skip redundant reads.
#[derive(Debug, Default)]
pub(crate) struct ReportEvalPreload {
    pub(crate) preloaded_rules: Option<std::sync::Arc<(HashMap<String, RawRuleRow>, i64)>>,
    pub(crate) preloaded_overrides: Option<std::sync::Arc<CachedAlertOverrides>>,
    pub(crate) agent_last_received_at: Option<String>,
    pub(crate) host_disk: Option<(Option<f64>, Option<String>)>,
    pub(crate) host_memory: Option<(Option<i64>, Option<i64>, Option<String>)>,
    pub(crate) node_networks: HashMap<String, String>,
    pub(crate) networks: HashMap<String, ExpectedNetworkTuple>,
    pub(crate) network_reference_heads: HashMap<String, Option<i64>>,
    pub(crate) block_states: HashMap<String, BlockStateRow>,
    pub(crate) chain_obs: HashMap<String, ChainObsRow>,
    pub(crate) components: HashMap<String, HashMap<String, ComponentRow>>,
    pub(crate) node_max_value_received_at: HashMap<String, String>,
    pub(crate) currency: HashMap<String, crate::node_currency::CurrencyEvidence>,
    pub(crate) preloaded_component_nodes: std::collections::HashSet<String>,
    pub(crate) cached_states: HashMap<String, std::sync::Arc<HashMap<String, RuleState>>>,
}

struct RuleStateUpsert<'a> {
    rule_key: &'a str,
    subject_kind: &'static str,
    subject_key: &'a str,
    state: String,
    since: String,
    pending_since: Option<String>,
    firing_since: Option<String>,
    recovering_since: Option<String>,
    input_kind: &'static str,
    input_value: Option<f64>,
    input_detail: Option<String>,
    evidence: String,
    evaluation_unavailable: i64,
    last_evaluated_at: String,
}

struct ReportEvalContext {
    rules: std::sync::Arc<(HashMap<String, RawRuleRow>, i64)>,
    stale_after_secs: i64,
    node_networks: HashMap<String, String>,
    overrides: std::sync::Arc<CachedAlertOverrides>,
    agent_last_received_at: Option<String>,
    host_disk: (Option<f64>, Option<String>),
    host_memory: Option<(Option<i64>, Option<i64>, Option<String>)>,
    components: HashMap<String, HashMap<String, ComponentRow>>,
    node_max_value_received_at: HashMap<String, String>,
    currency: HashMap<String, crate::node_currency::CurrencyEvidence>,
    block_states: HashMap<String, BlockStateRow>,
    chain_obs: HashMap<String, ChainObsRow>,
    networks: HashMap<String, ExpectedNetworkTuple>,
    network_reference_heads: HashMap<String, i64>,
    cached_states: HashMap<String, std::sync::Arc<HashMap<String, RuleState>>>,
    loaded_states: HashMap<(String, String), RuleState>,
}

impl ReportEvalContext {
    fn existing_state(&self, rule_key: &str, subject_key: &str) -> Option<&RuleState> {
        if let Some(cached) = self.cached_states.get(subject_key) {
            return cached.get(rule_key);
        }
        if self.loaded_states.is_empty() {
            return None;
        }
        self.loaded_states
            .get(&(rule_key.to_owned(), subject_key.to_owned()))
    }

    async fn load_with_preload(
        executor: &mut sqlx::AnyConnection,
        agent_id: &str,
        node_ids: &[String],
        mut preload: ReportEvalPreload,
    ) -> Result<Self, sqlx::Error> {
        let rules = match preload.preloaded_rules {
            Some(cached) => cached,
            None => std::sync::Arc::new(load_raw_rules(executor).await?),
        };
        let stale_after_secs = rules.1;

        let agent_last_received_at: Option<String> = if preload.agent_last_received_at.is_some() {
            preload.agent_last_received_at
        } else {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT MAX(received_at) FROM agent_report_receipts WHERE agent_id = $1",
            )
            .bind(agent_id)
            .fetch_one(&mut *executor)
            .await?
        };
        let host_disk: (Option<f64>, Option<String>) = match preload.host_disk {
            Some(disk) => disk,
            None => {
                sqlx::query_as(
                    "SELECT CAST(MAX(CASE WHEN total_bytes > 0 THEN used_bytes * 1.0 / total_bytes END) AS DOUBLE PRECISION), MAX(updated_at) FROM current_host_disk_mounts WHERE agent_id = $1",
                )
                .bind(agent_id)
                .fetch_one(&mut *executor)
                .await?
            }
        };
        let host_memory: Option<(Option<i64>, Option<i64>, Option<String>)> = match preload
            .host_memory
        {
            Some(mem) => Some(mem),
            None => {
                sqlx::query_as(
                    "SELECT memory_used_bytes, memory_total_bytes, updated_at FROM current_host_observations WHERE agent_id = $1",
                )
                .bind(agent_id)
                .fetch_optional(&mut *executor)
                .await?
            }
        };

        let mut node_networks = preload.node_networks;
        let mut overrides = preload.preloaded_overrides;
        let preloaded_component_nodes = preload.preloaded_component_nodes;
        let mut components = preload.components;
        components.retain(|nid, _| preloaded_component_nodes.contains(nid));
        let mut node_max_value_received_at = preload.node_max_value_received_at;
        node_max_value_received_at.retain(|nid, _| preloaded_component_nodes.contains(nid));
        let mut currency = preload.currency;
        currency.retain(|nid, _| preloaded_component_nodes.contains(nid));
        for nid in node_ids {
            currency.entry(nid.clone()).or_default();
        }
        let mut block_states = preload.block_states;
        let mut chain_obs = preload.chain_obs;
        let mut networks = preload.networks;
        let mut network_reference_heads: HashMap<String, i64> = HashMap::new();

        if !node_ids.is_empty() {
            let missing_node_nets: Vec<&String> = node_ids
                .iter()
                .filter(|nid| !node_networks.contains_key(*nid))
                .collect();
            for chunk in missing_node_nets.chunks(500) {
                let ph = crate::database::placeholder_list(chunk.len());
                let sql = crate::database::bind_placeholders_owned(
                    executor,
                    format!("SELECT node_id, network_key FROM nodes WHERE node_id IN ({ph})"),
                );
                let mut q = sqlx::query_as::<_, (String, Option<String>)>(&sql);
                for nid in chunk {
                    q = q.bind(*nid);
                }
                for (nid, network_key) in q.fetch_all(&mut *executor).await? {
                    if let Some(network_key) = network_key {
                        node_networks.insert(nid, network_key);
                    }
                }
            }

            let network_keys: Vec<String> = node_networks
                .values()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();

            if overrides.is_none() {
                let mut loaded_overrides = HashMap::new();
                for chunk in node_ids.chunks(400) {
                    let node_ph = crate::database::placeholder_list(chunk.len());
                    let sql = if network_keys.is_empty() {
                        crate::database::bind_placeholders_owned(
                            executor,
                            format!(
                                "SELECT rule_key, scope_kind, scope_value, enabled, severity, condition_json FROM alert_rule_overrides WHERE scope_kind = 'node' AND scope_value IN ({node_ph})"
                            ),
                        )
                    } else {
                        let net_ph = crate::database::placeholder_list(network_keys.len());
                        crate::database::bind_placeholders_owned(
                            executor,
                            format!(
                                "SELECT rule_key, scope_kind, scope_value, enabled, severity, condition_json FROM alert_rule_overrides WHERE (scope_kind = 'node' AND scope_value IN ({node_ph})) OR (scope_kind = 'network' AND scope_value IN ({net_ph}))"
                            ),
                        )
                    };
                    let mut q = sqlx::query_as::<
                        _,
                        (
                            String,
                            String,
                            String,
                            Option<i64>,
                            Option<String>,
                            Option<String>,
                        ),
                    >(&sql);
                    for nid in chunk {
                        q = q.bind(nid);
                    }
                    if !network_keys.is_empty() {
                        for nk in &network_keys {
                            q = q.bind(nk);
                        }
                    }
                    for (rule_key, scope_kind, scope_value, enabled, severity, condition_json) in
                        q.fetch_all(&mut *executor).await?
                    {
                        loaded_overrides.insert(
                            (rule_key, scope_kind, scope_value),
                            OverrideRow {
                                enabled: enabled.map(|flag| flag != 0),
                                severity,
                                condition_json,
                            },
                        );
                    }
                }
                overrides = Some(std::sync::Arc::new(loaded_overrides));
            }

            let missing_component_nodes: Vec<&String> = node_ids
                .iter()
                .filter(|nid| !preloaded_component_nodes.contains(*nid))
                .collect();
            for chunk in missing_component_nodes.chunks(500) {
                let ph = crate::database::placeholder_list(chunk.len());
                let sql = crate::database::bind_placeholders_owned(
                    executor,
                    format!(
                        "SELECT node_id, scope, component_key, state, error_code, error_message, value_revision, observation_at, received_at, value_received_at FROM component_status WHERE node_id IN ({ph})"
                    ),
                );
                let mut q = sqlx::query_as::<
                    _,
                    (
                        String,
                        String,
                        String,
                        String,
                        Option<String>,
                        Option<String>,
                        i64,
                        Option<String>,
                        Option<String>,
                        Option<String>,
                    ),
                >(&sql);
                for nid in chunk {
                    q = q.bind(*nid);
                }
                for (
                    node_id,
                    scope,
                    component_key,
                    state,
                    error_code,
                    error_message,
                    value_revision,
                    observation_at,
                    received_at,
                    value_received_at,
                ) in q.fetch_all(&mut *executor).await?
                {
                    if let Some(vr) = value_received_at {
                        node_max_value_received_at
                            .entry(node_id.clone())
                            .and_modify(|cur| {
                                if vr > *cur {
                                    cur.clone_from(&vr);
                                }
                            })
                            .or_insert(vr);
                    }
                    if scope == "node"
                        && let Some(ev) = currency.get_mut(&node_id)
                    {
                        let instant = observation_at.as_deref().or(received_at.as_deref());
                        ev.record_component(&component_key, state.clone(), instant);
                    }
                    components.entry(node_id).or_default().insert(
                        component_key,
                        ComponentRow {
                            state,
                            error_code,
                            error_message,
                            value_revision,
                            observation_at,
                        },
                    );
                }
            }

            let missing_block_states: Vec<&String> = node_ids
                .iter()
                .filter(|nid| !block_states.contains_key(*nid))
                .collect();
            for chunk in missing_block_states.chunks(500) {
                let ph = crate::database::placeholder_list(chunk.len());
                let sql = crate::database::bind_placeholders_owned(
                    executor,
                    format!(
                        "SELECT node_id, current_head, COALESCE(observation_at, updated_at), updated_at FROM block_history_state WHERE node_id IN ({ph})"
                    ),
                );
                let mut q = sqlx::query_as::<
                    _,
                    (String, Option<i64>, Option<String>, Option<String>),
                >(&sql);
                for nid in chunk {
                    q = q.bind(*nid);
                }
                for (nid, current_head, observed_at, updated_at) in
                    q.fetch_all(&mut *executor).await?
                {
                    block_states.insert(
                        nid,
                        BlockStateRow {
                            current_head,
                            observed_at,
                            updated_at,
                        },
                    );
                }
            }

            let missing_chain_obs: Vec<&String> = node_ids
                .iter()
                .filter(|nid| !chain_obs.contains_key(*nid))
                .collect();
            for chunk in missing_chain_obs.chunks(500) {
                let ph = crate::database::placeholder_list(chunk.len());
                let sql = crate::database::bind_placeholders_owned(
                    executor,
                    format!(
                        "SELECT node_id, syncing, current_block, highest_block, consensus_epoch, consensus_view_number, consensus_highest_commit_block, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp FROM current_node_chain_observations WHERE node_id IN ({ph})"
                    ),
                );
                let mut q = sqlx::query_as::<
                    _,
                    (
                        String,
                        Option<i64>,
                        Option<i64>,
                        Option<i64>,
                        Option<i64>,
                        Option<i64>,
                        Option<i64>,
                        Option<String>,
                        Option<i64>,
                        Option<i64>,
                        Option<String>,
                    ),
                >(&sql);
                for nid in chunk {
                    q = q.bind(*nid);
                }
                for (
                    nid,
                    syncing,
                    current_block,
                    highest_block,
                    consensus_epoch,
                    consensus_view_number,
                    consensus_highest_commit_block,
                    network_genesis_hash,
                    network_chain_id,
                    network_p2p_network_id,
                    network_address_hrp,
                ) in q.fetch_all(&mut *executor).await?
                {
                    chain_obs.insert(
                        nid,
                        ChainObsRow {
                            syncing,
                            current_block,
                            highest_block,
                            consensus_epoch,
                            consensus_view_number,
                            consensus_highest_commit_block,
                            network_genesis_hash,
                            network_chain_id,
                            network_p2p_network_id,
                            network_address_hrp,
                        },
                    );
                }
            }

            if !network_keys.is_empty() {
                let missing_networks: Vec<&String> = network_keys
                    .iter()
                    .filter(|nk| !networks.contains_key(*nk))
                    .collect();
                for chunk in missing_networks.chunks(500) {
                    let ph = crate::database::placeholder_list(chunk.len());
                    let sql = crate::database::bind_placeholders_owned(
                        executor,
                        format!(
                            "SELECT network_key, genesis_hash, chain_id, p2p_network_id, address_hrp FROM networks WHERE network_key IN ({ph})"
                        ),
                    );
                    let mut q = sqlx::query_as::<
                        _,
                        (
                            String,
                            Option<String>,
                            Option<i64>,
                            Option<i64>,
                            Option<String>,
                        ),
                    >(&sql);
                    for nk in chunk {
                        q = q.bind(*nk);
                    }
                    for (nk, genesis, chain, p2p, hrp) in q.fetch_all(&mut *executor).await? {
                        networks.insert(nk, (genesis, chain, p2p, hrp));
                    }
                }
                let missing_ref_heads: Vec<&String> = network_keys
                    .iter()
                    .filter(|nk| !preload.network_reference_heads.contains_key(*nk))
                    .collect();
                for chunk in missing_ref_heads.chunks(500) {
                    let ph = crate::database::placeholder_list(chunk.len());
                    let sql = crate::database::bind_placeholders_owned(
                        executor,
                        format!(
                            "SELECT network_key, block_number FROM network_reference_heads WHERE network_key IN ({ph})"
                        ),
                    );
                    let mut q = sqlx::query_as::<_, (String, Option<i64>)>(&sql);
                    for nk in chunk {
                        q = q.bind(*nk);
                    }
                    for (nk, block_number) in q.fetch_all(&mut *executor).await? {
                        if let Some(block_number) = block_number {
                            network_reference_heads.insert(nk, block_number);
                        }
                    }
                }
                for (nk, block_number) in preload.network_reference_heads {
                    if let Some(block_number) = block_number {
                        network_reference_heads.insert(nk, block_number);
                    }
                }
            }
        } else {
            for (nk, block_number) in preload.network_reference_heads {
                if let Some(block_number) = block_number {
                    network_reference_heads.insert(nk, block_number);
                }
            }
        }

        let mut subject_keys: Vec<&str> = Vec::with_capacity(node_ids.len() + 1);
        subject_keys.push(agent_id);
        for nid in node_ids {
            subject_keys.push(nid.as_str());
        }
        let mut cached_states: HashMap<String, std::sync::Arc<HashMap<String, RuleState>>> =
            HashMap::with_capacity(preload.cached_states.len());
        let mut loaded_states: HashMap<(String, String), RuleState> = HashMap::new();
        let mut missing_subjects: Vec<&str> = Vec::new();
        for &sk in &subject_keys {
            if let Some(cached) = preload.cached_states.remove(sk) {
                cached_states.insert(sk.to_owned(), cached);
            } else {
                missing_subjects.push(sk);
            }
        }
        for chunk in missing_subjects.chunks(500) {
            let ph = crate::database::placeholder_list(chunk.len());
            let sql = crate::database::bind_placeholders_owned(
                executor,
                format!(
                    "SELECT rule_key, subject_key, state, since, pending_since, firing_since, recovering_since, input_kind, input_value, input_detail, evidence_json, evaluation_unavailable, last_evaluated_at FROM alert_rule_state WHERE subject_key IN ({ph})"
                ),
            );
            let mut q = sqlx::query_as::<
                _,
                (
                    String,
                    String,
                    String,
                    String,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    String,
                    Option<f64>,
                    Option<String>,
                    Option<String>,
                    i64,
                    String,
                ),
            >(&sql);
            for sk in chunk {
                q = q.bind(*sk);
            }
            for (
                rule_key,
                subject_key,
                state,
                since,
                pending_since,
                firing_since,
                recovering_since,
                input_kind,
                input_value,
                input_detail,
                evidence_json,
                evaluation_unavailable,
                last_evaluated_at,
            ) in q.fetch_all(&mut *executor).await?
            {
                loaded_states.insert(
                    (rule_key, subject_key),
                    RuleState {
                        state,
                        since,
                        pending_since,
                        firing_since,
                        recovering_since,
                        input_kind,
                        input_value,
                        input_detail,
                        evidence_json,
                        evaluation_unavailable: evaluation_unavailable != 0,
                        last_evaluated_at,
                    },
                );
            }
        }

        Ok(Self {
            rules,
            stale_after_secs,
            node_networks,
            overrides: overrides.unwrap_or_default(),
            agent_last_received_at,
            host_disk,
            host_memory,
            components,
            node_max_value_received_at,
            currency,
            block_states,
            chain_obs,
            networks,
            network_reference_heads,
            cached_states,
            loaded_states,
        })
    }

    fn effective_rule(
        &self,
        rule_key: &str,
        subject_kind: SubjectKind,
        subject_key: &str,
    ) -> Option<EffectiveRule> {
        let raw = self.rules.0.get(rule_key)?;
        let mut enabled = raw.enabled;
        let mut severity = raw.severity.clone();
        let mut condition: RuleCondition = raw.condition.clone()?;
        if subject_kind == SubjectKind::Node && !self.overrides.is_empty() {
            if let Some(network_key) = self.node_networks.get(subject_key)
                && let Some(ov) = self.overrides.get(&(
                    rule_key.to_owned(),
                    "network".to_owned(),
                    network_key.clone(),
                ))
            {
                apply_override(
                    &mut enabled,
                    &mut severity,
                    &mut condition,
                    ov.enabled,
                    ov.severity.clone(),
                    ov.condition_json.as_deref(),
                );
            }
            if let Some(ov) = self.overrides.get(&(
                rule_key.to_owned(),
                "node".to_owned(),
                subject_key.to_owned(),
            )) {
                apply_override(
                    &mut enabled,
                    &mut severity,
                    &mut condition,
                    ov.enabled,
                    ov.severity.clone(),
                    ov.condition_json.as_deref(),
                );
            }
        }
        Some(EffectiveRule {
            rule_key: rule_key.to_owned(),
            enabled,
            severity,
            condition,
            version: raw.version,
        })
    }

    fn lag_withheld_by_currency(&self, node_id: &str, now: OffsetDateTime) -> Option<EvalInput> {
        let currency = self
            .currency
            .get(node_id)
            .map_or(crate::node_currency::NodeCurrency::NeverObserved, |node| {
                node.currency(now)
            });
        if !currency.blocks_lag_figure() {
            return None;
        }
        let crate::node_currency::NodeCurrency::Stale {
            component,
            observed_at,
        } = currency
        else {
            return None;
        };
        let component = component.key();
        let age = (now - observed_at).whole_seconds();
        let detail = if age > 0 {
            format!("{component} observation is {age}s old")
        } else {
            format!("{component} observation is {}s in the future", -age)
        };
        Some(EvalInput::Stale {
            value: 0.0,
            age_secs: age,
            detail,
        })
    }

    fn extract_input(
        &self,
        rule_key: &str,
        subject_kind: SubjectKind,
        subject_key: &str,
        now: OffsetDateTime,
    ) -> EvalInput {
        let stale_after_secs = self.stale_after_secs;
        match (subject_kind, rule_key) {
            (SubjectKind::Agent, "agent.offline") => match &self.agent_last_received_at {
                Some(received_at) => {
                    let age = age_secs(Some(received_at.as_str()), now).unwrap_or(i64::MAX);
                    known(
                        age as f64,
                        format!("last report {}s ago", if age == i64::MAX { 0 } else { age }),
                    )
                }
                None => EvalInput::Unknown {
                    reason: "Agent never reported".to_owned(),
                },
            },
            (SubjectKind::Node, "node.rpc_unreachable") => {
                match self.components.get(subject_key).and_then(|m| m.get("rpc")) {
                    Some(row) => component_input(
                        (
                            Some(row.state.clone()),
                            row.error_code.clone(),
                            row.error_message.clone(),
                            row.observation_at.clone(),
                        ),
                        now,
                        stale_after_secs,
                    ),
                    None => EvalInput::Unknown {
                        reason: "RPC never observed".to_owned(),
                    },
                }
            }
            (SubjectKind::Node, "node.head_subscription_disconnected") => {
                match self
                    .block_states
                    .get(subject_key)
                    .and_then(|row| row.updated_at.as_deref())
                {
                    Some(updated_at) => {
                        let age = age_secs(Some(updated_at), now).unwrap_or(i64::MAX);
                        known(age as f64, format!("block stream silent for {}s", age))
                    }
                    None => EvalInput::Unknown {
                        reason: "No block history observed".to_owned(),
                    },
                }
            }
            (SubjectKind::Node, "node.observation_stale") => {
                match self.node_max_value_received_at.get(subject_key) {
                    Some(received_at) => {
                        let age = age_secs(Some(received_at.as_str()), now).unwrap_or(i64::MAX);
                        known(age as f64, format!("last observation {}s ago", age))
                    }
                    None => EvalInput::Unknown {
                        reason: "Node never observed".to_owned(),
                    },
                }
            }
            (SubjectKind::Node, "node.process_not_running") => {
                match self
                    .components
                    .get(subject_key)
                    .and_then(|m| m.get("process"))
                {
                    Some(row) => component_input(
                        (
                            Some(row.state.clone()),
                            row.error_code.clone(),
                            row.error_message.clone(),
                            row.observation_at.clone(),
                        ),
                        now,
                        stale_after_secs,
                    ),
                    None => EvalInput::Unknown {
                        reason: "Process never observed".to_owned(),
                    },
                }
            }
            (SubjectKind::Node, "node.block_stalled") => {
                if let Some(stale) = self.lag_withheld_by_currency(subject_key, now) {
                    return stale;
                }
                let Some(row) = self.block_states.get(subject_key) else {
                    return EvalInput::Unknown {
                        reason: "No block history observed".to_owned(),
                    };
                };
                if let Some(age) = age_secs(row.observed_at.as_deref(), now)
                    && age > stale_after_secs
                {
                    return EvalInput::Stale {
                        value: 0.0,
                        age_secs: age,
                        detail: format!("block head evidence is {age}s old"),
                    };
                }
                let Some(network_key) = self.node_networks.get(subject_key) else {
                    return EvalInput::Unknown {
                        reason: "Node has no registered Network".to_owned(),
                    };
                };
                let Some(node_head) = row.current_head else {
                    return EvalInput::Unknown {
                        reason: "No node head observed".to_owned(),
                    };
                };
                match self.network_reference_heads.get(network_key).copied() {
                    Some(reference_head) => {
                        let lag = reference_head.saturating_sub(node_head);
                        known(
                            lag as f64,
                            format!(
                                "node head {node_head} is {lag} blocks behind the observed reference head {reference_head}"
                            ),
                        )
                    }
                    None => EvalInput::Unknown {
                        reason: "No Network reference head observed".to_owned(),
                    },
                }
            }
            (SubjectKind::Node, "node.sync_lag") => {
                if let Some(stale) = self.lag_withheld_by_currency(subject_key, now) {
                    return stale;
                }
                let row = self
                    .components
                    .get(subject_key)
                    .and_then(|m| m.get("sync"))
                    .map(|s| {
                        let c = self.chain_obs.get(subject_key);
                        (
                            Some(s.state.clone()),
                            c.and_then(|c| c.syncing),
                            c.and_then(|c| c.current_block),
                            c.and_then(|c| c.highest_block),
                            s.observation_at.clone(),
                        )
                    });
                sync_lag_input(row, now, stale_after_secs)
            }
            (SubjectKind::Node, "node.network_identity_mismatch") => {
                let row = self
                    .components
                    .get(subject_key)
                    .and_then(|m| m.get("network_identity"))
                    .map(|s| {
                        let c = self.chain_obs.get(subject_key);
                        (
                            Some(s.state.clone()),
                            Some(s.value_revision),
                            s.observation_at.clone(),
                            c.and_then(|c| c.network_genesis_hash.clone()),
                            c.and_then(|c| c.network_chain_id),
                            c.and_then(|c| c.network_p2p_network_id),
                            c.and_then(|c| c.network_address_hrp.clone()),
                        )
                    });
                let expected = self
                    .node_networks
                    .get(subject_key)
                    .and_then(|nk| self.networks.get(nk));
                evaluate_network_identity_rows(row.as_ref(), expected, now, stale_after_secs)
            }
            (SubjectKind::Node, "node.consensus_stalled") => {
                let row = self
                    .components
                    .get(subject_key)
                    .and_then(|m| m.get("consensus"))
                    .map(|s| {
                        let c = self.chain_obs.get(subject_key);
                        (
                            Some(s.state.clone()),
                            s.error_code.clone(),
                            s.error_message.clone(),
                            c.and_then(|c| c.consensus_epoch),
                            c.and_then(|c| c.consensus_view_number),
                            c.and_then(|c| c.consensus_highest_commit_block),
                            s.observation_at.clone(),
                        )
                    });
                consensus_input(row, now, stale_after_secs)
            }
            (SubjectKind::Host, "host.disk_pressure") => match &self.host_disk {
                (Some(usage), updated_at) => {
                    if let Some(age) = age_secs(updated_at.as_deref(), now)
                        && age > stale_after_secs
                    {
                        return EvalInput::Stale {
                            value: 0.0,
                            age_secs: age,
                            detail: format!("disk observation is {age}s old"),
                        };
                    }
                    let percent = usage * 100.0;
                    known(percent, format!("worst mount at {percent:.1}% usage"))
                }
                _ => EvalInput::Unknown {
                    reason: "No disk mounts observed".to_owned(),
                },
            },
            (SubjectKind::Host, "host.memory_pressure") => match &self.host_memory {
                Some((Some(used), Some(total), updated_at)) if *total > 0 => {
                    if let Some(age) = age_secs(updated_at.as_deref(), now)
                        && age > stale_after_secs
                    {
                        return EvalInput::Stale {
                            value: 0.0,
                            age_secs: age,
                            detail: format!("memory observation is {age}s old"),
                        };
                    }
                    let percent = *used as f64 / *total as f64 * 100.0;
                    known(percent, format!("memory at {percent:.1}% usage"))
                }
                _ => EvalInput::Unknown {
                    reason: "No memory observation".to_owned(),
                },
            },
            _ => EvalInput::Unsupported {
                reason: format!("rule `{rule_key}` has no v1 input mapping for this subject"),
            },
        }
    }
}

async fn apply_incident_transitions(
    executor: &mut sqlx::AnyConnection,
    subject_kind: SubjectKind,
    subject_key: &str,
    effective: &EffectiveRule,
    input: &EvalInput,
    transition: &Transition,
    now: OffsetDateTime,
) -> Result<EvaluationOutcome, sqlx::Error> {
    let rule_key = effective.rule_key.as_str();
    let mut outcome = EvaluationOutcome {
        state: transition.state.clone(),
        ..Default::default()
    };
    if transition.opens_incident {
        let sequence: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM alert_incidents WHERE rule_key = $1 AND subject_key = $2",
        )
        .bind(rule_key)
        .bind(subject_key)
        .fetch_one(&mut *executor)
        .await?;
        let incident_id = uuid::Uuid::new_v4().to_string();
        let evidence = evidence_json(input, effective, transition, now);
        let opened_at = format_rfc3339(now);
        sqlx::query(
            "INSERT INTO alert_incidents (incident_id, rule_key, rule_version, subject_kind, subject_key, severity, state, sequence, opened_at, opened_evidence_json) VALUES ($1, $2, $3, $4, $5, $6, 'open', $7, $8, $9)",
        )
        .bind(&incident_id)
        .bind(rule_key)
        .bind(effective.version)
        .bind(subject_kind.as_str())
        .bind(subject_key)
        .bind(&effective.severity)
        .bind(sequence)
        .bind(&opened_at)
        .bind(&evidence)
        .execute(&mut *executor)
        .await?;
        outcome.changed = true;
        outcome.opened_incident = Some(incident_id);
        outcome.transition_severity = Some(effective.severity.clone());
    }
    if transition.resolves_incident {
        let resolved_at = format_rfc3339(now);
        let evidence = evidence_json(input, effective, transition, now);
        let result = sqlx::query(
            "UPDATE alert_incidents SET state = 'resolved', resolved_at = $1, resolved_evidence_json = $2 WHERE rule_key = $3 AND subject_key = $4 AND state = 'open'",
        )
        .bind(&resolved_at)
        .bind(&evidence)
        .bind(rule_key)
        .bind(subject_key)
        .execute(&mut *executor)
        .await?;
        if result.rows_affected() > 0 {
            outcome.changed = true;
            outcome.resolved_incident = Some(true);
            outcome.transition_severity = Some(effective.severity.clone());
        }
    }
    Ok(outcome)
}

async fn flush_rule_state_upserts(
    executor: &mut sqlx::AnyConnection,
    upserts: &mut [RuleStateUpsert<'_>],
) -> Result<(), sqlx::Error> {
    upserts.sort_unstable_by(|a, b| {
        a.rule_key
            .cmp(b.rule_key)
            .then_with(|| a.subject_key.cmp(b.subject_key))
    });
    for chunk in upserts.chunks(50) {
        let values = crate::database::row_placeholders(14, chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            executor,
            format!(
                "INSERT INTO alert_rule_state (rule_key, subject_kind, subject_key, state, since, pending_since, firing_since, recovering_since, input_kind, input_value, input_detail, evidence_json, evaluation_unavailable, last_evaluated_at) VALUES {values} ON CONFLICT(rule_key, subject_key) DO UPDATE SET state=excluded.state, since=excluded.since, pending_since=excluded.pending_since, firing_since=excluded.firing_since, recovering_since=excluded.recovering_since, input_kind=excluded.input_kind, input_value=excluded.input_value, input_detail=excluded.input_detail, evidence_json=excluded.evidence_json, evaluation_unavailable=excluded.evaluation_unavailable, last_evaluated_at=excluded.last_evaluated_at"
            ),
        );
        let mut query = sqlx::query(&sql);
        for row in chunk {
            query = query
                .bind(row.rule_key)
                .bind(row.subject_kind)
                .bind(row.subject_key)
                .bind(&row.state)
                .bind(&row.since)
                .bind(row.pending_since.as_deref())
                .bind(row.firing_since.as_deref())
                .bind(row.recovering_since.as_deref())
                .bind(row.input_kind)
                .bind(crate::database::NullableReal(row.input_value))
                .bind(row.input_detail.as_deref())
                .bind(&row.evidence)
                .bind(row.evaluation_unavailable)
                .bind(&row.last_evaluated_at);
        }
        query.execute(&mut *executor).await?;
    }
    Ok(())
}

/// Evaluate every catalog rule against the reporting Agent and its owned
/// Nodes inside the caller's transaction, and record Notification Events
/// for Incident transitions in the same transaction (design §8.3).
#[cfg(test)]
pub async fn evaluate_report(
    executor: &mut sqlx::AnyConnection,
    agent_id: &str,
    node_ids: &[String],
    channels: &crate::config::NotificationChannels,
    now: OffsetDateTime,
) -> Result<usize, AlertError> {
    let (changes, _) = evaluate_report_with_preload(
        executor,
        agent_id,
        node_ids,
        channels,
        now,
        ReportEvalPreload::default(),
    )
    .await?;
    Ok(changes)
}

pub(crate) async fn load_raw_rules(
    executor: &mut sqlx::AnyConnection,
) -> Result<(HashMap<String, RawRuleRow>, i64), sqlx::Error> {
    let mut rules = HashMap::new();
    let mut stale_after_secs = 120_i64;
    for (rule_key, enabled, severity, version, condition_json) in
        sqlx::query_as::<_, (String, i64, String, i64, String)>(
            "SELECT rule_key, enabled, severity, version, condition_json FROM alert_rules",
        )
        .fetch_all(&mut *executor)
        .await?
    {
        let condition = serde_json::from_str::<RuleCondition>(&condition_json).ok();
        if rule_key == "node.observation_stale"
            && let Some(ref condition) = condition
        {
            stale_after_secs = condition.threshold.map(|t| t as i64).unwrap_or(120).max(1);
        }
        rules.insert(
            rule_key,
            RawRuleRow {
                enabled: enabled != 0,
                severity,
                version,
                condition,
            },
        );
    }
    Ok((rules, stale_after_secs))
}

pub(crate) async fn load_raw_overrides(
    executor: &mut sqlx::AnyConnection,
) -> Result<CachedAlertOverrides, sqlx::Error> {
    let mut overrides = HashMap::new();
    for (rule_key, scope_kind, scope_value, enabled, severity, condition_json) in
        sqlx::query_as::<
            _,
            (
                String,
                String,
                String,
                Option<i64>,
                Option<String>,
                Option<String>,
            ),
        >(
            "SELECT rule_key, scope_kind, scope_value, enabled, severity, condition_json FROM alert_rule_overrides",
        )
        .fetch_all(&mut *executor)
        .await?
    {
        overrides.insert(
            (rule_key, scope_kind, scope_value),
            OverrideRow {
                enabled: enabled.map(|flag| flag != 0),
                severity,
                condition_json,
            },
        );
    }
    Ok(overrides)
}

pub(crate) async fn evaluate_report_with_preload(
    executor: &mut sqlx::AnyConnection,
    agent_id: &str,
    node_ids: &[String],
    channels: &crate::config::NotificationChannels,
    now: OffsetDateTime,
    preload: ReportEvalPreload,
) -> Result<(usize, Vec<(String, HashMap<String, RuleState>)>), AlertError> {
    let ctx = ReportEvalContext::load_with_preload(executor, agent_id, node_ids, preload).await?;
    let now_text = format_rfc3339(now);
    let mut changes = 0usize;
    let mut upserts: Vec<RuleStateUpsert<'_>> = Vec::new();
    let mut seen_keys: std::collections::HashSet<(&str, &str)> = std::collections::HashSet::new();

    for rule in CATALOG {
        let targets: Vec<&str> = match rule.subject_kind {
            SubjectKind::Agent | SubjectKind::Host => vec![agent_id],
            SubjectKind::Node => node_ids.iter().map(String::as_str).collect(),
            _ => continue,
        };
        for subject_key in targets {
            let Some(effective) = ctx.effective_rule(rule.key, rule.subject_kind, subject_key)
            else {
                continue;
            };
            let existing = ctx.existing_state(rule.key, subject_key);
            if !effective.enabled {
                if existing.is_some_and(|state| state.state == "recovering") {
                    sqlx::query(
                        "UPDATE alert_rule_state SET recovering_since = NULL, evaluation_unavailable = 1 \
                         WHERE rule_key = $1 AND subject_key = $2 AND state = 'recovering'",
                    )
                    .bind(rule.key)
                    .bind(subject_key)
                    .execute(&mut *executor)
                    .await?;
                }
                continue;
            }
            let input = ctx.extract_input(rule.key, rule.subject_kind, subject_key, now);
            let default_state;
            let state = match existing {
                Some(state) => state,
                None => {
                    default_state = RuleState {
                        state: "normal".to_owned(),
                        since: now_text.clone(),
                        pending_since: None,
                        firing_since: None,
                        recovering_since: None,
                        input_kind: "known".to_owned(),
                        input_value: None,
                        input_detail: None,
                        evidence_json: None,
                        evaluation_unavailable: false,
                        last_evaluated_at: now_text.clone(),
                    };
                    &default_state
                }
            };
            let transition = project_transition(state, &input, &effective.condition, now);
            let mut outcome = apply_incident_transitions(
                executor,
                rule.subject_kind,
                subject_key,
                &effective,
                &input,
                &transition,
                now,
            )
            .await?;
            outcome.changed |= transition.state != state.state
                || transition.evaluation_unavailable != state.evaluation_unavailable;
            record_transition_events(
                executor,
                &outcome,
                rule,
                rule.subject_kind,
                subject_key,
                channels,
                now,
            )
            .await?;
            changes += outcome.changed as usize;

            let (input_kind, input_value, input_detail) = match &input {
                EvalInput::Known { value, detail } => ("known", Some(*value), Some(detail.clone())),
                EvalInput::Unknown { reason } => ("unknown", None, Some(reason.clone())),
                EvalInput::Stale { detail, .. } => ("stale", None, Some(detail.clone())),
                EvalInput::Unsupported { reason } | EvalInput::ProviderUnavailable { reason } => {
                    ("unsupported", None, Some(reason.clone()))
                }
            };
            if seen_keys.insert((rule.key, subject_key)) {
                upserts.push(RuleStateUpsert {
                    rule_key: rule.key,
                    subject_kind: rule.subject_kind.as_str(),
                    subject_key,
                    state: transition.state.clone(),
                    since: transition.since.clone(),
                    pending_since: transition.pending_since.clone(),
                    firing_since: transition.firing_since.clone(),
                    recovering_since: transition.recovering_since.clone(),
                    input_kind,
                    input_value,
                    input_detail,
                    evidence: evidence_json_at(&input, &effective, &transition, &now_text),
                    evaluation_unavailable: i64::from(transition.evaluation_unavailable),
                    last_evaluated_at: now_text.clone(),
                });
            }
        }
    }
    flush_rule_state_upserts(executor, &mut upserts).await?;
    let mut next_states_by_subject: HashMap<String, HashMap<String, RuleState>> = HashMap::new();
    for row in upserts {
        next_states_by_subject
            .entry(row.subject_key.to_owned())
            .or_default()
            .insert(
                row.rule_key.to_owned(),
                RuleState {
                    state: row.state,
                    since: row.since,
                    pending_since: row.pending_since,
                    firing_since: row.firing_since,
                    recovering_since: row.recovering_since,
                    input_kind: row.input_kind.to_owned(),
                    input_value: row.input_value,
                    input_detail: row.input_detail,
                    evidence_json: Some(row.evidence),
                    evaluation_unavailable: row.evaluation_unavailable != 0,
                    last_evaluated_at: row.last_evaluated_at,
                },
            );
    }
    for ((rule_key, subject_key), state) in ctx.loaded_states {
        next_states_by_subject
            .entry(subject_key)
            .or_default()
            .entry(rule_key)
            .or_insert(state);
    }
    for (subject_key, arc_map) in ctx.cached_states {
        let entry = next_states_by_subject.entry(subject_key).or_default();
        for (rule_key, state) in arc_map.iter() {
            if !entry.contains_key(rule_key) {
                entry.insert(rule_key.clone(), state.clone());
            }
        }
    }
    Ok((changes, next_states_by_subject.into_iter().collect()))
}

/// Evaluate Validator-specific rules after a provider refresh. Provider
/// degradation remains isolated to the Validator subject and never changes
/// Node health or Server readiness.
pub async fn evaluate_validator(
    db: &crate::database::ServerDatabase,
    validator_id: &str,
    channels: &crate::config::NotificationChannels,
    now: OffsetDateTime,
) -> Result<usize, AlertError> {
    let mut tx = crate::database::begin(db.pool()).await?;
    let changes = evaluate_validator_in_transaction(&mut tx, validator_id, channels, now).await?;
    tx.commit().await?;
    Ok(changes)
}

/// Evaluate Validator rules on an existing transaction so provider projection,
/// Incident transitions, and notification outbox rows commit atomically.
pub async fn evaluate_validator_in_transaction(
    executor: &mut sqlx::AnyConnection,
    validator_id: &str,
    channels: &crate::config::NotificationChannels,
    now: OffsetDateTime,
) -> Result<usize, AlertError> {
    let mut changes = 0usize;
    for rule in CATALOG
        .iter()
        .filter(|rule| rule.subject_kind == SubjectKind::Validator)
    {
        let outcome = evaluate_rule(
            executor,
            rule.key,
            SubjectKind::Validator,
            validator_id,
            now,
        )
        .await?;
        record_transition_events(
            executor,
            &outcome,
            rule,
            SubjectKind::Validator,
            validator_id,
            channels,
            now,
        )
        .await?;
        changes += outcome.changed as usize;
    }
    Ok(changes)
}
/// Notification Events for Incident transitions, written in the caller's
/// transaction next to the transition itself. A manual retry never re-runs
/// this: it re-arms the existing Delivery row.
async fn record_transition_events(
    executor: &mut sqlx::AnyConnection,
    outcome: &EvaluationOutcome,
    rule: &RuleDefinition,
    subject_kind: SubjectKind,
    subject_key: &str,
    channels: &crate::config::NotificationChannels,
    now: OffsetDateTime,
) -> Result<(), AlertError> {
    if outcome.opened_incident.is_some() {
        let severity = outcome
            .transition_severity
            .as_deref()
            .unwrap_or(rule.default_severity);
        crate::notifications::record_notification_event(
            executor,
            crate::notifications::NotificationEventInput {
                kind: "incident",
                incident_id: outcome.opened_incident.as_deref(),
                rule_key: Some(rule.key),
                subject: Some((subject_kind, subject_key)),
                severity,
                summary: &format!(
                    "Incident opened: {} on {} {}",
                    rule.key,
                    subject_kind.as_str(),
                    subject_key
                ),
            },
            channels,
            now,
        )
        .await?;
    }
    if outcome.resolved_incident == Some(true) {
        let severity = outcome
            .transition_severity
            .as_deref()
            .unwrap_or(rule.default_severity);
        crate::notifications::record_notification_event(
            executor,
            crate::notifications::NotificationEventInput {
                kind: "incident",
                incident_id: None,
                rule_key: Some(rule.key),
                subject: Some((subject_kind, subject_key)),
                severity,
                summary: &format!(
                    "Incident resolved: {} on {} {}",
                    rule.key,
                    subject_kind.as_str(),
                    subject_key
                ),
            },
            channels,
            now,
        )
        .await?;
    }
    Ok(())
}

enum FencedEvaluation {
    Shutdown,
    Evaluated(usize),
}

/// Evaluate all catalog rules matching `kinds` for a single subject under its
/// write fence, re-checking liveness inside the transaction before writing.
async fn evaluate_fenced_subject(
    state: &crate::http::AppState,
    fence: &crate::http::write_fence::KeyedFence,
    live_sql: &str,
    subject_id: &str,
    kinds: &[SubjectKind],
    now: OffsetDateTime,
) -> Result<FencedEvaluation, AlertError> {
    if state.is_shutting_down() {
        return Ok(FencedEvaluation::Shutdown);
    }
    let _fence = fence.hold(subject_id).await;
    // Take the write transaction before the ingestion guard. With the SQLite
    // Backend the pool has one connection, so starting the transaction can
    // wait behind the retention sweep; holding the guard across that wait
    // would make graceful shutdown drain a pass that has not begun its
    // critical section. Once the transaction exists the guard either succeeds
    // and the pass is drained, or shutdown has started and the untouched
    // transaction is rolled back.
    let mut tx = crate::database::begin(state.db().pool()).await?;
    let Some(_guard) = state.ingestion_guard() else {
        let _ = tx.rollback().await;
        return Ok(FencedEvaluation::Shutdown);
    };
    let still_live: Option<i64> = sqlx::query_scalar(live_sql)
        .bind(subject_id)
        .fetch_optional(&mut *tx)
        .await?;
    if still_live.is_none() {
        let _ = tx.rollback().await;
        return Ok(FencedEvaluation::Evaluated(0));
    }

    let mut changes = 0usize;
    for rule in CATALOG
        .iter()
        .filter(|rule| kinds.contains(&rule.subject_kind))
    {
        let outcome = evaluate_rule(&mut tx, rule.key, rule.subject_kind, subject_id, now).await?;
        record_transition_events(
            &mut tx,
            &outcome,
            rule,
            rule.subject_kind,
            subject_id,
            state.channels(),
            now,
        )
        .await?;
        changes += outcome.changed as usize;
    }
    tx.commit().await?;
    Ok(FencedEvaluation::Evaluated(changes))
}

/// The full evaluation sweep: every catalog rule against every active
/// subject. Runs as a bounded background task (Server restart restores timers
/// from persisted state; the sweep applies current facts immediately).
/// Each subject is evaluated in its own fenced transaction so the sweep never
/// interleaves with concurrent Report ingestion, Node Purge, Agent Removal,
/// or Validator refresh on the same subject.
pub async fn sweep(state: &crate::http::AppState) -> Result<usize, AlertError> {
    if state.is_shutting_down() {
        return Ok(0);
    }
    let pool = state.db().pool();
    // Snapshot active subjects outside any fence/transaction, then fence each
    // subject individually before re-checking its liveness and writing state.
    let agents: Vec<String> = sqlx::query_scalar(
        "SELECT agent_id FROM agents WHERE deleted_at IS NULL ORDER BY agent_id",
    )
    .fetch_all(pool)
    .await?;
    let nodes: Vec<String> =
        sqlx::query_scalar("SELECT node_id FROM nodes WHERE lifecycle = 'active' ORDER BY node_id")
            .fetch_all(pool)
            .await?;
    let validators: Vec<String> =
        sqlx::query_scalar("SELECT validator_id FROM validators ORDER BY validator_id")
            .fetch_all(pool)
            .await?;

    let now = now_utc();
    let fences = state.write_fences();
    let mut changes = 0usize;

    for agent_id in &agents {
        match evaluate_fenced_subject(
            state,
            &fences.agents,
            "SELECT 1 FROM agents WHERE agent_id = $1 AND deleted_at IS NULL",
            agent_id,
            &[SubjectKind::Agent, SubjectKind::Host],
            now,
        )
        .await?
        {
            FencedEvaluation::Evaluated(delta) => changes += delta,
            FencedEvaluation::Shutdown => return Ok(changes),
        }
    }
    for node_id in &nodes {
        match evaluate_fenced_subject(
            state,
            &fences.nodes,
            "SELECT 1 FROM nodes WHERE node_id = $1 AND lifecycle = 'active'",
            node_id,
            &[SubjectKind::Node],
            now,
        )
        .await?
        {
            FencedEvaluation::Evaluated(delta) => changes += delta,
            FencedEvaluation::Shutdown => return Ok(changes),
        }
    }
    for validator_id in &validators {
        match evaluate_fenced_subject(
            state,
            &fences.validators,
            "SELECT 1 FROM validators WHERE validator_id = $1",
            validator_id,
            &[SubjectKind::Validator],
            now,
        )
        .await?
        {
            FencedEvaluation::Evaluated(delta) => changes += delta,
            FencedEvaluation::Shutdown => return Ok(changes),
        }
    }

    state.ingestion_cache().clear_alert_states();
    Ok(changes)
}

// ---------------------------------------------------------------------------
// Suppression matching (Silence + Maintenance)
// ---------------------------------------------------------------------------

/// One active suppression policy matching a subject.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SuppressionMatch {
    pub kind: &'static str,
    pub id: String,
    pub reason: String,
    pub starts_at: String,
    pub ends_at: String,
    /// Maintenance-only: whether this match marks the Incident suppressed.
    /// Silences never mark Incidents.
    pub marks_incident: bool,
}

/// Subject context needed to resolve Agent/Network matchers for Node
/// subjects.
struct SubjectContext {
    agent_id: Option<String>,
    network_key: Option<String>,
}

async fn subject_context(
    executor: &mut sqlx::AnyConnection,

    subject_kind: SubjectKind,
    subject_key: &str,
) -> Result<SubjectContext, sqlx::Error> {
    let (agent_id, network_key) = if subject_kind == SubjectKind::Node {
        let row = sqlx::query_as::<_, (Option<String>, Option<String>)>(
            "SELECT agent_id, network_key FROM nodes WHERE node_id = $1",
        )
        .bind(subject_key)
        .fetch_optional(&mut *executor)
        .await?;
        match row {
            Some((agent_id, network_key)) => (agent_id, network_key),
            None => (None, None),
        }
    } else {
        (None, None)
    };
    Ok(SubjectContext {
        agent_id,
        network_key,
    })
}

fn silence_matches(
    matcher_kind: &str,
    matcher_value: Option<&str>,
    subject_kind: SubjectKind,
    subject_key: &str,
    context: &SubjectContext,
) -> bool {
    match matcher_kind {
        "all" => true,
        "agent" => match subject_kind {
            SubjectKind::Agent | SubjectKind::Host => Some(subject_key) == matcher_value,
            SubjectKind::Node => context.agent_id.as_deref() == matcher_value,
            _ => false,
        },
        "node" => subject_kind == SubjectKind::Node && Some(subject_key) == matcher_value,
        "network" => {
            subject_kind == SubjectKind::Node && context.network_key.as_deref() == matcher_value
        }
        _ => false,
    }
}

fn maintenance_matches(
    scope_kind: &str,
    scope_value: &str,
    subject_kind: SubjectKind,
    subject_key: &str,
    context: &SubjectContext,
) -> bool {
    match scope_kind {
        "agent" => match subject_kind {
            SubjectKind::Agent | SubjectKind::Host => subject_key == scope_value,
            SubjectKind::Node => context.agent_id.as_deref() == Some(scope_value),
            _ => false,
        },
        "node" => subject_kind == SubjectKind::Node && subject_key == scope_value,
        "network" => {
            subject_kind == SubjectKind::Node && context.network_key.as_deref() == Some(scope_value)
        }
        _ => false,
    }
}

/// All active suppression matches (Silence + Maintenance) for one subject.
/// Silence suppresses delivery only; Maintenance also marks
/// expected offline/process/RPC Incidents suppressed. Both reasons stay
/// visible independently when they overlap.
pub async fn suppressions_for_subject(
    executor: &mut sqlx::AnyConnection,
    rule_key: &str,
    subject_kind: SubjectKind,
    subject_key: &str,
    now: OffsetDateTime,
) -> Result<Vec<SuppressionMatch>, sqlx::Error> {
    let now_text = format_rfc3339(now);
    let context = subject_context(executor, subject_kind, subject_key).await?;
    let mut matches = Vec::new();

    let silences = sqlx::query_as::<_, (String, String, Option<String>, String, String, String)>(
        "SELECT silence_id, matcher_kind, matcher_value, reason, starts_at, ends_at FROM silences WHERE cancelled_at IS NULL AND starts_at <= $1 AND ends_at > $2 ORDER BY ends_at",
    )
    .bind(&now_text)
    .bind(&now_text)
    .fetch_all(&mut *executor)
    .await?;
    for (id, matcher_kind, matcher_value, reason, starts_at, ends_at) in silences {
        if silence_matches(
            &matcher_kind,
            matcher_value.as_deref(),
            subject_kind,
            subject_key,
            &context,
        ) {
            matches.push(SuppressionMatch {
                kind: "silence",
                id,
                reason,
                starts_at,
                ends_at,
                marks_incident: false,
            });
        }
    }

    let windows = sqlx::query_as::<_, (String, String, String, String, String, String, String)>(
        "SELECT window_id, scope_kind, scope_value, expected_rule_keys, reason, starts_at, ends_at FROM maintenance_windows WHERE cancelled_at IS NULL AND starts_at <= $1 AND ends_at > $2 ORDER BY ends_at",
    )
    .bind(&now_text)
    .bind(&now_text)
    .fetch_all(&mut *executor)
    .await?;
    for (id, scope_kind, scope_value, expected_rule_keys, reason, starts_at, ends_at) in windows {
        // Fail closed: corrupted stored JSON never degrades into a wildcard
        // suppression (empty = match any Rule is an explicit Owner choice,
        // not a parse-failure fallback).
        let Ok(expected) = serde_json::from_str::<Vec<String>>(&expected_rule_keys) else {
            continue;
        };
        if !expected.is_empty() && !expected.iter().any(|key| key == rule_key) {
            continue;
        }
        if maintenance_matches(
            &scope_kind,
            &scope_value,
            subject_kind,
            subject_key,
            &context,
        ) {
            matches.push(SuppressionMatch {
                kind: "maintenance",
                id,
                reason,
                starts_at,
                ends_at,
                marks_incident: true,
            });
        }
    }

    matches.sort_by(|a, b| a.ends_at.cmp(&b.ends_at));
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::format_rfc3339;
    use sqlx::AnyPool;
    use tempfile::tempdir;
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

    async fn seed_subject(pool: &AnyPool, agent_id: &str, node_id: &str) {
        sqlx::query("INSERT INTO users (user_id, username, role, password_hash, created_at, updated_at) VALUES ('owner', 'owner', 'owner', 'hash', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(pool).await.unwrap();
        sqlx::query("INSERT INTO agents (agent_id, agent_epoch, created_at, updated_at) VALUES ($1, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .bind(agent_id)
            .execute(pool).await.unwrap();
        sqlx::query("INSERT INTO networks (network_key, display_name, genesis_hash, chain_id, p2p_network_id, address_hrp, created_at, updated_at) VALUES ('mainnet', 'Main', '0xgenesis', 210425, 1, 'lat', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(pool).await.unwrap();
        sqlx::query("INSERT INTO nodes (node_id, agent_id, network_key, rpc_endpoint, lifecycle, visibility, inventory_revision, first_seen_at, updated_at) VALUES ($1, $2, 'mainnet', 'ws://127.0.0.1:1', 'active', 'private', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .bind(node_id)
            .bind(agent_id)
            .execute(pool).await.unwrap();
    }

    async fn set_rpc_state(
        pool: &AnyPool,
        agent_id: &str,
        node_id: &str,
        state: &str,
        error: Option<(&str, &str)>,
        observed_at: OffsetDateTime,
    ) {
        let now = format_rfc3339(observed_at);
        let (error_code, error_message) = error.unwrap_or(("", ""));
        sqlx::query("INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, attempted_at, observed_at, received_at, observation_at, state_revision, value_revision, error_code, error_message) VALUES ($1, 'node', $2, $3, 'rpc', $4, $5, $6, $7, $7, 1, 1, $8, $9) ON CONFLICT(agent_id, scope, scope_key, component_key) DO UPDATE SET state=excluded.state, received_at=excluded.received_at, observation_at=excluded.observation_at, state_revision=component_status.state_revision+1, error_code=excluded.error_code, error_message=excluded.error_message")
            .bind(agent_id)
            .bind(node_id)
            .bind(node_id)
            .bind(state)
            .bind(&now)
            .bind(&now)
            .bind(&now)
            .bind(if error.is_some() { error_code } else { "" })
            .bind(if error.is_some() { error_message } else { "" })
            .execute(pool)
            .await
            .unwrap();
    }

    async fn update_condition(pool: &AnyPool, rule_key: &str, condition: RuleCondition) {
        let json = serde_json::to_string(&condition).unwrap();
        sqlx::query("UPDATE alert_rules SET condition_json = $1 WHERE rule_key = $2")
            .bind(json)
            .bind(rule_key)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn count_incidents(pool: &AnyPool, rule_key: &str, subject_key: &str) -> (i64, i64) {
        let open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM alert_incidents WHERE rule_key = $1 AND subject_key = $2 AND state = 'open'",
        )
        .bind(rule_key)
        .bind(subject_key)
        .fetch_one(pool)
        .await
        .unwrap();
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM alert_incidents WHERE rule_key = $1 AND subject_key = $2",
        )
        .bind(rule_key)
        .bind(subject_key)
        .fetch_one(pool)
        .await
        .unwrap();
        (open, total)
    }

    async fn evaluate(
        pool: &AnyPool,
        rule_key: &str,
        subject_kind: SubjectKind,
        subject_key: &str,
        now: OffsetDateTime,
    ) -> EvaluationOutcome {
        let mut conn = pool.acquire().await.unwrap();
        evaluate_rule(&mut conn, rule_key, subject_kind, subject_key, now)
            .await
            .unwrap()
    }

    async fn extract(
        pool: &AnyPool,
        rule_key: &str,
        subject_kind: SubjectKind,
        subject_key: &str,
        now: OffsetDateTime,
    ) -> EvalInput {
        let mut conn = pool.acquire().await.unwrap();
        extract_input(&mut conn, rule_key, subject_kind, subject_key, now, 120)
            .await
            .unwrap()
    }

    async fn effective(
        pool: &AnyPool,
        rule_key: &str,
        subject_kind: SubjectKind,
        subject_key: &str,
    ) -> EffectiveRule {
        let mut conn = pool.acquire().await.unwrap();
        effective_rule(&mut conn, rule_key, subject_kind, subject_key)
            .await
            .unwrap()
            .expect("rule exists")
    }

    async fn suppressions(
        pool: &AnyPool,
        rule_key: &str,
        subject_kind: SubjectKind,
        subject_key: &str,
        now: OffsetDateTime,
    ) -> Vec<SuppressionMatch> {
        let mut conn = pool.acquire().await.unwrap();
        suppressions_for_subject(&mut conn, rule_key, subject_kind, subject_key, now)
            .await
            .unwrap()
    }

    async fn report_eval(
        pool: &AnyPool,
        agent_id: &str,
        node_ids: &[String],
        now: OffsetDateTime,
    ) -> usize {
        let mut conn = pool.acquire().await.unwrap();
        evaluate_report(
            &mut conn,
            agent_id,
            node_ids,
            &crate::config::NotificationChannels::default(),
            now,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn catalog_seeds_all_rules_and_is_idempotent() {
        let (_dir, pool) = test_pool().await;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM alert_rules")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, CATALOG.len() as i64);
        // Re-seeding never overwrites Owner edits.
        sqlx::query(
            "UPDATE alert_rules SET severity = 'critical' WHERE rule_key = 'agent.offline'",
        )
        .execute(&pool)
        .await
        .unwrap();
        {
            let mut conn = pool.acquire().await.unwrap();
            seed_catalog(&mut conn).await.unwrap();
        }
        let severity: String =
            sqlx::query_scalar("SELECT severity FROM alert_rules WHERE rule_key = 'agent.offline'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(severity, "critical");
    }

    #[test]
    fn condition_validation_is_typed_per_rule() {
        // Boolean-fact rules reject a threshold.
        assert!(
            validate_condition(
                "node.rpc_unreachable",
                &RuleCondition::with_threshold(60, 120, 90.0)
            )
            .is_err()
        );
        assert!(
            validate_condition("node.rpc_unreachable", &RuleCondition::boolean(60, 120)).is_ok()
        );
        // Threshold rules require the threshold within bounds.
        assert!(
            validate_condition(
                "host.memory_pressure",
                &RuleCondition::with_threshold(60, 120, 101.0)
            )
            .is_err()
        );
        assert!(
            validate_condition(
                "host.memory_pressure",
                &RuleCondition::with_threshold(60, 120, 90.0)
            )
            .is_ok()
        );
        assert!(
            validate_condition("host.memory_pressure", &RuleCondition::boolean(60, 120)).is_err()
        );
        // Durations are bounded and unknown rules are rejected.
        assert!(
            validate_condition(
                "agent.offline",
                &RuleCondition::with_threshold(0, 120, 120.0)
            )
            .is_err()
        );
        assert!(validate_condition("nope", &RuleCondition::boolean(60, 120)).is_err());
        // Unknown JSON parameters are rejected by serde.
        let bad = r#"{"for_secs":60,"recovery_for_secs":120,"threshold":90.0,"script":"rm -rf"}"#;
        assert!(serde_json::from_str::<RuleCondition>(bad).is_err());
    }

    #[test]
    fn state_machine_opens_and_resolves_incidents() {
        let now = base_time();
        let condition = RuleCondition::with_threshold(60, 120, 90.0);
        let default = RuleState {
            state: "normal".to_owned(),
            since: format_rfc3339(now),
            pending_since: None,
            firing_since: None,
            recovering_since: None,
            input_kind: "known".to_owned(),
            input_value: None,
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(now),
        };

        // Known firing at 95% -> pending.
        let firing = EvalInput::Known {
            value: 95.0,
            detail: "memory at 95.0% usage".to_owned(),
        };
        let t1 = now + time::Duration::seconds(10);
        let transition = project_transition(&default, &firing, &condition, t1);
        assert_eq!(transition.state, "pending");
        assert!(!transition.opens_incident);

        // Sustained firing past `for` -> opens an Incident.
        let pending_state = RuleState {
            state: transition.state.clone(),
            since: transition.since.clone(),
            pending_since: transition.pending_since.clone(),
            firing_since: transition.firing_since.clone(),
            recovering_since: transition.recovering_since.clone(),
            input_kind: "known".to_owned(),
            input_value: Some(95.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(t1),
        };
        let t2 = t1 + time::Duration::seconds(120);
        let transition = project_transition(&pending_state, &firing, &condition, t2);
        assert_eq!(transition.state, "firing");
        assert!(transition.opens_incident);

        // Known recovery -> recovering, then sustained recovery resolves.
        let ok = EvalInput::Known {
            value: 20.0,
            detail: "memory at 20.0% usage".to_owned(),
        };
        let firing_state = RuleState {
            state: "firing".to_owned(),
            since: format_rfc3339(t2),
            pending_since: None,
            firing_since: Some(format_rfc3339(t2)),
            recovering_since: None,
            input_kind: "known".to_owned(),
            input_value: Some(95.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(t2),
        };
        let t3 = t2 + time::Duration::seconds(30);
        let transition = project_transition(&firing_state, &ok, &condition, t3);
        assert_eq!(transition.state, "recovering");
        assert!(!transition.resolves_incident);
        let recovering_state = RuleState {
            state: transition.state.clone(),
            since: transition.since.clone(),
            pending_since: None,
            firing_since: None,
            recovering_since: transition.recovering_since.clone(),
            input_kind: "known".to_owned(),
            input_value: Some(20.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(t3),
        };
        let t4 = t3 + time::Duration::seconds(300);
        let transition = project_transition(&recovering_state, &ok, &condition, t4);
        assert_eq!(transition.state, "normal");
        assert!(transition.resolves_incident);
    }

    #[test]
    fn unknown_and_stale_never_silently_resolve() {
        let now = base_time();
        let condition = RuleCondition::with_threshold(60, 120, 90.0);
        let firing_state = RuleState {
            state: "firing".to_owned(),
            since: format_rfc3339(now),
            pending_since: None,
            firing_since: Some(format_rfc3339(now)),
            recovering_since: None,
            input_kind: "known".to_owned(),
            input_value: Some(95.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(now),
        };
        let unknown = EvalInput::Unknown {
            reason: "probe failed".to_owned(),
        };
        let t = now + time::Duration::hours(1);
        let transition = project_transition(&firing_state, &unknown, &condition, t);
        assert_eq!(transition.state, "firing");
        assert!(transition.evaluation_unavailable);
        assert!(!transition.resolves_incident);

        // Stale during recovery invalidates the whole recovery window: a
        // stale value may be ancient, so it cannot count as continuous fresh
        // evidence, and the later fresh Known recovery must sustain the full
        // duration from its own arrival time.
        let recovering = RuleState {
            state: "recovering".to_owned(),
            since: format_rfc3339(now),
            pending_since: None,
            firing_since: None,
            recovering_since: Some(format_rfc3339(now)),
            input_kind: "known".to_owned(),
            input_value: Some(20.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(now),
        };
        let stale = EvalInput::Stale {
            value: 20.0,
            age_secs: 9999,
            detail: "last value 20.0".to_owned(),
        };
        let t_stale = now + time::Duration::seconds(500);
        let transition = project_transition(&recovering, &stale, &condition, t_stale);
        assert_eq!(transition.state, "recovering");
        assert!(transition.evaluation_unavailable);
        assert!(transition.recovering_since.is_none());
        assert!(!transition.resolves_incident);

        // A fresh Known recovery after the stale gap starts a NEW window: the
        // pre-stale timer (recorded at `now`, 500s earlier) must not be reused.
        let stale_state = RuleState {
            state: "recovering".to_owned(),
            since: transition.since.clone(),
            pending_since: None,
            firing_since: None,
            recovering_since: None,
            input_kind: "stale".to_owned(),
            input_value: Some(20.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: true,
            last_evaluated_at: format_rfc3339(t_stale),
        };
        let fresh = EvalInput::Known {
            value: 20.0,
            detail: "fresh recovery".to_owned(),
        };
        let t_fresh = t_stale + time::Duration::seconds(1);
        let started = project_transition(&stale_state, &fresh, &condition, t_fresh);
        assert_eq!(started.state, "recovering");
        assert_eq!(
            started.recovering_since.as_deref(),
            Some(format_rfc3339(t_fresh).as_str())
        );
        assert!(!started.resolves_incident);

        // The recovery window is 120s from the fresh arrival: 100s later is
        // too early even though the old timer is long exhausted.
        let sustained_state = RuleState {
            state: started.state.clone(),
            since: started.since.clone(),
            pending_since: None,
            firing_since: None,
            recovering_since: started.recovering_since.clone(),
            input_kind: "known".to_owned(),
            input_value: Some(20.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(t_fresh),
        };
        let too_early = project_transition(
            &sustained_state,
            &fresh,
            &condition,
            t_fresh + time::Duration::seconds(100),
        );
        assert!(!too_early.resolves_incident);
        let resolved = project_transition(
            &sustained_state,
            &fresh,
            &condition,
            t_fresh + time::Duration::seconds(121),
        );
        assert_eq!(resolved.state, "normal");
        assert!(resolved.resolves_incident);

        // Unsupported never alerts and never changes state.
        let unsupported = EvalInput::Unsupported {
            reason: "component unsupported".to_owned(),
        };
        let transition = project_transition(&firing_state, &unsupported, &condition, t);
        assert_eq!(transition.state, "firing");
        assert!(!transition.evaluation_unavailable);
    }

    #[test]
    fn provider_unavailable_restarts_fresh_recovery() {
        let now = base_time();
        let condition = RuleCondition::boolean(0, 120);
        let state = RuleState {
            state: "recovering".to_owned(),
            since: format_rfc3339(now - time::Duration::seconds(60)),
            pending_since: None,
            firing_since: None,
            recovering_since: Some(format_rfc3339(now - time::Duration::seconds(60))),
            input_kind: "known".to_owned(),
            input_value: Some(0.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(now - time::Duration::seconds(60)),
        };
        let unavailable = EvalInput::ProviderUnavailable {
            reason: "provider failed".to_owned(),
        };
        let unavailable_transition = project_transition(&state, &unavailable, &condition, now);
        assert_eq!(unavailable_transition.state, "recovering");
        assert!(unavailable_transition.evaluation_unavailable);
        assert!(unavailable_transition.recovering_since.is_none());

        let after_unavailable = RuleState {
            state: unavailable_transition.state,
            since: unavailable_transition.since,
            pending_since: unavailable_transition.pending_since,
            firing_since: unavailable_transition.firing_since,
            recovering_since: unavailable_transition.recovering_since,
            input_kind: "unsupported".to_owned(),
            input_value: None,
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: unavailable_transition.evaluation_unavailable,
            last_evaluated_at: format_rfc3339(now),
        };
        let fresh = EvalInput::Known {
            value: 0.0,
            detail: "fresh recovery".to_owned(),
        };
        let started = project_transition(
            &after_unavailable,
            &fresh,
            &condition,
            now + time::Duration::seconds(1),
        );
        assert_eq!(started.state, "recovering");
        assert!(started.recovering_since.is_some());
        assert!(!started.resolves_incident);

        let sustained_state = RuleState {
            state: started.state,
            since: started.since,
            pending_since: started.pending_since,
            firing_since: started.firing_since,
            recovering_since: started.recovering_since,
            input_kind: "known".to_owned(),
            input_value: Some(0.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(now + time::Duration::seconds(1)),
        };
        let resolved = project_transition(
            &sustained_state,
            &fresh,
            &condition,
            now + time::Duration::seconds(122),
        );
        assert_eq!(resolved.state, "normal");
        assert!(resolved.resolves_incident);
    }

    #[test]
    fn unsupported_input_restarts_timers_and_refire_keeps_one_incident() {
        let now = base_time();
        let condition = RuleCondition::with_threshold(60, 120, 90.0);

        // Unsupported input must not borrow evidence from before the
        // unsupported interval: every timer restarts.
        let recovering = RuleState {
            state: "recovering".to_owned(),
            since: format_rfc3339(now),
            pending_since: None,
            firing_since: None,
            recovering_since: Some(format_rfc3339(now)),
            input_kind: "known".to_owned(),
            input_value: Some(20.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(now),
        };
        let t = now + time::Duration::seconds(500);
        let unsupported = EvalInput::Unsupported {
            reason: "component unsupported".to_owned(),
        };
        let transition = project_transition(&recovering, &unsupported, &condition, t);
        assert_eq!(transition.state, "recovering");
        assert!(transition.recovering_since.is_none());
        assert!(!transition.resolves_incident);

        // A fresh Known recovery after Unsupported must sustain the FULL
        // recovery duration again before it can resolve.
        let known = EvalInput::Known {
            value: 20.0,
            detail: "component ok".to_owned(),
        };
        let after_unsupported = RuleState {
            state: transition.state.clone(),
            since: transition.since.clone(),
            pending_since: transition.pending_since.clone(),
            firing_since: transition.firing_since.clone(),
            recovering_since: transition.recovering_since.clone(),
            input_kind: "unsupported".to_owned(),
            input_value: None,
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: transition.evaluation_unavailable,
            last_evaluated_at: format_rfc3339(t),
        };
        let t2 = t + time::Duration::seconds(100);
        let transition = project_transition(&after_unsupported, &known, &condition, t2);
        assert_eq!(transition.state, "recovering");
        assert!(!transition.resolves_incident);

        // Re-firing during recovery keeps the original Incident open; it
        // never opens a second one.
        let t3 = t2 + time::Duration::seconds(1);
        let firing = EvalInput::Known {
            value: 95.0,
            detail: "component error".to_owned(),
        };
        let after_known = RuleState {
            state: transition.state.clone(),
            since: transition.since.clone(),
            pending_since: transition.pending_since.clone(),
            firing_since: transition.firing_since.clone(),
            recovering_since: transition.recovering_since.clone(),
            input_kind: "known".to_owned(),
            input_value: Some(20.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: transition.evaluation_unavailable,
            last_evaluated_at: format_rfc3339(t2),
        };
        let transition = project_transition(&after_known, &firing, &condition, t3);
        assert_eq!(transition.state, "firing");
        assert!(!transition.opens_incident);
        assert!(!transition.resolves_incident);
    }

    #[tokio::test]
    async fn stale_component_observations_are_never_fresh_evidence() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let now = base_time();
        // A very old `ok` observation must NOT count as fresh recovery.
        sqlx::query(
            "INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, attempted_at, observed_at, received_at, observation_at, state_revision, value_revision) VALUES ('agent-a', 'node', 'node-a', 'node-a', 'rpc', 'ok', $1, $2, $3, $3, 1, 1)",
        )
        .bind(format_rfc3339(now - time::Duration::hours(2)))
        .bind(format_rfc3339(now - time::Duration::hours(2)))
        .bind(format_rfc3339(now - time::Duration::hours(2)))
        .execute(&pool)
        .await
        .unwrap();
        let input = {
            let mut conn = pool.acquire().await.unwrap();
            extract_input(
                &mut conn,
                "node.rpc_unreachable",
                SubjectKind::Node,
                "node-a",
                now,
                120,
            )
            .await
            .unwrap()
        };
        match input {
            EvalInput::Stale { age_secs, .. } => assert!(age_secs > 120),
            other => panic!("expected Stale input, got {other:?}"),
        }
        // A stale `error` observation likewise never fires: it is evidence
        // of the past, not of a current outage. (The single pool connection
        // must be released before the UPDATE.)
        sqlx::query(
            "UPDATE component_status SET state = 'error', error_code = 'rpc_unreachable', error_message = 'gone' WHERE node_id = 'node-a' AND component_key = 'rpc'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let input = {
            let mut conn = pool.acquire().await.unwrap();
            extract_input(
                &mut conn,
                "node.rpc_unreachable",
                SubjectKind::Node,
                "node-a",
                now,
                120,
            )
            .await
            .unwrap()
        };
        match input {
            EvalInput::Stale { .. } => {}
            other => panic!("expected Stale input, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn malformed_expected_rule_keys_fail_closed() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let now = now_utc();
        let starts = format_rfc3339(now - time::Duration::hours(1));
        let ends = format_rfc3339(now + time::Duration::hours(1));
        sqlx::query(
            "INSERT INTO maintenance_windows (window_id, scope_kind, scope_value, expected_rule_keys, reason, starts_at, ends_at, created_by, created_at) VALUES ('mnt-bad', 'node', 'node-a', 'not-json[[', 'corrupt', $1, $2, 'owner', $3)",
        )
        .bind(&starts).bind(&ends).bind(&starts)
        .execute(&pool)
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let matches = suppressions_for_subject(
            &mut conn,
            "node.rpc_unreachable",
            SubjectKind::Node,
            "node-a",
            now,
        )
        .await
        .unwrap();
        // Corrupted allowlist JSON must never degrade into "match any Rule".
        assert!(matches.is_empty());
    }

    #[test]
    fn pending_resets_on_unknown_and_requires_fresh_sustained_firing() {
        let now = base_time();
        let condition = RuleCondition::with_threshold(60, 120, 90.0);
        let pending = RuleState {
            state: "pending".to_owned(),
            since: format_rfc3339(now),
            pending_since: Some(format_rfc3339(now)),
            firing_since: None,
            recovering_since: None,
            input_kind: "known".to_owned(),
            input_value: Some(95.0),
            input_detail: None,
            evidence_json: None,
            evaluation_unavailable: false,
            last_evaluated_at: format_rfc3339(now),
        };
        let unknown = EvalInput::Unknown {
            reason: "probe failed".to_owned(),
        };
        let t = now + time::Duration::seconds(1000);
        let transition = project_transition(&pending, &unknown, &condition, t);
        assert_eq!(transition.state, "normal");
        assert!(transition.pending_since.is_none());
    }

    #[tokio::test]
    async fn evaluate_rule_opens_resolves_and_reopens_incidents_with_versions() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let t0 = base_time();
        set_rpc_state(
            &pool,
            "agent-a",
            "node-a",
            "error",
            Some(("rpc_unreachable", "connect refused")),
            t0,
        )
        .await;
        update_condition(
            &pool,
            "node.rpc_unreachable",
            RuleCondition::boolean(60, 120),
        )
        .await;

        let outcome = evaluate(
            &pool,
            "node.rpc_unreachable",
            SubjectKind::Node,
            "node-a",
            t0,
        )
        .await;
        assert_eq!(outcome.state, "pending");
        assert!(outcome.opened_incident.is_none());

        // After `for` elapsed the Incident opens with the rule version.
        let t1 = t0 + time::Duration::seconds(61);
        let outcome = evaluate(
            &pool,
            "node.rpc_unreachable",
            SubjectKind::Node,
            "node-a",
            t1,
        )
        .await;
        assert_eq!(outcome.state, "firing");
        let incident_id = outcome.opened_incident.expect("incident opens");
        let (open, total) = count_incidents(&pool, "node.rpc_unreachable", "node-a").await;
        assert_eq!((open, total), (1, 1));
        let (rule_version, evidence): (i64, String) = sqlx::query_as(
            "SELECT rule_version, opened_evidence_json FROM alert_incidents WHERE incident_id = $1",
        )
        .bind(&incident_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rule_version, 1);
        assert!(evidence.contains("connect refused"));

        // Recovery resolves the Incident; re-firing opens sequence 2. The
        // ok observation is refreshed mid-window so recovery evidence stays
        // fresh for the whole recovery duration (fresh-Known contract).
        set_rpc_state(
            &pool,
            "agent-a",
            "node-a",
            "ok",
            None,
            t1 + time::Duration::seconds(1),
        )
        .await;
        let outcome = evaluate(
            &pool,
            "node.rpc_unreachable",
            SubjectKind::Node,
            "node-a",
            t1 + time::Duration::seconds(1),
        )
        .await;
        assert_eq!(outcome.state, "recovering");
        set_rpc_state(
            &pool,
            "agent-a",
            "node-a",
            "ok",
            None,
            t1 + time::Duration::seconds(100),
        )
        .await;
        let outcome = evaluate(
            &pool,
            "node.rpc_unreachable",
            SubjectKind::Node,
            "node-a",
            t1 + time::Duration::seconds(200),
        )
        .await;
        assert_eq!(outcome.state, "normal");
        assert!(outcome.resolved_incident.is_some());
        let (open, total) = count_incidents(&pool, "node.rpc_unreachable", "node-a").await;
        assert_eq!((open, total), (0, 1));
        let resolved: Option<String> =
            sqlx::query_scalar("SELECT resolved_at FROM alert_incidents WHERE incident_id = $1")
                .bind(&incident_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(resolved.is_some());

        set_rpc_state(
            &pool,
            "agent-a",
            "node-a",
            "error",
            Some(("rpc_unreachable", "again")),
            t1 + time::Duration::seconds(300),
        )
        .await;
        let outcome = evaluate(
            &pool,
            "node.rpc_unreachable",
            SubjectKind::Node,
            "node-a",
            t1 + time::Duration::seconds(300),
        )
        .await;
        assert_eq!(outcome.state, "pending");
        let outcome = evaluate(
            &pool,
            "node.rpc_unreachable",
            SubjectKind::Node,
            "node-a",
            t1 + time::Duration::seconds(400),
        )
        .await;
        assert_eq!(outcome.state, "firing");
        let (open, total) = count_incidents(&pool, "node.rpc_unreachable", "node-a").await;
        assert_eq!((open, total), (1, 2));
        let seq: i64 = sqlx::query_scalar(
            "SELECT sequence FROM alert_incidents WHERE state = 'open' AND rule_key = 'node.rpc_unreachable' AND subject_key = 'node-a'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(seq, 2);
    }

    #[tokio::test]
    async fn disabled_rule_keeps_history_and_skips_evaluation() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        set_rpc_state(
            &pool,
            "agent-a",
            "node-a",
            "error",
            Some(("rpc_unreachable", "down")),
            base_time(),
        )
        .await;
        update_condition(
            &pool,
            "node.rpc_unreachable",
            RuleCondition::boolean(1, 120),
        )
        .await;

        let t0 = base_time();
        evaluate(
            &pool,
            "node.rpc_unreachable",
            SubjectKind::Node,
            "node-a",
            t0,
        )
        .await;
        evaluate(
            &pool,
            "node.rpc_unreachable",
            SubjectKind::Node,
            "node-a",
            t0 + time::Duration::seconds(10),
        )
        .await;
        let (open, total) = count_incidents(&pool, "node.rpc_unreachable", "node-a").await;
        assert_eq!((open, total), (1, 1));

        sqlx::query("UPDATE alert_rules SET enabled = 0 WHERE rule_key = 'node.rpc_unreachable'")
            .execute(&pool)
            .await
            .unwrap();
        let outcome = evaluate(
            &pool,
            "node.rpc_unreachable",
            SubjectKind::Node,
            "node-a",
            t0 + time::Duration::hours(1),
        )
        .await;
        assert!(!outcome.changed);
        // Incident history survives disabling.
        let (open, total) = count_incidents(&pool, "node.rpc_unreachable", "node-a").await;
        assert_eq!((open, total), (1, 1));
        let state: String = sqlx::query_scalar(
            "SELECT state FROM alert_rule_state WHERE rule_key = 'node.rpc_unreachable' AND subject_key = 'node-a'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(state, "firing");
    }

    #[tokio::test]
    async fn node_override_wins_over_network_override_and_global() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let now = format_rfc3339(base_time());
        sqlx::query("INSERT INTO alert_rule_overrides (rule_key, scope_kind, scope_value, enabled, severity, condition_json, created_at, updated_at) VALUES ('host.memory_pressure', 'network', 'mainnet', NULL, NULL, $1, $2, $3)")
            .bind(serde_json::to_string(&RuleCondition::with_threshold(60, 120, 95.0)).unwrap())
            .bind(&now)
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap();
        // The override exists for a network rule but host.memory_pressure is
        // a Host rule: network overrides must not leak into Host subjects.
        let eff = effective(&pool, "host.memory_pressure", SubjectKind::Host, "agent-a").await;
        assert_eq!(eff.condition.threshold, Some(90.0));

        // Node rule with network override then a stricter node override.
        sqlx::query("INSERT INTO alert_rule_overrides (rule_key, scope_kind, scope_value, severity, condition_json, created_at, updated_at) VALUES ('node.rpc_unreachable', 'network', 'mainnet', NULL, $1, $2, $3)")
            .bind(serde_json::to_string(&RuleCondition::boolean(10, 20)).unwrap())
            .bind(&now)
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap();
        let eff = effective(&pool, "node.rpc_unreachable", SubjectKind::Node, "node-a").await;
        assert_eq!(eff.condition.for_secs, 10);

        sqlx::query("INSERT INTO alert_rule_overrides (rule_key, scope_kind, scope_value, enabled, condition_json, created_at, updated_at) VALUES ('node.rpc_unreachable', 'node', 'node-a', 0, NULL, $1, $2)")
            .bind(&now)
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap();
        let eff = effective(&pool, "node.rpc_unreachable", SubjectKind::Node, "node-a").await;
        assert!(!eff.enabled);
        assert_eq!(eff.condition.for_secs, 10); // node override inherits network params
    }

    #[tokio::test]
    async fn agent_and_host_facts_are_honest() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let now = base_time();

        // Never-reported Agent is Unknown, never firing.
        let input = extract(&pool, "agent.offline", SubjectKind::Agent, "agent-a", now).await;
        assert_eq!(input.kind_str(), "unknown");

        // A report older than the offline threshold fires; a fresh one does not.
        sqlx::query("INSERT INTO agent_report_receipts (report_id, agent_id, agent_epoch, boot_id, report_sequence, report_body_sha256, disposition, receipt_body, received_at) VALUES ('r1', 'agent-a', 1, 'boot-a', 1, 'hash', 'accepted', $1, $2)")
            .bind(vec![0u8])
            .bind(format_rfc3339(now - time::Duration::hours(2)))
            .execute(&pool)
            .await
            .unwrap();
        let input = extract(&pool, "agent.offline", SubjectKind::Agent, "agent-a", now).await;
        assert_eq!(input.kind_str(), "known");
        assert!(input.fires(120.0));

        sqlx::query("INSERT INTO agent_report_receipts (report_id, agent_id, agent_epoch, boot_id, report_sequence, report_body_sha256, disposition, receipt_body, received_at) VALUES ('r2', 'agent-a', 1, 'boot-a', 2, 'hash2', 'accepted', $1, $2)")
            .bind(vec![0u8])
            .bind(format_rfc3339(now - time::Duration::seconds(5)))
            .execute(&pool)
            .await
            .unwrap();
        let input = extract(&pool, "agent.offline", SubjectKind::Agent, "agent-a", now).await;
        assert!(!input.fires(120.0));

        // Host memory pressure maps the worst observed usage.
        sqlx::query("INSERT INTO current_host_observations (agent_id, memory_used_bytes, memory_total_bytes, updated_at) VALUES ('agent-a', 950, 1000, $1)")
            .bind(format_rfc3339(now))
            .execute(&pool)
            .await
            .unwrap();
        let input = extract(
            &pool,
            "host.memory_pressure",
            SubjectKind::Host,
            "agent-a",
            now,
        )
        .await;
        assert_eq!(input.value(), Some(95.0));
        assert!(input.fires(90.0));

        // No mounts -> Unknown, never a fabricated healthy zero.
        let input = extract(
            &pool,
            "host.disk_pressure",
            SubjectKind::Host,
            "agent-a",
            now,
        )
        .await;
        assert_eq!(input.kind_str(), "unknown");
    }

    #[tokio::test]
    async fn host_disk_pressure_ignores_zero_capacity_mounts() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let now = base_time();
        let now_text = format_rfc3339(now);

        sqlx::query("INSERT INTO current_host_disk_mounts (agent_id, mount_path, total_bytes, used_bytes, updated_at) VALUES ('agent-a', '/sys/fs/fuse/connections', 0, 0, $1)")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        let input = extract(
            &pool,
            "host.disk_pressure",
            SubjectKind::Host,
            "agent-a",
            now,
        )
        .await;
        assert_eq!(input.kind_str(), "unknown");

        sqlx::query("INSERT INTO current_host_disk_mounts (agent_id, mount_path, total_bytes, used_bytes, updated_at) VALUES ('agent-a', '/var/lib/platon', 1000, 920, $1)")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        let input = extract(
            &pool,
            "host.disk_pressure",
            SubjectKind::Host,
            "agent-a",
            now,
        )
        .await;
        assert_eq!(input.kind_str(), "known");
        assert_eq!(input.value(), Some(92.0));
        assert!(input.fires(90.0));
    }

    #[tokio::test]
    async fn block_and_sync_rules_use_observed_network_reference() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let now = base_time();
        let now_text = format_rfc3339(now);
        sqlx::query("INSERT INTO block_history_state (node_id, updated_at, current_head) VALUES ('node-a', $1, 100)")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        // Without a reference head the input is Unknown (never fires).
        let input = extract(
            &pool,
            "node.block_stalled",
            SubjectKind::Node,
            "node-a",
            now,
        )
        .await;
        assert_eq!(input.kind_str(), "unknown");

        sqlx::query("INSERT INTO network_reference_heads (network_key, block_number, observed_at, confidence) VALUES ('mainnet', 500, $1, 'high')")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        let input = extract(
            &pool,
            "node.block_stalled",
            SubjectKind::Node,
            "node-a",
            now,
        )
        .await;
        assert_eq!(input.value(), Some(400.0));
        assert!(input.fires(10.0));

        // Sync lag: syncing=1 fires; syncing=0 with a small gap does not.
        sqlx::query("INSERT INTO current_node_chain_observations (node_id, syncing, current_block, highest_block, updated_at) VALUES ('node-a', 1, 100, 500, $1)")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, attempted_at, observed_at, received_at, observation_at, state_revision, value_revision) VALUES ('agent-a', 'node', 'node-a', 'node-a', 'sync', 'ok', $1, $2, $3, $3, 1, 1)")
            .bind(&now_text).bind(&now_text).bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        let input = extract(&pool, "node.sync_lag", SubjectKind::Node, "node-a", now).await;
        assert!(input.fires(10.0));
    }

    #[tokio::test]
    async fn lag_rules_are_only_as_trustworthy_as_the_nodes_currency() {
        // Head lag is a comparison against another Node's reference head, so a
        // Node the Public view already calls Stale has no business producing a
        // lag figure at all: one stale observation is enough to disqualify it,
        // and the same window judges both the view and the alert (ADR 0014).
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let now = base_time();
        let now_text = format_rfc3339(now);
        let two_hours_ago = format_rfc3339(now - time::Duration::hours(2));
        sqlx::query("INSERT INTO block_history_state (node_id, updated_at, current_head) VALUES ('node-a', $1, 100)")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO network_reference_heads (network_key, block_number, observed_at, confidence) VALUES ('mainnet', 500, $1, 'high')")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO current_node_chain_observations (node_id, syncing, current_block, highest_block, updated_at) VALUES ('node-a', 0, 100, 500, $1)")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, attempted_at, observed_at, observation_at, received_at, state_revision, value_revision) VALUES ('agent-a', 'node', 'node-a', 'node-a', 'sync', 'ok', $1, $2, $3, $4, 1, 1)")
            .bind(&now_text).bind(&now_text).bind(&now_text).bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        // Sync and the head are current, RPC is two hours old on the Server
        // clock while its Report still arrived just now.
        sqlx::query("INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, attempted_at, observed_at, observation_at, received_at, state_revision, value_revision) VALUES ('agent-a', 'node', 'node-a', 'node-a', 'rpc', 'ok', $1, $2, $3, $4, 1, 1)")
            .bind(&two_hours_ago).bind(&two_hours_ago).bind(&two_hours_ago).bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        for rule in ["node.block_stalled", "node.sync_lag"] {
            let input = extract(&pool, rule, SubjectKind::Node, "node-a", now).await;
            assert_eq!(
                input.kind_str(),
                "stale",
                "{rule} must not report a lag for a Node whose RPC observation is stale"
            );
        }

        // The same fixture with every observation current is a known lag again.
        sqlx::query("UPDATE component_status SET observed_at=$1, observation_at=$1 WHERE node_id='node-a' AND component_key='rpc'")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        let input = extract(
            &pool,
            "node.block_stalled",
            SubjectKind::Node,
            "node-a",
            now,
        )
        .await;
        assert_eq!(input.value(), Some(400.0));
        let input = extract(&pool, "node.sync_lag", SubjectKind::Node, "node-a", now).await;
        assert_eq!(input.value(), Some(400.0));
    }

    #[tokio::test]
    async fn only_stale_node_currency_withholds_a_lag_figure() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let now = base_time();
        let now_text = format_rfc3339(now);
        sqlx::query("INSERT INTO block_history_state (node_id, updated_at, current_head) VALUES ('node-a', $1, 100)")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO network_reference_heads (network_key, block_number, observed_at, confidence) VALUES ('mainnet', 500, $1, 'high')")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO current_node_chain_observations (node_id, syncing, current_block, highest_block, updated_at) VALUES ('node-a', 0, 100, 500, $1)")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        for component in ["rpc", "sync"] {
            sqlx::query("INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, attempted_at, observed_at, observation_at, received_at, state_revision, value_revision) VALUES ('agent-a', 'node', 'node-a', 'node-a', $1, 'ok', $2, $2, $2, $2, 1, 1)")
                .bind(component)
                .bind(&now_text)
                .execute(&pool)
                .await
                .unwrap();
        }
        // Consensus has a row but was never observed: the Node is Never
        // Observed, which does not withhold the lag figure.
        sqlx::query("INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, state_revision, value_revision) VALUES ('agent-a', 'node', 'node-a', 'node-a', 'consensus', 'starting', 1, 0)")
            .execute(&pool)
            .await
            .unwrap();
        for rule in ["node.block_stalled", "node.sync_lag"] {
            let input = extract(&pool, rule, SubjectKind::Node, "node-a", now).await;
            assert_eq!(
                input.value(),
                Some(400.0),
                "{rule} with Never Observed consensus"
            );
        }

        // Consensus observed just outside the window makes the Node Stale.
        let just_stale = format_rfc3339(
            now - time::Duration::seconds(crate::observation_time::FRESHNESS_LIMIT_SECONDS + 1),
        );
        sqlx::query("UPDATE component_status SET state='ok', received_at=$1, observation_at=$1 WHERE node_id='node-a' AND component_key='consensus'")
            .bind(&just_stale)
            .execute(&pool)
            .await
            .unwrap();
        for rule in ["node.block_stalled", "node.sync_lag"] {
            let input = extract(&pool, rule, SubjectKind::Node, "node-a", now).await;
            assert_eq!(input.kind_str(), "stale", "{rule} with Stale consensus");
            let EvalInput::Stale {
                detail, age_secs, ..
            } = input
            else {
                unreachable!("asserted stale above");
            };
            assert_eq!(detail, "consensus observation is 121s old");
            assert_eq!(age_secs, 121);
        }
    }

    #[tokio::test]
    async fn identity_mismatch_fires_only_on_complete_contradiction() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let now = base_time();
        let now_text = format_rfc3339(now);

        // Partial observation stays unknown.
        sqlx::query("INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, attempted_at, observed_at, received_at, observation_at, state_revision, value_revision) VALUES ('agent-a', 'node', 'node-a', 'node-a', 'network_identity', 'ok', $1, $1, $1, $1, 1, 1)")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO current_node_chain_observations (node_id, network_genesis_hash, updated_at) VALUES ('node-a', '0xgenesis', $1)")
            .bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        let input = extract(
            &pool,
            "node.network_identity_mismatch",
            SubjectKind::Node,
            "node-a",
            now,
        )
        .await;
        assert_eq!(input.kind_str(), "unknown");

        // Complete mismatch fires with the contradicting fields named.
        sqlx::query("UPDATE current_node_chain_observations SET network_chain_id = 999, network_p2p_network_id = 2, network_address_hrp = 'lat' WHERE node_id = 'node-a'")
            .execute(&pool)
            .await
            .unwrap();
        let input = extract(
            &pool,
            "node.network_identity_mismatch",
            SubjectKind::Node,
            "node-a",
            now,
        )
        .await;
        assert!(input.fires(0.5));
        assert!(input.detail().contains("chain id"));

        // Complete match is known-not-firing.
        sqlx::query("UPDATE current_node_chain_observations SET network_chain_id = 210425, network_p2p_network_id = 1 WHERE node_id = 'node-a'")
            .execute(&pool)
            .await
            .unwrap();
        let input = extract(
            &pool,
            "node.network_identity_mismatch",
            SubjectKind::Node,
            "node-a",
            now,
        )
        .await;
        assert!(!input.fires(0.5));
    }

    #[tokio::test]
    async fn suppressions_are_scoped_overlapping_and_typed() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let now = base_time();
        let now_text = format_rfc3339(now);
        let later = format_rfc3339(now + time::Duration::hours(2));
        sqlx::query("INSERT INTO silences (silence_id, matcher_kind, matcher_value, reason, starts_at, ends_at, created_by, created_at) VALUES ('sil-all', 'all', NULL, 'quiet', $1, $2, 'owner', $3)")
            .bind(&now_text).bind(&later).bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO silences (silence_id, matcher_kind, matcher_value, reason, starts_at, ends_at, created_by, created_at) VALUES ('sil-other-node', 'node', 'node-b', 'other', $1, $2, 'owner', $3)")
            .bind(&now_text).bind(&later).bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO maintenance_windows (window_id, scope_kind, scope_value, expected_rule_keys, reason, starts_at, ends_at, created_by, created_at) VALUES ('mnt-node-a', 'node', 'node-a', '[\"node.rpc_unreachable\"]', 'planned', $1, $2, 'owner', $3)")
            .bind(&now_text).bind(&later).bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        // Maintenance window for a different rule must not match.
        sqlx::query("INSERT INTO maintenance_windows (window_id, scope_kind, scope_value, expected_rule_keys, reason, starts_at, ends_at, created_by, created_at) VALUES ('mnt-other-rule', 'node', 'node-a', '[\"node.consensus_stalled\"]', 'other', $1, $2, 'owner', $3)")
            .bind(&now_text).bind(&later).bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        let matches = suppressions(
            &pool,
            "node.rpc_unreachable",
            SubjectKind::Node,
            "node-a",
            now,
        )
        .await;
        // sil-all (silence) + mnt-node-a (maintenance) match; the other-node
        // silence and the other-rule window do not.
        let kinds: Vec<(&str, bool)> = matches.iter().map(|m| (m.kind, m.marks_incident)).collect();
        assert!(kinds.contains(&("silence", false)));
        assert!(kinds.contains(&("maintenance", true)));
        assert_eq!(matches.len(), 2);

        // Agent-subject suppression: an agent-scoped maintenance window and
        // an agent silence match Host subjects by their Agent.
        sqlx::query("INSERT INTO silences (silence_id, matcher_kind, matcher_value, reason, starts_at, ends_at, created_by, created_at) VALUES ('sil-agent', 'agent', 'agent-a', 'agent quiet', $1, $2, 'owner', $3)")
            .bind(&now_text).bind(&later).bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO maintenance_windows (window_id, scope_kind, scope_value, expected_rule_keys, reason, starts_at, ends_at, created_by, created_at) VALUES ('mnt-agent', 'agent', 'agent-a', '[]', 'agent mnt', $1, $2, 'owner', $3)")
            .bind(&now_text).bind(&later).bind(&now_text)
            .execute(&pool)
            .await
            .unwrap();
        let matches = suppressions(
            &pool,
            "host.memory_pressure",
            SubjectKind::Host,
            "agent-a",
            now,
        )
        .await;
        assert_eq!(matches.len(), 3); // sil-all + sil-agent + mnt-agent

        // Expired and cancelled policies never match: the window ends in
        // the past, so it is no longer active.
        let past_start = format_rfc3339(now - time::Duration::hours(4));
        let past_end = format_rfc3339(now - time::Duration::hours(1));
        sqlx::query(
            "UPDATE silences SET starts_at = $1, ends_at = $2 WHERE silence_id = 'sil-agent'",
        )
        .bind(&past_start)
        .bind(&past_end)
        .execute(&pool)
        .await
        .unwrap();
        let matches = suppressions(
            &pool,
            "host.memory_pressure",
            SubjectKind::Host,
            "agent-a",
            now,
        )
        .await;
        // sil-all and mnt-agent remain; the expired sil-agent no longer matches.
        assert_eq!(matches.len(), 2);
    }

    #[tokio::test]
    async fn evaluate_report_covers_agent_host_and_node_subjects() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        set_rpc_state(
            &pool,
            "agent-a",
            "node-a",
            "error",
            Some(("rpc_unreachable", "down")),
            base_time(),
        )
        .await;
        update_condition(
            &pool,
            "node.rpc_unreachable",
            RuleCondition::boolean(1, 120),
        )
        .await;
        sqlx::query("INSERT INTO current_host_observations (agent_id, memory_used_bytes, memory_total_bytes, updated_at) VALUES ('agent-a', 980, 1000, '2026-03-01T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        update_condition(
            &pool,
            "host.memory_pressure",
            RuleCondition::with_threshold(1, 120, 90.0),
        )
        .await;

        let t0 = base_time();
        let changes = report_eval(&pool, "agent-a", &["node-a".to_owned()], t0).await;
        assert!(changes > 0);
        let changes = report_eval(
            &pool,
            "agent-a",
            &["node-a".to_owned()],
            t0 + time::Duration::seconds(5),
        )
        .await;
        assert!(changes > 0);

        let rpc_open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM alert_incidents WHERE rule_key = 'node.rpc_unreachable' AND state = 'open'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rpc_open, 1);
        let memory_open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM alert_incidents WHERE rule_key = 'host.memory_pressure' AND state = 'open'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(memory_open, 1);
    }

    #[tokio::test]
    async fn sweep_waits_for_subject_fences_and_does_not_resurrect_purged_node() {
        let dir = tempfile::tempdir().unwrap();
        let database = crate::test_support::test_database_in(dir.path()).await;
        let pepper_path = dir.path().join("pepper");
        crate::secrets::create_pepper_file(&pepper_path).unwrap();
        let auth = crate::auth::AuthConfig::development(
            crate::secrets::load_pepper_file(&pepper_path).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        );
        let state = crate::http::AppState::new(database, None, auth);
        let pool = state.db().pool();

        seed_subject(pool, "agent-a", "node-a").await;
        set_rpc_state(
            pool,
            "agent-a",
            "node-a",
            "error",
            Some(("rpc_unreachable", "down")),
            now_utc(),
        )
        .await;

        let node_fence = state.write_fences().nodes.hold("node-a").await;
        let mut sweep_handle = tokio::spawn({
            let state = state.clone();
            async move { sweep(&state).await }
        });

        let early =
            tokio::time::timeout(std::time::Duration::from_millis(80), &mut sweep_handle).await;
        assert!(
            early.is_err(),
            "alerts::sweep must wait for the Node write fence instead of racing Node purge"
        );

        crate::node_purge::execute(pool, "node-a", "owner")
            .await
            .unwrap()
            .expect("node-a purged");
        drop(node_fence);

        let sweep_result = tokio::time::timeout(std::time::Duration::from_secs(5), sweep_handle)
            .await
            .expect("alerts::sweep finishes after Node fence is released")
            .unwrap();
        assert!(
            sweep_result.is_ok(),
            "alerts::sweep failed: {sweep_result:?}"
        );

        let state_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM alert_rule_state WHERE subject_kind = 'node' AND subject_key = 'node-a'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(
            state_rows, 0,
            "purged Node must not have alert_rule_state recreated by sweep"
        );
    }

    #[tokio::test]
    async fn identity_mismatch_honors_component_status_and_freshness() {
        let (_dir, pool) = test_pool().await;
        seed_subject(&pool, "agent-a", "node-a").await;
        let now = base_time();
        let now_text = format_rfc3339(now);

        // Complete mismatch in current_node_chain_observations without a
        // network_identity component_status row must stay unknown.
        sqlx::query(
            "INSERT INTO current_node_chain_observations (node_id, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp, updated_at) VALUES ('node-a', '0xgenesis', 999, 2, 'lat', $1)",
        )
        .bind(&now_text)
        .execute(&pool)
        .await
        .unwrap();

        let input = extract(
            &pool,
            "node.network_identity_mismatch",
            SubjectKind::Node,
            "node-a",
            now,
        )
        .await;
        assert_eq!(input.kind_str(), "unknown");
        assert!(!input.fires(0.5));

        // Seed component_status row and check non-ok states do not fire on retained tuple.
        for (state, value_rev, expected_kind) in [
            ("error", 1_i64, "unknown"),
            ("starting", 1_i64, "unknown"),
            ("disabled", 1_i64, "unsupported"),
            ("unsupported", 1_i64, "unsupported"),
            ("ok", 0_i64, "unknown"),
        ] {
            sqlx::query(
                "INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, attempted_at, observed_at, received_at, observation_at, state_revision, value_revision) VALUES ('agent-a', 'node', 'node-a', 'node-a', 'network_identity', $1, $2, $2, $2, $2, 1, $3) ON CONFLICT(agent_id, scope, scope_key, component_key) DO UPDATE SET state = excluded.state, observation_at = excluded.observation_at, value_revision = excluded.value_revision",
            )
            .bind(state)
            .bind(&now_text)
            .bind(value_rev)
            .execute(&pool)
            .await
            .unwrap();

            let input = extract(
                &pool,
                "node.network_identity_mismatch",
                SubjectKind::Node,
                "node-a",
                now,
            )
            .await;
            assert_eq!(
                input.kind_str(),
                expected_kind,
                "state={state} value_rev={value_rev}"
            );
            assert!(!input.fires(0.5));
        }

        // Freshness boundary: at 120s (freshness bound) it fires; at 121s it is stale.
        let at_bound = format_rfc3339(now - time::Duration::seconds(120));
        sqlx::query(
            "UPDATE component_status SET state = 'ok', value_revision = 1, observation_at = $1 WHERE node_id = 'node-a' AND component_key = 'network_identity'",
        )
        .bind(&at_bound)
        .execute(&pool)
        .await
        .unwrap();
        let input = extract(
            &pool,
            "node.network_identity_mismatch",
            SubjectKind::Node,
            "node-a",
            now,
        )
        .await;
        assert_eq!(input.kind_str(), "known");
        assert!(input.fires(0.5));

        let past_bound = format_rfc3339(now - time::Duration::seconds(121));
        sqlx::query(
            "UPDATE component_status SET observation_at = $1 WHERE node_id = 'node-a' AND component_key = 'network_identity'",
        )
        .bind(&past_bound)
        .execute(&pool)
        .await
        .unwrap();
        let input = extract(
            &pool,
            "node.network_identity_mismatch",
            SubjectKind::Node,
            "node-a",
            now,
        )
        .await;
        assert_eq!(input.kind_str(), "stale");
        assert!(!input.fires(0.5));
    }

    #[tokio::test]
    async fn evaluate_report_matches_evaluate_rule_with_overrides_disabled_recovery_and_stale_currency()
     {
        let (_dir_a, db_a) = crate::test_support::test_database().await;
        let (_dir_b, db_b) = crate::test_support::test_database().await;
        let now = OffsetDateTime::from_unix_timestamp(1_767_225_600).unwrap();
        let fresh = format_rfc3339(now - time::Duration::seconds(5));
        let stale = format_rfc3339(now - time::Duration::seconds(300));
        let channels = crate::config::NotificationChannels::default();

        for pool in [db_a.pool(), db_b.pool()] {
            seed_subject(pool, "agent-1", "node-a").await;
            set_rpc_state(
                pool,
                "agent-1",
                "node-a",
                "error",
                Some(("rpc_err", "down")),
                now - time::Duration::seconds(5),
            )
            .await;
            sqlx::query("INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, attempted_at, observed_at, received_at, value_received_at, observation_at, value_observation_at, state_revision, value_revision) VALUES ('agent-1', 'node', 'node-a', 'node-a', 'sync', 'ok', $1, $1, $1, $1, $1, $1, 1, 1)")
                .bind(&fresh)
                .execute(pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, attempted_at, observed_at, received_at, value_received_at, observation_at, value_observation_at, state_revision, value_revision) VALUES ('agent-1', 'node', 'node-a', 'node-a', 'consensus', 'ok', $1, $1, $1, $1, $1, $1, 1, 1)")
                .bind(&stale)
                .execute(pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO current_node_chain_observations (node_id, syncing, current_block, highest_block, updated_at) VALUES ('node-a', 1, 100, 500, $1)")
                .bind(&fresh)
                .execute(pool)
                .await
                .unwrap();
            // Network override enables custom severity on rpc_unreachable; node override disables process_not_running while recovering.
            sqlx::query("INSERT INTO alert_rule_overrides (rule_key, scope_kind, scope_value, enabled, severity, condition_json, created_at, updated_at) VALUES ('node.rpc_unreachable', 'network', 'mainnet', 1, 'critical', NULL, $1, $1)")
                .bind(&fresh)
                .execute(pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO alert_rule_overrides (rule_key, scope_kind, scope_value, enabled, severity, condition_json, created_at, updated_at) VALUES ('node.process_not_running', 'node', 'node-a', 0, NULL, NULL, $1, $1)")
                .bind(&fresh)
                .execute(pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO alert_rule_state (rule_key, subject_kind, subject_key, state, since, recovering_since, input_kind, evaluation_unavailable, last_evaluated_at) VALUES ('node.process_not_running', 'node', 'node-a', 'recovering', $1, $1, 'known', 0, $1)")
                .bind(&fresh)
                .execute(pool)
                .await
                .unwrap();
        }

        let nodes = vec!["node-a".to_owned()];
        // Reference: single-rule evaluate_rule for every rule/subject.
        let mut tx_a = crate::database::begin(db_a.pool()).await.unwrap();
        for rule in CATALOG {
            match rule.subject_kind {
                SubjectKind::Agent | SubjectKind::Host => {
                    evaluate_rule(&mut tx_a, rule.key, rule.subject_kind, "agent-1", now)
                        .await
                        .unwrap();
                }
                SubjectKind::Node => {
                    evaluate_rule(&mut tx_a, rule.key, SubjectKind::Node, "node-a", now)
                        .await
                        .unwrap();
                }
                _ => {}
            }
        }
        tx_a.commit().await.unwrap();

        // Batched evaluate_report.
        let mut tx_b = crate::database::begin(db_b.pool()).await.unwrap();
        evaluate_report(&mut tx_b, "agent-1", &nodes, &channels, now)
            .await
            .unwrap();
        tx_b.commit().await.unwrap();

        let query = "SELECT rule_key, subject_key, state, input_kind, evaluation_unavailable, recovering_since FROM alert_rule_state ORDER BY 1,2";
        let rows_a: Vec<(String, String, String, String, i64, Option<String>)> =
            sqlx::query_as(query).fetch_all(db_a.pool()).await.unwrap();
        let rows_b: Vec<(String, String, String, String, i64, Option<String>)> =
            sqlx::query_as(query).fetch_all(db_b.pool()).await.unwrap();
        assert_eq!(rows_a, rows_b);
        assert!(
            rows_b
                .iter()
                .any(|(rk, _, _, kind, _, _)| rk == "node.sync_lag" && kind == "stale"),
            "stale consensus must withhold sync_lag"
        );
        assert!(
            rows_b.iter().any(
                |(rk, _, _, _, unavail, rec)| rk == "node.process_not_running"
                    && *unavail == 1
                    && rec.is_none()
            ),
            "disabled node override must invalidate recovering window"
        );
    }

    #[test]
    fn evidence_json_matches_serde_value_layout() {
        let now = parse_rfc3339("2026-08-12T09:00:00Z").unwrap();
        let now_text = format_rfc3339(now);
        let effective = EffectiveRule {
            rule_key: "node.sync_lag".to_owned(),
            enabled: true,
            severity: "warning".to_owned(),
            condition: RuleCondition::with_threshold(60, 120, 10.0),
            version: 1,
        };
        let transition = Transition {
            state: "pending".to_owned(),
            since: now_text.clone(),
            pending_since: Some(now_text.clone()),
            firing_since: None,
            recovering_since: None,
            evaluation_unavailable: false,
            opens_incident: false,
            resolves_incident: false,
            note: "entered pending".to_owned(),
        };
        for input in [
            EvalInput::Known {
                value: 15.5,
                detail: "lag 15.5 blocks".to_owned(),
            },
            EvalInput::Unknown {
                reason: "never observed".to_owned(),
            },
            EvalInput::Stale {
                value: 0.0,
                age_secs: 300,
                detail: "sync observation is 300s old".to_owned(),
            },
        ] {
            let expected = serde_json::json!({
                "input_kind": input.kind_str(),
                "input_value": input.value(),
                "input_detail": input.detail(),
                "firing": input.fires(effective.condition.effective_threshold()),
                "threshold": effective.condition.effective_threshold(),
                "rule_severity": effective.severity,
                "state": transition.state,
                "note": transition.note,
                "evaluated_at": &now_text,
            })
            .to_string();
            assert_eq!(
                evidence_json_at(&input, &effective, &transition, &now_text),
                expected
            );
        }
    }
}
