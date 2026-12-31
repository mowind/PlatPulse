//! Current projections written from an accepted Report: component state, the
//! Node and Host current rows, and metric samples.

use sqlx::{Any, Transaction};

use platpulse_core::component::{ComponentKey, ComponentObservation, ComponentStatus};
use platpulse_core::observation::PeerDirection;
use platpulse_core::{AgentReport, ReportInventory, Rfc3339};

use super::*;

/// A polled Chain Head can trail the subscribed Block History by the blocks
/// that arrived between polls, so one below-high-water sample is observational
/// skew rather than a resync. A below-high-water episode must persist for this
/// long before the resync projection treats it as real; a genuine replay lasts
/// far longer, while skew clears on the next report.
const RESYNC_TRANSITION_GRACE_SECONDS: i64 = 30;

fn status_name(status: ComponentStatus) -> &'static str {
    match status {
        ComponentStatus::Starting => "starting",
        ComponentStatus::Ok => "ok",
        ComponentStatus::Error => "error",
        ComponentStatus::Disabled => "disabled",
        ComponentStatus::Unsupported => "unsupported",
    }
}

/// Return the persisted component key used by the Server projections.
///
/// Most legacy keys predate the wire enum's snake_case names. Network identity
/// is read by the Admin projection under its stable network_identity key, so
/// ingestion must use that same key rather than the Rust debug spelling.
pub(crate) const fn component_storage_key(key: ComponentKey) -> &'static str {
    match key {
        ComponentKey::CpuPercent => "cpupercent",
        ComponentKey::Memory => "memory",
        ComponentKey::Load => "load",
        ComponentKey::Disk => "disk",
        ComponentKey::NetworkThroughput => "networkthroughput",
        ComponentKey::ClockSkew => "clockskew",
        ComponentKey::Spool => "spool",
        ComponentKey::Process => "process",
        ComponentKey::DataDirectorySizeBytes => "datadirectorysizebytes",
        ComponentKey::DataDirectoryCapacityBytes => "datadirectorycapacitybytes",
        ComponentKey::Rpc => "rpc",
        ComponentKey::Sync => "sync",
        ComponentKey::Consensus => "consensus",
        ComponentKey::NetworkIdentity => "network_identity",
        ComponentKey::StaticMetadata => "staticmetadata",
        ComponentKey::Peers => "peers",
    }
}

struct ComponentStatusRow<'a> {
    agent_id: &'a str,
    scope: &'static str,
    scope_key: String,
    node_id: Option<String>,
    component_key: &'static str,
    state: &'static str,
    attempted_at: Option<String>,
    observed_at: Option<String>,
    received_at: &'a str,
    value_received_at: Option<&'a str>,
    observation_at: String,
    value_observation_at: Option<String>,
    state_revision: i64,
    value_revision: i64,
    error_code: Option<String>,
    error_message: Option<String>,
}

struct ComponentStatusBatch<'a> {
    rows: Vec<ComponentStatusRow<'a>>,
}

impl<'a> ComponentStatusBatch<'a> {
    fn new() -> Self {
        Self { rows: Vec::new() }
    }

    #[allow(clippy::too_many_arguments)]
    fn push<T: serde::Serialize>(
        &mut self,
        agent_id: &'a str,
        scope: &'static str,
        scope_key: &str,
        node_id: Option<&str>,
        key: ComponentKey,
        component: &ComponentObservation<T>,
        stamp: ReportStamp<'a>,
    ) {
        let received_at = stamp.received_at();
        let error_code = component.error.as_ref().map(|e| e.code.clone());
        let error_message = component
            .error
            .as_ref()
            .map(|error| crate::redaction::redact_sensitive(&error.message));
        let has_value = component.status == ComponentStatus::Ok && component.latest.is_some();
        let value_received_at = has_value.then_some(received_at);
        let observation_at =
            stamp.observed_at(component.attempted_at.or(component.latest_observed_at));
        let value_observation_at = has_value
            .then(|| stamp.observed_at(component.latest_observed_at.or(component.attempted_at)));
        self.rows.push(ComponentStatusRow {
            agent_id,
            scope,
            scope_key: scope_key.to_owned(),
            node_id: node_id.map(str::to_owned),
            component_key: component_storage_key(key),
            state: status_name(component.status),
            attempted_at: component.attempted_at.map(|v| v.to_string()),
            observed_at: component.latest_observed_at.map(|v| v.to_string()),
            received_at,
            value_received_at,
            observation_at,
            value_observation_at,
            state_revision: component.state_revision as i64,
            value_revision: component.value_revision as i64,
            error_code,
            error_message,
        });
    }

    async fn flush(&self, tx: &mut Transaction<'_, Any>) -> Result<(), sqlx::Error> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let mut dedup: std::collections::BTreeMap<(&str, &str, &str, &str), usize> =
            std::collections::BTreeMap::new();
        for (idx, row) in self.rows.iter().enumerate() {
            dedup.insert(
                (
                    row.agent_id,
                    row.scope,
                    row.scope_key.as_str(),
                    row.component_key,
                ),
                idx,
            );
        }
        let ordered: Vec<&ComponentStatusRow<'a>> =
            dedup.into_values().map(|idx| &self.rows[idx]).collect();
        for chunk in ordered.chunks(40) {
            let values = crate::database::row_placeholders(16, chunk.len());
            let sql = crate::database::bind_placeholders_owned(
                tx,
                format!(
                    "INSERT INTO component_status (agent_id, scope, scope_key, node_id, component_key, state, attempted_at, observed_at, received_at, value_received_at, observation_at, value_observation_at, state_revision, value_revision, error_code, error_message) VALUES {values} ON CONFLICT(agent_id, scope, scope_key, component_key) DO UPDATE SET state=excluded.state, attempted_at=excluded.attempted_at, observed_at=COALESCE(excluded.observed_at, component_status.observed_at), received_at=excluded.received_at, value_received_at=COALESCE(excluded.value_received_at, component_status.value_received_at), observation_at=excluded.observation_at, value_observation_at=COALESCE(excluded.value_observation_at, component_status.value_observation_at), state_revision=excluded.state_revision, value_revision=CASE WHEN excluded.value_revision > 0 THEN excluded.value_revision ELSE component_status.value_revision END, error_code=excluded.error_code, error_message=excluded.error_message"
                ),
            );
            let mut query = sqlx::query(&sql);
            for row in chunk {
                query = query
                    .bind(row.agent_id)
                    .bind(row.scope)
                    .bind(&row.scope_key)
                    .bind(row.node_id.as_deref())
                    .bind(row.component_key)
                    .bind(row.state)
                    .bind(row.attempted_at.as_deref())
                    .bind(row.observed_at.as_deref())
                    .bind(row.received_at)
                    .bind(row.value_received_at)
                    .bind(&row.observation_at)
                    .bind(row.value_observation_at.as_deref())
                    .bind(row.state_revision)
                    .bind(row.value_revision)
                    .bind(row.error_code.as_deref())
                    .bind(row.error_message.as_deref());
            }
            query.execute(&mut **tx).await?;
        }
        Ok(())
    }
}

fn post_save_retained_value_at<T>(
    component: &ComponentObservation<T>,
    previous: Option<&(Option<String>, Option<String>)>,
) -> Option<String> {
    let has_value = component.status == ComponentStatus::Ok && component.latest.is_some();
    let had_value =
        has_value || previous.is_some_and(|(_, value_received_at)| value_received_at.is_some());
    if !had_value {
        return None;
    }
    component
        .latest_observed_at
        .map(|v| v.to_string())
        .or_else(|| previous.and_then(|(observed_at, _)| observed_at.clone()))
}

fn metric_observed_at<T>(observation: &ComponentObservation<T>) -> Option<Rfc3339> {
    observation.latest_observed_at.or_else(|| {
        (observation.status == ComponentStatus::Ok)
            .then_some(observation.attempted_at)
            .flatten()
    })
}

/// The Host series one Report carries, as (metric, dimension, observed_at,
/// value).
///
/// Host evidence belongs to the Agent, never to a Node of it: one Report states
/// each quantity once and the history stores it once, so six Nodes on two Hosts
/// bill two series sets and no Node owns a copy of its Host's totals (design
/// §11.6, issue #215). The storage series are dimensioned by mount path, so a
/// path that moves to another filesystem starts a new series instead of
/// inheriting the old one's history.
///
/// Only quantities the Report actually carried are listed: a component with no
/// latest value states nothing, and a missing reading is not zero.
fn host_series_samples(
    host: &platpulse_core::observation::HostObservation,
) -> Vec<(&'static str, &str, Rfc3339, f64)> {
    let mut samples: Vec<(&'static str, &str, Rfc3339, f64)> = Vec::new();
    if let (Some(cpu_percent), Some(observed_at)) = (
        host.cpu_percent.latest,
        metric_observed_at(&host.cpu_percent),
    ) {
        samples.push(("cpu_percent", "", observed_at, cpu_percent));
    }
    if let (Some(memory), Some(observed_at)) =
        (host.memory.latest, metric_observed_at(&host.memory))
    {
        samples.push((
            "memory_used_bytes",
            "",
            observed_at,
            memory.used_bytes as f64,
        ));
        samples.push((
            "memory_total_bytes",
            "",
            observed_at,
            memory.total_bytes as f64,
        ));
    }
    if let (Some(load), Some(observed_at)) = (host.load.latest, metric_observed_at(&host.load)) {
        samples.push(("load1", "", observed_at, load.load1));
        samples.push(("load5", "", observed_at, load.load5));
        samples.push(("load15", "", observed_at, load.load15));
    }
    if let (Some(network), Some(observed_at)) = (
        host.network_throughput.latest,
        metric_observed_at(&host.network_throughput),
    ) {
        samples.push((
            "network_rx_bytes_per_sec",
            "",
            observed_at,
            network.rx_bytes_per_sec as f64,
        ));
        samples.push((
            "network_tx_bytes_per_sec",
            "",
            observed_at,
            network.tx_bytes_per_sec as f64,
        ));
    }
    if let (Some(disk), Some(observed_at)) =
        (host.disk.latest.as_ref(), metric_observed_at(&host.disk))
    {
        for mount in &disk.mounts {
            samples.push((
                "disk_used_bytes",
                mount.mount_path.as_str(),
                observed_at,
                mount.used_bytes as f64,
            ));
            samples.push((
                "disk_total_bytes",
                mount.mount_path.as_str(),
                observed_at,
                mount.total_bytes as f64,
            ));
        }
    }
    samples
}

/// Intra-transaction outputs produced by [`save_current`] so later stages
/// (Block History and Alert Evaluation) reuse values without re-querying.
pub(super) struct ProjectionOutput {
    pub(super) cache_update: PendingIngestionCacheUpdate,
    pub(super) preloaded_hwms: std::collections::HashMap<String, Option<i64>>,
    pub(super) pending_head_states:
        std::collections::HashMap<String, crate::block_history::PendingHeadState>,
    pub(super) block_states: std::collections::HashMap<String, crate::alerts::BlockStateRow>,
    pub(super) chain_obs: std::collections::HashMap<String, crate::alerts::ChainObsRow>,
    pub(super) host_disk: Option<(Option<f64>, Option<String>)>,
    pub(super) host_memory: Option<(Option<i64>, Option<i64>, Option<String>)>,
    pub(super) node_components: std::collections::HashMap<
        String,
        std::collections::HashMap<String, crate::alerts::ComponentRow>,
    >,
    pub(super) node_max_value_received_at: std::collections::HashMap<String, String>,
    pub(super) node_currency_evidence:
        std::collections::HashMap<String, crate::node_currency::CurrencyEvidence>,
    pub(super) preloaded_component_nodes: std::collections::HashSet<String>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn save_current<I: ReportInventory>(
    tx: &mut Transaction<'_, Any>,
    history: &crate::capacity::HistoryGate,
    report: &AgentReport<I>,
    prepared: &PreparedReportMeta,
    node_admission: &crate::block_history::NodeAdmission,
    cache: &IngestionStateCache,
    stamp: ReportStamp<'_>,
    geo_provider: crate::geo::GeoProvider,
    batch_ctx: &mut BatchTxContext,
) -> Result<ProjectionOutput, sqlx::Error> {
    let received_at = stamp.received_at();
    let (raw_days, state_days) = if batch_ctx.enabled
        && let Some(cached) = batch_ctx.retention_days
    {
        cached
    } else {
        let loaded = crate::retention::raw_and_state_retention_days_tx(tx).await?;
        if batch_ctx.enabled {
            batch_ctx.retention_days = Some(loaded);
        }
        loaded
    };
    let raw_window = crate::metric_history::RawWindow::from_retention_days(raw_days);
    let state_cutoff = crate::auth::format_rfc3339(crate::retention::family_cutoff(
        crate::auth::now_utc(),
        state_days,
    ));
    let agent_id = report.agent_id.to_string();
    let host = &report.host;
    let host_disk_preload = host.disk.latest.as_ref().map(|disk| {
        let max_ratio = disk
            .mounts
            .iter()
            .filter(|m| m.total_bytes > 0)
            .map(|m| m.used_bytes as f64 / m.total_bytes as f64)
            .reduce(f64::max);
        let updated_at = if disk.mounts.is_empty() {
            None
        } else {
            Some(received_at.to_owned())
        };
        (max_ratio, updated_at)
    });
    let host_memory_preload = host.memory.latest.map(|m| {
        (
            Some(m.used_bytes as i64),
            Some(m.total_bytes as i64),
            Some(received_at.to_owned()),
        )
    });
    let mut components = ComponentStatusBatch::new();
    components.push(
        &agent_id,
        "host",
        "host",
        None,
        ComponentKey::CpuPercent,
        &host.cpu_percent,
        stamp,
    );
    components.push(
        &agent_id,
        "host",
        "host",
        None,
        ComponentKey::Memory,
        &host.memory,
        stamp,
    );
    components.push(
        &agent_id,
        "host",
        "host",
        None,
        ComponentKey::Load,
        &host.load,
        stamp,
    );
    components.push(
        &agent_id,
        "host",
        "host",
        None,
        ComponentKey::Disk,
        &host.disk,
        stamp,
    );
    components.push(
        &agent_id,
        "host",
        "host",
        None,
        ComponentKey::NetworkThroughput,
        &host.network_throughput,
        stamp,
    );
    components.push(
        &agent_id,
        "host",
        "host",
        None,
        ComponentKey::ClockSkew,
        &host.clock_skew,
        stamp,
    );
    components.push(
        &agent_id,
        "host",
        "host",
        None,
        ComponentKey::Spool,
        &host.spool,
        stamp,
    );

    let spool_last_delivery_error = host
        .spool
        .latest
        .as_ref()
        .and_then(|value| value.last_delivery_error.as_deref())
        .map(crate::redaction::redact_sensitive);
    let spool_store_error = host
        .spool
        .latest
        .as_ref()
        .and_then(|value| value.store_error.as_deref())
        .map(crate::redaction::redact_sensitive);
    // Spool Backlog Age is derived here, at receipt, because the Report itself
    // cannot express it: an immutable Report can only say how old its oldest
    // queued Report was when it was generated, which after a replay is hours
    // stale. The reading and its clock basis are recorded together so the Admin
    // projections never mix the two bases (ADR 0014, issue #272).
    let spool_backlog = crate::spool_backlog::spool_backlog_age(
        host.spool.latest.as_ref(),
        report.generated_at,
        received_instant(received_at, report.generated_at),
        host.clock_skew.latest,
    );
    sqlx::query("INSERT INTO current_host_observations (agent_id, cpu_percent, memory_total_bytes, memory_used_bytes, load1, load5, load15, network_rx_bytes_per_sec, network_tx_bytes_per_sec, clock_skew_ms, spool_queued_bytes, spool_queued_reports, spool_oldest_queued_age_ms, spool_dropped_reports, spool_dropped_samples, spool_in_flight, spool_last_delivery_error, spool_last_delivery_at, spool_capacity_bytes, spool_max_age_seconds, spool_dropped_sequence_from, spool_dropped_sequence_to, spool_dropped_time_from, spool_dropped_time_to, spool_dropped_height_from, spool_dropped_height_to, spool_pending_history_gaps, spool_report_too_large, spool_store_fatal, spool_store_error, spool_backlog_age_ms, spool_backlog_age_basis, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28, $29, $30, $31, $32, $33) ON CONFLICT(agent_id) DO UPDATE SET cpu_percent=COALESCE(excluded.cpu_percent, current_host_observations.cpu_percent), memory_total_bytes=COALESCE(excluded.memory_total_bytes, current_host_observations.memory_total_bytes), memory_used_bytes=COALESCE(excluded.memory_used_bytes, current_host_observations.memory_used_bytes), load1=COALESCE(excluded.load1, current_host_observations.load1), load5=COALESCE(excluded.load5, current_host_observations.load5), load15=COALESCE(excluded.load15, current_host_observations.load15), network_rx_bytes_per_sec=COALESCE(excluded.network_rx_bytes_per_sec, current_host_observations.network_rx_bytes_per_sec), network_tx_bytes_per_sec=COALESCE(excluded.network_tx_bytes_per_sec, current_host_observations.network_tx_bytes_per_sec), clock_skew_ms=COALESCE(excluded.clock_skew_ms, current_host_observations.clock_skew_ms), spool_queued_bytes=COALESCE(excluded.spool_queued_bytes, current_host_observations.spool_queued_bytes), spool_queued_reports=COALESCE(excluded.spool_queued_reports, current_host_observations.spool_queued_reports), spool_oldest_queued_age_ms=COALESCE(excluded.spool_oldest_queued_age_ms, current_host_observations.spool_oldest_queued_age_ms), spool_dropped_reports=COALESCE(excluded.spool_dropped_reports, current_host_observations.spool_dropped_reports), spool_dropped_samples=COALESCE(excluded.spool_dropped_samples, current_host_observations.spool_dropped_samples), spool_in_flight=COALESCE(excluded.spool_in_flight, current_host_observations.spool_in_flight), spool_last_delivery_error=COALESCE(excluded.spool_last_delivery_error, current_host_observations.spool_last_delivery_error), spool_last_delivery_at=COALESCE(excluded.spool_last_delivery_at, current_host_observations.spool_last_delivery_at), spool_capacity_bytes=COALESCE(excluded.spool_capacity_bytes, current_host_observations.spool_capacity_bytes), spool_max_age_seconds=COALESCE(excluded.spool_max_age_seconds, current_host_observations.spool_max_age_seconds), spool_dropped_sequence_from=COALESCE(excluded.spool_dropped_sequence_from, current_host_observations.spool_dropped_sequence_from), spool_dropped_sequence_to=COALESCE(excluded.spool_dropped_sequence_to, current_host_observations.spool_dropped_sequence_to), spool_dropped_time_from=COALESCE(excluded.spool_dropped_time_from, current_host_observations.spool_dropped_time_from), spool_dropped_time_to=COALESCE(excluded.spool_dropped_time_to, current_host_observations.spool_dropped_time_to), spool_dropped_height_from=COALESCE(excluded.spool_dropped_height_from, current_host_observations.spool_dropped_height_from), spool_dropped_height_to=COALESCE(excluded.spool_dropped_height_to, current_host_observations.spool_dropped_height_to), spool_pending_history_gaps=COALESCE(excluded.spool_pending_history_gaps, current_host_observations.spool_pending_history_gaps), spool_report_too_large=COALESCE(excluded.spool_report_too_large, current_host_observations.spool_report_too_large), spool_store_fatal=COALESCE(excluded.spool_store_fatal, current_host_observations.spool_store_fatal), spool_store_error=COALESCE(excluded.spool_store_error, current_host_observations.spool_store_error), spool_backlog_age_ms=excluded.spool_backlog_age_ms, spool_backlog_age_basis=excluded.spool_backlog_age_basis, updated_at=excluded.updated_at")
        .bind(&agent_id)
        .bind(crate::database::NullableReal(host.cpu_percent.latest))
        .bind(host.memory.latest.map(|v| v.total_bytes as i64))
        .bind(host.memory.latest.map(|v| v.used_bytes as i64))
        .bind(crate::database::NullableReal(host.load.latest.map(|v| v.load1)))
        .bind(crate::database::NullableReal(host.load.latest.map(|v| v.load5)))
        .bind(crate::database::NullableReal(host.load.latest.map(|v| v.load15)))
        .bind(host.network_throughput.latest.map(|v| v.rx_bytes_per_sec as i64))
        .bind(host.network_throughput.latest.map(|v| v.tx_bytes_per_sec as i64))
        .bind(host.clock_skew.latest)
        .bind(host.spool.latest.as_ref().map(|v| v.queued_bytes as i64))
        .bind(host.spool.latest.as_ref().map(|v| v.queued_reports as i64))
        .bind(host.spool.latest.as_ref().map(|v| v.oldest_queued_age_ms as i64))
        .bind(host.spool.latest.as_ref().map(|v| v.dropped_reports as i64))
        .bind(host.spool.latest.as_ref().map(|v| v.dropped_samples as i64))
        .bind(host.spool.latest.as_ref().and_then(|v| v.in_flight.map(|value| value as i64)))
        .bind(spool_last_delivery_error.as_deref())
        .bind(host.spool.latest.as_ref().and_then(|v| v.last_delivery_at.as_ref()).map(ToString::to_string))
        .bind(host.spool.latest.as_ref().and_then(|v| v.capacity_bytes.map(|x| x as i64)))
        .bind(host.spool.latest.as_ref().and_then(|v| v.max_age_seconds.map(|x| x as i64)))
        .bind(host.spool.latest.as_ref().and_then(|v| v.dropped_sequence_range.map(|x| x.0 as i64)))
        .bind(host.spool.latest.as_ref().and_then(|v| v.dropped_sequence_range.map(|x| x.1 as i64)))
        .bind(host.spool.latest.as_ref().and_then(|v| v.dropped_time_range.as_ref().map(|x| x.0.to_string())))
        .bind(host.spool.latest.as_ref().and_then(|v| v.dropped_time_range.as_ref().map(|x| x.1.to_string())))
        .bind(host.spool.latest.as_ref().and_then(|v| v.dropped_height_range.map(|x| x.0 as i64)))
        .bind(host.spool.latest.as_ref().and_then(|v| v.dropped_height_range.map(|x| x.1 as i64)))
        .bind(host.spool.latest.as_ref().and_then(|v| v.pending_history_gaps.map(|x| x as i64)))
        .bind(host.spool.latest.as_ref().and_then(|v| v.report_too_large.map(|x| x as i64)))
        .bind(host.spool.latest.as_ref().and_then(|v| v.store_fatal.map(|x| x as i64)))
        .bind(spool_store_error.as_deref())
        .bind(spool_backlog.as_ref().map(|age| age.age_ms))
        .bind(spool_backlog.as_ref().map(|age| age.basis.as_str()))
        .bind(received_at)
        .execute(&mut **tx)
        .await?;
    if let Some(spool) = host.spool.latest.as_ref() {
        sqlx::query("INSERT INTO agent_spool_diagnostics (agent_id, max_bytes, max_age_seconds, dropped_sequence_from, dropped_sequence_to, dropped_time_from, dropped_time_to, dropped_height_from, dropped_height_to, pending_history_gaps, report_too_large, store_fatal, store_error, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) ON CONFLICT(agent_id) DO UPDATE SET max_bytes=excluded.max_bytes, max_age_seconds=excluded.max_age_seconds, dropped_sequence_from=excluded.dropped_sequence_from, dropped_sequence_to=excluded.dropped_sequence_to, dropped_time_from=excluded.dropped_time_from, dropped_time_to=excluded.dropped_time_to, dropped_height_from=excluded.dropped_height_from, dropped_height_to=excluded.dropped_height_to, pending_history_gaps=excluded.pending_history_gaps, report_too_large=excluded.report_too_large, store_fatal=excluded.store_fatal, store_error=excluded.store_error, updated_at=excluded.updated_at")
            .bind(&agent_id)
            .bind(spool.capacity_bytes.map(|x| x as i64))
            .bind(spool.max_age_seconds.map(|x| x as i64))
            .bind(spool.dropped_sequence_range.map(|x| x.0 as i64))
            .bind(spool.dropped_sequence_range.map(|x| x.1 as i64))
            .bind(spool.dropped_time_range.as_ref().map(|x| x.0.to_string()))
            .bind(spool.dropped_time_range.as_ref().map(|x| x.1.to_string()))
            .bind(spool.dropped_height_range.map(|x| x.0 as i64))
            .bind(spool.dropped_height_range.map(|x| x.1 as i64))
            .bind(spool.pending_history_gaps.map(|x| x as i64))
            .bind(spool.report_too_large.map(|x| x as i64))
            .bind(spool.store_fatal.map(|x| x as i64))
            .bind(spool_store_error.as_deref())
            .bind(received_at)
            .execute(&mut **tx)
            .await?;
    }
    let mut updated_mount_paths: Option<std::collections::BTreeSet<String>> = None;
    if let Some(disk) = host.disk.latest.as_ref() {
        let cached_paths = cache.get_host_mount_paths(&agent_id);
        let paths_unchanged = !disk.mounts.is_empty()
            && cached_paths.as_ref().is_some_and(|cached| {
                if cached.len() != disk.mounts.len() {
                    return false;
                }
                let mut seen = std::collections::HashSet::with_capacity(disk.mounts.len());
                disk.mounts.iter().all(|m| {
                    cached.contains(m.mount_path.as_str()) && seen.insert(m.mount_path.as_str())
                })
            });
        if paths_unchanged {
            for chunk in disk.mounts.chunks(80) {
                let values = crate::database::row_placeholders(5, chunk.len());
                let sql = crate::database::bind_placeholders_owned(
                    tx,
                    format!(
                        "INSERT INTO current_host_disk_mounts (agent_id, mount_path, total_bytes, used_bytes, updated_at) VALUES {values} \
                         ON CONFLICT(agent_id, mount_path) DO UPDATE SET total_bytes=excluded.total_bytes, used_bytes=excluded.used_bytes, updated_at=excluded.updated_at"
                    ),
                );
                let mut query = sqlx::query(&sql);
                for mount in chunk {
                    query = query
                        .bind(&agent_id)
                        .bind(&mount.mount_path)
                        .bind(mount.total_bytes as i64)
                        .bind(mount.used_bytes as i64)
                        .bind(received_at);
                }
                query.execute(&mut **tx).await?;
            }
        } else {
            sqlx::query("DELETE FROM current_host_disk_mounts WHERE agent_id = $1")
                .bind(&agent_id)
                .execute(&mut **tx)
                .await?;
            for chunk in disk.mounts.chunks(80) {
                let values = crate::database::row_placeholders(5, chunk.len());
                let sql = crate::database::bind_placeholders_owned(
                    tx,
                    format!(
                        "INSERT INTO current_host_disk_mounts (agent_id, mount_path, total_bytes, used_bytes, updated_at) VALUES {values}"
                    ),
                );
                let mut query = sqlx::query(&sql);
                for mount in chunk {
                    query = query
                        .bind(&agent_id)
                        .bind(&mount.mount_path)
                        .bind(mount.total_bytes as i64)
                        .bind(mount.used_bytes as i64)
                        .bind(received_at);
                }
                query.execute(&mut **tx).await?;
            }
            updated_mount_paths = Some(disk.mounts.iter().map(|m| m.mount_path.clone()).collect());
        }
    }
    // Every Host series this Report carries is stored once, under the Agent
    // that owns it: a Node view reads these series through its Agent and keeps
    // no copy of its own.
    let host_deliveries: Vec<_> = host_series_samples(host)
        .into_iter()
        .map(|(metric, dimension, observed_at, value)| {
            stamp.metric_delivery(
                crate::metric_history::SeriesScope::host(&agent_id, metric, dimension),
                observed_at,
                value,
            )
        })
        .collect();
    let mut cache_update = PendingIngestionCacheUpdate::default();
    if let Some(paths) = updated_mount_paths {
        cache_update
            .host_mount_paths
            .push((agent_id.clone(), paths));
    }
    let mut cached_host_metrics = std::collections::HashMap::new();
    if let Some(hit) = cache.get_host_metrics(&agent_id) {
        cached_host_metrics.insert(agent_id.clone(), hit);
    }
    let host_metric_cache_out = crate::metric_history::record_batch_with_cache(
        tx,
        history,
        &raw_window,
        crate::metric_history::HOST_HISTORY,
        &host_deliveries,
        &cached_host_metrics,
    )
    .await?;
    cache_update.host_metrics = host_metric_cache_out.updated;
    cache_update.evict_host_metrics = host_metric_cache_out.evicted;

    // Preload prior node component rows needed for peer presence and state history.
    let admitted_nodes: Vec<(&platpulse_core::observation::NodeObservation, String)> = report
        .nodes
        .iter()
        .filter(|node| node_admission.admits(node.node_id))
        .map(|node| (node, node.node_id.to_string()))
        .collect();
    let node_id_strings: Vec<&str> = admitted_nodes.iter().map(|(_, s)| s.as_str()).collect();
    #[derive(Clone)]
    struct LoadedNodeComponent {
        state: String,
        error_code: Option<String>,
        error_message: Option<String>,
        value_revision: i64,
        observation_at: Option<String>,
        received_at: Option<String>,
        value_received_at: Option<String>,
    }
    let mut prior_node_components: std::collections::HashMap<
        (String, String),
        (Option<String>, Option<String>),
    > = std::collections::HashMap::new();
    let mut loaded_node_components: std::collections::HashMap<
        (String, String),
        LoadedNodeComponent,
    > = std::collections::HashMap::new();
    let mut cached_peers_by_node: std::collections::HashMap<&str, std::sync::Arc<CachedNodePeers>> =
        std::collections::HashMap::new();
    let mut missing_peer_node_ids: Vec<&str> = Vec::new();
    for (node, node_id) in &admitted_nodes {
        if node
            .chain
            .peers
            .as_ref()
            .is_some_and(|p| p.status == ComponentStatus::Ok && p.latest.is_some())
        {
            if let Some(hit) = cache.get_peers(node_id.as_str()) {
                cached_peers_by_node.insert(node_id.as_str(), hit);
            } else {
                missing_peer_node_ids.push(node_id.as_str());
            }
        }
    }
    let mut full_ok_node_ids: Vec<&str> = Vec::new();
    let mut partial_node_ids: Vec<&str> = Vec::new();
    for (node, node_id) in &admitted_nodes {
        let is_ok = |obs_ok: bool, has_val: bool, val_rev: u64| obs_ok && has_val && val_rev > 0;
        let all_ok = is_ok(
            node.process.status == ComponentStatus::Ok,
            node.process.latest.is_some(),
            node.process.value_revision,
        ) && node.data_directory_size_bytes.as_ref().is_some_and(|c| {
            is_ok(
                c.status == ComponentStatus::Ok,
                c.latest.is_some(),
                c.value_revision,
            )
        }) && node
            .data_directory_capacity_bytes
            .as_ref()
            .is_some_and(|c| {
                is_ok(
                    c.status == ComponentStatus::Ok,
                    c.latest.is_some(),
                    c.value_revision,
                )
            })
            && is_ok(
                node.chain.rpc.status == ComponentStatus::Ok,
                node.chain.rpc.latest.is_some(),
                node.chain.rpc.value_revision,
            )
            && is_ok(
                node.chain.sync.status == ComponentStatus::Ok,
                node.chain.sync.latest.is_some(),
                node.chain.sync.value_revision,
            )
            && is_ok(
                node.chain.consensus.status == ComponentStatus::Ok,
                node.chain.consensus.latest.is_some(),
                node.chain.consensus.value_revision,
            )
            && is_ok(
                node.chain.network_identity.status == ComponentStatus::Ok,
                node.chain.network_identity.latest.is_some(),
                node.chain.network_identity.value_revision,
            )
            && is_ok(
                node.chain.static_metadata.status == ComponentStatus::Ok,
                node.chain.static_metadata.latest.is_some(),
                node.chain.static_metadata.value_revision,
            )
            && node.chain.peers.as_ref().is_some_and(|c| {
                is_ok(
                    c.status == ComponentStatus::Ok,
                    c.latest.is_some(),
                    c.value_revision,
                )
            });
        if all_ok {
            let baseline_cached = cached_peers_by_node
                .get(node_id.as_str())
                .is_some_and(|c| c.had_previous_successful_snapshot);
            if !baseline_cached {
                full_ok_node_ids.push(node_id.as_str());
            }
        } else {
            partial_node_ids.push(node_id.as_str());
        }
    }
    for chunk in full_ok_node_ids.chunks(500) {
        let placeholders = crate::database::placeholder_list(chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "SELECT scope_key FROM component_status WHERE agent_id = ? AND scope = 'node' AND component_key = 'peers' AND value_received_at IS NOT NULL AND scope_key IN ({placeholders})"
            ),
        );
        let mut query = sqlx::query_scalar::<_, String>(&sql).bind(&agent_id);
        for nid in chunk {
            query = query.bind(*nid);
        }
        for scope_key in query.fetch_all(&mut **tx).await? {
            prior_node_components
                .insert((scope_key, "peers".to_owned()), (None, Some(String::new())));
        }
    }
    for chunk in partial_node_ids.chunks(500) {
        let placeholders = crate::database::placeholder_list(chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "SELECT scope_key, component_key, state, error_code, error_message, value_revision, observation_at, observed_at, received_at, value_received_at FROM component_status WHERE agent_id = ? AND scope = 'node' AND scope_key IN ({placeholders})"
            ),
        );
        let mut query = sqlx::query_as::<
            _,
            (
                String,
                String,
                String,
                Option<String>,
                Option<String>,
                i64,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            ),
        >(&sql)
        .bind(&agent_id);
        for nid in chunk {
            query = query.bind(*nid);
        }
        for (
            scope_key,
            component_key,
            state,
            error_code,
            error_message,
            value_revision,
            observation_at,
            observed_at,
            received_at,
            value_received_at,
        ) in query.fetch_all(&mut **tx).await?
        {
            if matches!(component_key.as_str(), "peers" | "sync" | "consensus") {
                prior_node_components.insert(
                    (scope_key.clone(), component_key.clone()),
                    (observed_at, value_received_at.clone()),
                );
            }
            loaded_node_components.insert(
                (scope_key, component_key),
                LoadedNodeComponent {
                    state,
                    error_code,
                    error_message,
                    value_revision,
                    observation_at,
                    received_at,
                    value_received_at,
                },
            );
        }
    }

    let mut node_deliveries = Vec::new();
    let mut state_items: Vec<(&str, &str, crate::state_history::StateObservation)> = Vec::new();
    let mut peer_batch = PeerWriteBatch::default();
    let mut peer_history_snapshots: Vec<crate::peer_history::PeerHistorySnapshot<'_>> = Vec::new();
    let mut loaded_stored_peers = if missing_peer_node_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        load_stored_peers_batch(tx, &missing_peer_node_ids).await?
    };
    let mut loaded_open_presence = if missing_peer_node_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        load_open_presence_batch(tx, &missing_peer_node_ids).await?
    };

    let mut rpc_by_node: std::collections::HashMap<&str, (std::sync::Arc<CachedNodeRpc>, bool)> =
        std::collections::HashMap::new();
    let mut missing_rpc_node_ids: Vec<&str> = Vec::new();
    for (node, node_id) in &admitted_nodes {
        if node.chain.rpc.latest.is_some() {
            if let Some(hit) = cache.get_rpc(node_id.as_str()) {
                rpc_by_node.insert(node_id.as_str(), (hit, true));
            } else {
                missing_rpc_node_ids.push(node_id.as_str());
            }
        }
    }
    if !missing_rpc_node_ids.is_empty() {
        let mut loaded_rpc: std::collections::HashMap<&str, CachedNodeRpc> = missing_rpc_node_ids
            .iter()
            .map(|nid| {
                (
                    *nid,
                    CachedNodeRpc {
                        namespaces: std::collections::BTreeSet::new(),
                        methods: std::collections::BTreeSet::new(),
                    },
                )
            })
            .collect();
        for chunk in missing_rpc_node_ids.chunks(500) {
            let ph = crate::database::placeholder_list(chunk.len());
            let ns_sql = crate::database::bind_placeholders_owned(
                tx,
                format!(
                    "SELECT node_id, namespace FROM current_node_rpc_namespaces WHERE node_id IN ({ph})"
                ),
            );
            let mut ns_q = sqlx::query_as::<_, (String, String)>(&ns_sql);
            for nid in chunk {
                ns_q = ns_q.bind(*nid);
            }
            for (nid, ns) in ns_q.fetch_all(&mut **tx).await? {
                if let Some(entry) = loaded_rpc.get_mut(nid.as_str()) {
                    entry.namespaces.insert(ns);
                }
            }
            let m_sql = crate::database::bind_placeholders_owned(
                tx,
                format!(
                    "SELECT node_id, method FROM current_node_rpc_methods WHERE node_id IN ({ph})"
                ),
            );
            let mut m_q = sqlx::query_as::<_, (String, String)>(&m_sql);
            for nid in chunk {
                m_q = m_q.bind(*nid);
            }
            for (nid, method) in m_q.fetch_all(&mut **tx).await? {
                if let Some(entry) = loaded_rpc.get_mut(nid.as_str()) {
                    entry.methods.insert(method);
                }
            }
        }
        for (nid, entry) in loaded_rpc {
            rpc_by_node.insert(nid, (std::sync::Arc::new(entry), false));
        }
    }

    let mut process_rows: Vec<(&str, platpulse_core::observation::ProcessCurrent)> = Vec::new();
    let mut data_dir_upserts: Vec<(&str, i64, Option<i64>)> = Vec::new();
    let mut data_dir_cap_updates: Vec<(&str, i64)> = Vec::new();
    let mut chain_obs_rows: Vec<(&str, &platpulse_core::observation::NodeChainObservation)> =
        Vec::new();
    let mut head_upserts: Vec<(&str, i64, String, String)> = Vec::new();

    for (node, node_id_ref) in &admitted_nodes {
        let node_id = node_id_ref.as_str();
        components.push(
            &agent_id,
            "node",
            node_id,
            Some(node_id),
            ComponentKey::Process,
            &node.process,
            stamp,
        );
        if let Some(data_directory_size) = &node.data_directory_size_bytes {
            components.push(
                &agent_id,
                "node",
                node_id,
                Some(node_id),
                ComponentKey::DataDirectorySizeBytes,
                data_directory_size,
                stamp,
            );
        }
        if let Some(data_directory_capacity) = &node.data_directory_capacity_bytes {
            components.push(
                &agent_id,
                "node",
                node_id,
                Some(node_id),
                ComponentKey::DataDirectoryCapacityBytes,
                data_directory_capacity,
                stamp,
            );
        }
        components.push(
            &agent_id,
            "node",
            node_id,
            Some(node_id),
            ComponentKey::Rpc,
            &node.chain.rpc,
            stamp,
        );
        components.push(
            &agent_id,
            "node",
            node_id,
            Some(node_id),
            ComponentKey::Sync,
            &node.chain.sync,
            stamp,
        );
        components.push(
            &agent_id,
            "node",
            node_id,
            Some(node_id),
            ComponentKey::Consensus,
            &node.chain.consensus,
            stamp,
        );
        let sync_retained = post_save_retained_value_at(
            &node.chain.sync,
            prior_node_components.get(&(
                node_id_ref.clone(),
                crate::state_history::COMPONENT_SYNC.to_owned(),
            )),
        );
        let sync_state = crate::state_history::StateObservation::of_component(
            &node.chain.sync,
            node.chain.sync.latest.map(|value| value.syncing),
            sync_retained,
            stamp.history_at(crate::state_history::component_instant(
                &node.chain.sync,
                report.generated_at,
            )),
            received_instant(received_at, report.generated_at),
        );
        state_items.push((node_id, crate::state_history::COMPONENT_SYNC, sync_state));
        let consensus_retained = post_save_retained_value_at(
            &node.chain.consensus,
            prior_node_components.get(&(
                node_id_ref.clone(),
                crate::state_history::COMPONENT_CONSENSUS.to_owned(),
            )),
        );
        let consensus_state = crate::state_history::StateObservation::of_component(
            &node.chain.consensus,
            None,
            consensus_retained,
            stamp.history_at(crate::state_history::component_instant(
                &node.chain.consensus,
                report.generated_at,
            )),
            received_instant(received_at, report.generated_at),
        );
        state_items.push((
            node_id,
            crate::state_history::COMPONENT_CONSENSUS,
            consensus_state,
        ));
        components.push(
            &agent_id,
            "node",
            node_id,
            Some(node_id),
            ComponentKey::NetworkIdentity,
            &node.chain.network_identity,
            stamp,
        );
        components.push(
            &agent_id,
            "node",
            node_id,
            Some(node_id),
            ComponentKey::StaticMetadata,
            &node.chain.static_metadata,
            stamp,
        );
        if let Some(peers) = &node.chain.peers {
            let snapshot = if peers.status == ComponentStatus::Ok {
                peers.latest.as_ref()
            } else {
                None
            };
            components.push(
                &agent_id,
                "node",
                node_id,
                Some(node_id),
                ComponentKey::Peers,
                peers,
                stamp,
            );
            let peers_observed_at = match peers.latest_observed_at.or(peers.attempted_at) {
                Some(observed) => stamp.history_at(observed).to_string(),
                None => stamp.observed_at(None),
            };
            if let Some(snapshot) = snapshot {
                let (stored_peers, open_ids): (
                    &StoredPeerState,
                    std::sync::Arc<std::collections::HashSet<String>>,
                );
                let owned_stored;
                let cached_arc = cached_peers_by_node.remove(node_id);
                let had_previous_successful_snapshot = cached_arc
                    .as_ref()
                    .is_some_and(|c| c.had_previous_successful_snapshot)
                    || prior_node_components
                        .get(&(node_id_ref.clone(), "peers".to_owned()))
                        .is_some_and(|(_, value_received_at)| value_received_at.is_some());
                if let Some(cached) = &cached_arc {
                    stored_peers = &cached.stored;
                    open_ids = std::sync::Arc::clone(&cached.open_presence);
                } else {
                    owned_stored = loaded_stored_peers.remove(node_id).unwrap_or_default();
                    stored_peers = &owned_stored;
                    open_ids = std::sync::Arc::new(if had_previous_successful_snapshot {
                        loaded_open_presence.remove(node_id).unwrap_or_default()
                    } else {
                        std::collections::HashSet::new()
                    });
                }
                let prepared_peers = prepared.peers_by_node.get(&node.node_id);
                let (presence_delta, next_open_ids, next_stored) = project_peers_into(
                    tx,
                    node_id,
                    snapshot,
                    prepared_peers,
                    &peers_observed_at,
                    had_previous_successful_snapshot,
                    stored_peers,
                    &open_ids,
                    &mut peer_batch,
                )
                .await?;
                cache_update.peers.push((
                    node_id_ref.clone(),
                    CachedNodePeers {
                        stored: next_stored,
                        open_presence: next_open_ids,
                        had_previous_successful_snapshot: true,
                    },
                ));
                let local_head = node.chain.sync.latest.map(|sync| sync.current_block);
                peer_history_snapshots.push(crate::peer_history::PeerHistorySnapshot {
                    node_id,
                    snapshot,
                    observed_at: peers_observed_at,
                    local_head,
                    delta: presence_delta,
                    counters: prepared_peers.map(|p| p.counters),
                    canonical_ips: prepared_peers.map(|p| p.remote_ips.as_slice()),
                });
            }
        }
        if let Some(process) = node.process.latest {
            process_rows.push((node_id, process));
        }
        match (
            node.data_directory_size_bytes
                .as_ref()
                .and_then(|observation| observation.latest),
            node.data_directory_capacity_bytes
                .as_ref()
                .and_then(|observation| observation.latest),
        ) {
            (Some(size_bytes), cap) => {
                data_dir_upserts.push((node_id, size_bytes as i64, cap.map(|v| v as i64)));
            }
            (None, Some(capacity_bytes)) => {
                data_dir_cap_updates.push((node_id, capacity_bytes as i64));
            }
            (None, None) => {}
        }
        if let (Some(process), Some(observed_at)) =
            (node.process.latest, metric_observed_at(&node.process))
        {
            node_deliveries.push(stamp.metric_delivery(
                crate::metric_history::SeriesScope::node(node_id, "process_cpu_percent"),
                observed_at,
                process.cpu_percent,
            ));
            if let Some(memory) = host.memory.latest.filter(|memory| memory.total_bytes > 0) {
                node_deliveries.push(stamp.metric_delivery(
                    crate::metric_history::SeriesScope::node(node_id, "process_memory_percent"),
                    observed_at,
                    process.memory_bytes as f64 * 100.0 / memory.total_bytes as f64,
                ));
            }
        }
        if let (Some(size), Some(capacity), Some(size_observed_at), Some(capacity_observed_at)) = (
            node.data_directory_size_bytes
                .as_ref()
                .and_then(|observation| observation.latest),
            node.data_directory_capacity_bytes
                .as_ref()
                .and_then(|observation| observation.latest)
                .filter(|capacity| *capacity > 0),
            node.data_directory_size_bytes
                .as_ref()
                .and_then(metric_observed_at),
            node.data_directory_capacity_bytes
                .as_ref()
                .and_then(metric_observed_at),
        ) {
            node_deliveries.push(stamp.metric_delivery(
                crate::metric_history::SeriesScope::node(node_id, "data_directory_percent"),
                size_observed_at.min(capacity_observed_at),
                size as f64 * 100.0 / capacity as f64,
            ));
        }
        if let Some(peers) = node.chain.peers.as_ref()
            && let (Some(snapshot), Some(observed_at)) =
                (peers.latest.as_ref(), metric_observed_at(peers))
        {
            let inbound = snapshot
                .peers
                .iter()
                .filter(|peer| peer.direction == PeerDirection::Inbound)
                .count();
            let outbound = snapshot.peers.len().saturating_sub(inbound);
            node_deliveries.push(stamp.metric_delivery(
                crate::metric_history::SeriesScope::node(node_id, "peer_inbound_count"),
                observed_at,
                inbound as f64,
            ));
            node_deliveries.push(stamp.metric_delivery(
                crate::metric_history::SeriesScope::node(node_id, "peer_outbound_count"),
                observed_at,
                outbound as f64,
            ));
        }
        if let (Some(sync), Some(observed_at)) =
            (node.chain.sync.latest, metric_observed_at(&node.chain.sync))
        {
            for (metric, height) in [
                ("sync_current_block", sync.current_block),
                ("sync_highest_block", sync.highest_block),
            ] {
                node_deliveries.push(stamp.metric_delivery(
                    crate::metric_history::SeriesScope::node(node_id, metric),
                    observed_at,
                    height as f64,
                ));
            }
        }
        if let (Some(consensus), Some(observed_at)) = (
            node.chain.consensus.latest,
            metric_observed_at(&node.chain.consensus),
        ) {
            for (metric, height) in [
                ("consensus_highest_qc_block", consensus.highest_qc_block),
                ("consensus_highest_lock_block", consensus.highest_lock_block),
                (
                    "consensus_highest_commit_block",
                    consensus.highest_commit_block,
                ),
            ] {
                node_deliveries.push(stamp.metric_delivery(
                    crate::metric_history::SeriesScope::node(node_id, metric),
                    observed_at,
                    height as f64,
                ));
            }
        }
        if let Some(sync) = node.chain.sync.latest {
            let current = sync.current_block as i64;
            let current_timestamp = report.generated_at.to_string();
            let head_observed_at = stamp.observed_at(metric_observed_at(&node.chain.sync));
            head_upserts.push((node_id, current, current_timestamp, head_observed_at));
        }
        if node.chain.rpc.latest.is_some()
            || node.chain.sync.latest.is_some()
            || node.chain.consensus.latest.is_some()
            || node.chain.network_identity.latest.is_some()
            || node.chain.static_metadata.latest.is_some()
        {
            chain_obs_rows.push((node_id, &node.chain));
            if let Some(rpc) = node.chain.rpc.latest.as_ref() {
                let (cached_rpc, was_hit) = rpc_by_node.remove(node_id).unwrap_or_else(|| {
                    (
                        std::sync::Arc::new(CachedNodeRpc {
                            namespaces: std::collections::BTreeSet::new(),
                            methods: std::collections::BTreeSet::new(),
                        }),
                        false,
                    )
                });
                let namespaces_changed = cached_rpc.namespaces.len() != rpc.namespaces.len()
                    || rpc
                        .namespaces
                        .iter()
                        .any(|ns| !cached_rpc.namespaces.contains(ns.as_str()));
                let methods_changed = cached_rpc.methods.len() != rpc.methods.len()
                    || rpc
                        .methods
                        .iter()
                        .any(|method| !cached_rpc.methods.contains(method.as_str()));
                if namespaces_changed {
                    sqlx::query("DELETE FROM current_node_rpc_namespaces WHERE node_id = $1")
                        .bind(node_id)
                        .execute(&mut **tx)
                        .await?;
                    for chunk in rpc.namespaces.chunks(RPC_INSERT_ROWS) {
                        let sql = crate::database::bind_placeholders_owned(
                            tx,
                            format!(
                                "INSERT INTO current_node_rpc_namespaces (node_id, namespace, updated_at) VALUES {}",
                                crate::database::row_placeholders(3, chunk.len())
                            ),
                        );
                        let mut statement = sqlx::query(&sql);
                        for namespace in chunk {
                            statement = statement.bind(node_id).bind(namespace).bind(received_at);
                        }
                        statement.execute(&mut **tx).await?;
                    }
                }
                if methods_changed {
                    sqlx::query("DELETE FROM current_node_rpc_methods WHERE node_id = $1")
                        .bind(node_id)
                        .execute(&mut **tx)
                        .await?;
                    for chunk in rpc.methods.chunks(RPC_INSERT_ROWS) {
                        let sql = crate::database::bind_placeholders_owned(
                            tx,
                            format!(
                                "INSERT INTO current_node_rpc_methods (node_id, method, updated_at) VALUES {}",
                                crate::database::row_placeholders(3, chunk.len())
                            ),
                        );
                        let mut statement = sqlx::query(&sql);
                        for method in chunk {
                            statement = statement.bind(node_id).bind(method).bind(received_at);
                        }
                        statement.execute(&mut **tx).await?;
                    }
                }
                if !was_hit || namespaces_changed || methods_changed {
                    let next_rpc = CachedNodeRpc {
                        namespaces: if namespaces_changed {
                            rpc.namespaces.iter().cloned().collect()
                        } else {
                            cached_rpc.namespaces.clone()
                        },
                        methods: if methods_changed {
                            rpc.methods.iter().cloned().collect()
                        } else {
                            cached_rpc.methods.clone()
                        },
                    };
                    cache_update.rpc.push((node_id_ref.clone(), next_rpc));
                }
            }
        }
    }

    // Batch-flush process, data_directory, chain, block_history_state, peers, state_history, components, metrics.
    for chunk in process_rows.chunks(80) {
        let values = crate::database::row_placeholders(7, chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "INSERT INTO current_node_process_observations (node_id, pid, started_at, cpu_percent, memory_bytes, uptime_ms, updated_at) VALUES {values} ON CONFLICT(node_id) DO UPDATE SET pid=excluded.pid, started_at=excluded.started_at, cpu_percent=excluded.cpu_percent, memory_bytes=excluded.memory_bytes, uptime_ms=excluded.uptime_ms, updated_at=excluded.updated_at"
            ),
        );
        let mut query = sqlx::query(&sql);
        for (node_id, process) in chunk {
            query = query
                .bind(*node_id)
                .bind(process.pid as i64)
                .bind(process.started_at.to_string())
                .bind(process.cpu_percent)
                .bind(process.memory_bytes as i64)
                .bind(process.uptime_ms as i64)
                .bind(received_at);
        }
        query.execute(&mut **tx).await?;
    }
    for chunk in data_dir_upserts.chunks(100) {
        let values = crate::database::row_placeholders(4, chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "INSERT INTO current_node_data_directory_observations (node_id, size_bytes, capacity_bytes, updated_at) VALUES {values} ON CONFLICT(node_id) DO UPDATE SET size_bytes=excluded.size_bytes, capacity_bytes=COALESCE(excluded.capacity_bytes, current_node_data_directory_observations.capacity_bytes), updated_at=excluded.updated_at"
            ),
        );
        let mut query = sqlx::query(&sql);
        for (node_id, size_bytes, cap) in chunk {
            query = query
                .bind(*node_id)
                .bind(*size_bytes)
                .bind(*cap)
                .bind(received_at);
        }
        query.execute(&mut **tx).await?;
    }
    for (node_id, capacity_bytes) in data_dir_cap_updates {
        sqlx::query("UPDATE current_node_data_directory_observations SET capacity_bytes=$1, updated_at=$2 WHERE node_id=$3")
            .bind(capacity_bytes)
            .bind(received_at)
            .bind(node_id)
            .execute(&mut **tx)
            .await?;
    }
    for chunk in chain_obs_rows.chunks(40) {
        let values = crate::database::row_placeholders(20, chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "INSERT INTO current_node_chain_observations (node_id, rpc_client_version, syncing, current_block, highest_block, pulled_states, known_states, consensus_epoch, consensus_view_number, consensus_validator, consensus_highest_qc_block, consensus_highest_lock_block, consensus_highest_commit_block, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp, node_key_fingerprint, enode, updated_at) VALUES {values} ON CONFLICT(node_id) DO UPDATE SET rpc_client_version=COALESCE(excluded.rpc_client_version, current_node_chain_observations.rpc_client_version), syncing=COALESCE(excluded.syncing, current_node_chain_observations.syncing), current_block=COALESCE(excluded.current_block, current_node_chain_observations.current_block), highest_block=COALESCE(excluded.highest_block, current_node_chain_observations.highest_block), pulled_states=COALESCE(excluded.pulled_states, current_node_chain_observations.pulled_states), known_states=COALESCE(excluded.known_states, current_node_chain_observations.known_states), consensus_epoch=COALESCE(excluded.consensus_epoch, current_node_chain_observations.consensus_epoch), consensus_view_number=COALESCE(excluded.consensus_view_number, current_node_chain_observations.consensus_view_number), consensus_validator=COALESCE(excluded.consensus_validator, current_node_chain_observations.consensus_validator), consensus_highest_qc_block=COALESCE(excluded.consensus_highest_qc_block, current_node_chain_observations.consensus_highest_qc_block), consensus_highest_lock_block=COALESCE(excluded.consensus_highest_lock_block, current_node_chain_observations.consensus_highest_lock_block), consensus_highest_commit_block=COALESCE(excluded.consensus_highest_commit_block, current_node_chain_observations.consensus_highest_commit_block), network_genesis_hash=COALESCE(excluded.network_genesis_hash, current_node_chain_observations.network_genesis_hash), network_chain_id=COALESCE(excluded.network_chain_id, current_node_chain_observations.network_chain_id), network_p2p_network_id=COALESCE(excluded.network_p2p_network_id, current_node_chain_observations.network_p2p_network_id), network_address_hrp=COALESCE(excluded.network_address_hrp, current_node_chain_observations.network_address_hrp), node_key_fingerprint=COALESCE(excluded.node_key_fingerprint, current_node_chain_observations.node_key_fingerprint), enode=COALESCE(excluded.enode, current_node_chain_observations.enode), updated_at=excluded.updated_at"
            ),
        );
        let mut query = sqlx::query(&sql);
        for (node_id, chain) in chunk {
            let rpc = chain.rpc.latest.as_ref();
            let sync = chain.sync.latest;
            let consensus = chain.consensus.latest;
            let identity = chain.network_identity.latest.as_ref();
            let metadata = chain.static_metadata.latest.as_ref();
            query = query
                .bind(*node_id)
                .bind(rpc.map(|v| &v.client_version))
                .bind(sync.map(|v| v.syncing as i64))
                .bind(sync.map(|v| v.current_block as i64))
                .bind(sync.map(|v| v.highest_block as i64))
                .bind(sync.map(|v| v.pulled_states as i64))
                .bind(sync.map(|v| v.known_states as i64))
                .bind(consensus.map(|v| v.epoch as i64))
                .bind(consensus.map(|v| v.view_number as i64))
                .bind(consensus.map(|v| v.validator as i64))
                .bind(consensus.map(|v| v.highest_qc_block as i64))
                .bind(consensus.map(|v| v.highest_lock_block as i64))
                .bind(consensus.map(|v| v.highest_commit_block as i64))
                .bind(identity.map(|v| v.genesis_hash.to_string()))
                .bind(identity.map(|v| v.chain_id as i64))
                .bind(identity.map(|v| v.p2p_network_id as i64))
                .bind(identity.and_then(|v| v.address_hrp.as_deref()))
                .bind(metadata.map(|v| v.node_key_fingerprint.to_string()))
                .bind(metadata.and_then(|v| v.enode.as_deref()))
                .bind(received_at);
        }
        query.execute(&mut **tx).await?;
    }
    let mut preloaded_hwms: std::collections::HashMap<String, Option<i64>> =
        std::collections::HashMap::new();
    let mut preloaded_block_states: std::collections::HashMap<
        String,
        crate::alerts::BlockStateRow,
    > = std::collections::HashMap::new();
    let mut preloaded_chain_obs: std::collections::HashMap<String, crate::alerts::ChainObsRow> =
        std::collections::HashMap::new();
    for &(node_id, chain) in &chain_obs_rows {
        if let (Some(_rpc), Some(sync), Some(consensus), Some(identity), Some(_metadata)) = (
            chain.rpc.latest.as_ref(),
            chain.sync.latest,
            chain.consensus.latest,
            chain.network_identity.latest.as_ref(),
            chain.static_metadata.latest.as_ref(),
        ) {
            preloaded_chain_obs.insert(
                node_id.to_owned(),
                crate::alerts::ChainObsRow {
                    syncing: Some(sync.syncing as i64),
                    current_block: Some(sync.current_block as i64),
                    highest_block: Some(sync.highest_block as i64),
                    consensus_epoch: Some(consensus.epoch as i64),
                    consensus_view_number: Some(consensus.view_number as i64),
                    consensus_highest_commit_block: Some(consensus.highest_commit_block as i64),
                    network_genesis_hash: Some(identity.genesis_hash.to_string()),
                    network_chain_id: Some(identity.chain_id as i64),
                    network_p2p_network_id: Some(identity.p2p_network_id as i64),
                    network_address_hrp: identity.address_hrp.clone(),
                },
            );
        }
    }
    let mut pending_head_states: std::collections::HashMap<
        String,
        crate::block_history::PendingHeadState,
    > = std::collections::HashMap::new();
    if !head_upserts.is_empty() {
        type ExistingHeadTuple = (
            Option<i64>,
            Option<i64>,
            String,
            Option<String>,
            Option<String>,
        );
        let head_nids: Vec<&str> = head_upserts.iter().map(|(nid, ..)| *nid).collect();
        let mut existing_heads: std::collections::HashMap<String, ExistingHeadTuple> =
            std::collections::HashMap::with_capacity(head_nids.len());
        for chunk in head_nids.chunks(500) {
            let ph = crate::database::placeholder_list(chunk.len());
            let sql = crate::database::bind_placeholders_owned(
                tx,
                format!(
                    "SELECT node_id, current_head, historical_high_watermark, resync_state, resync_started_at, resync_last_progress_at FROM block_history_state WHERE node_id IN ({ph})"
                ),
            );
            let mut query = sqlx::query_as::<
                _,
                (
                    String,
                    Option<i64>,
                    Option<i64>,
                    String,
                    Option<String>,
                    Option<String>,
                ),
            >(&sql);
            for nid in chunk {
                query = query.bind(*nid);
            }
            for (nid, current_head, hwm, resync_state, started_at, last_progress_at) in
                query.fetch_all(&mut **tx).await?
            {
                existing_heads.insert(
                    nid,
                    (
                        current_head,
                        hwm,
                        resync_state,
                        started_at,
                        last_progress_at,
                    ),
                );
            }
        }
        for (node_id, current, current_timestamp, head_observed_at) in head_upserts {
            preloaded_block_states.insert(
                node_id.to_owned(),
                crate::alerts::BlockStateRow {
                    current_head: Some(current),
                    observed_at: Some(head_observed_at.clone()),
                    updated_at: Some(received_at.to_owned()),
                },
            );
            let (prev_head, hwm, prev_resync_state, prev_started_at, prev_progress_at) =
                existing_heads.remove(node_id).unwrap_or((
                    None,
                    None,
                    "normal".to_owned(),
                    None,
                    None,
                ));
            preloaded_hwms.insert(node_id.to_owned(), hwm);
            let resync_last_progress_at = if prev_head.is_none_or(|p| current > p) {
                current_timestamp
            } else {
                prev_progress_at.unwrap_or(current_timestamp)
            };
            let (resync_state, resync_started_at) = match hwm {
                None => (prev_resync_state, prev_started_at),
                Some(mark) if current >= mark => ("normal".to_owned(), None),
                Some(_) => {
                    let grace_elapsed = prev_started_at
                        .as_deref()
                        .and_then(crate::auth::parse_rfc3339)
                        .zip(crate::auth::parse_rfc3339(received_at))
                        .is_some_and(|(s, u)| {
                            u - s >= time::Duration::seconds(RESYNC_TRANSITION_GRACE_SECONDS)
                        });
                    let next_state = if prev_started_at.is_some() && grace_elapsed {
                        "resyncing".to_owned()
                    } else {
                        prev_resync_state
                    };
                    let next_started = prev_started_at.or_else(|| Some(received_at.to_owned()));
                    (next_state, next_started)
                }
            };
            pending_head_states.insert(
                node_id.to_owned(),
                crate::block_history::PendingHeadState {
                    current_head: current,
                    resync_state,
                    resync_started_at,
                    resync_last_progress_at,
                    observation_at: head_observed_at,
                },
            );
        }
    }
    peer_batch.flush(tx, received_at).await?;
    crate::peer_history::record_successful_snapshots_batch(
        tx,
        &peer_history_snapshots,
        received_at,
        geo_provider,
    )
    .await?;
    let mut cached_state_history = std::collections::HashMap::new();
    for &nid in &node_id_strings {
        if let Some(hit) = cache.get_state_history(nid) {
            cached_state_history.insert(nid.to_owned(), hit);
        }
    }
    let state_cache_out = crate::state_history::record_state_batch_with_cache(
        tx,
        history,
        &state_items,
        &state_cutoff,
        &cached_state_history,
    )
    .await?;
    cache_update.state_history = state_cache_out.updated;
    cache_update.evict_state_history = state_cache_out.evicted;
    components.flush(tx).await?;
    for row in components.rows {
        if row.scope != "node" {
            continue;
        }
        let key = (row.scope_key, row.component_key.to_owned());
        loaded_node_components
            .entry(key)
            .and_modify(|existing| {
                existing.state = row.state.to_owned();
                existing.error_code = row.error_code.clone();
                existing.error_message = row.error_message.clone();
                if row.value_revision > 0 {
                    existing.value_revision = row.value_revision;
                }
                existing.observation_at = Some(row.observation_at.clone());
                existing.received_at = Some(row.received_at.to_owned());
                if let Some(vr) = row.value_received_at {
                    existing.value_received_at = Some(vr.to_owned());
                }
            })
            .or_insert_with(|| LoadedNodeComponent {
                state: row.state.to_owned(),
                error_code: row.error_code,
                error_message: row.error_message,
                value_revision: row.value_revision,
                observation_at: Some(row.observation_at),
                received_at: Some(row.received_at.to_owned()),
                value_received_at: row.value_received_at.map(str::to_owned),
            });
    }
    let preloaded_component_nodes: std::collections::HashSet<String> =
        admitted_nodes.iter().map(|(_, nid)| nid.clone()).collect();
    let mut node_components: std::collections::HashMap<
        String,
        std::collections::HashMap<String, crate::alerts::ComponentRow>,
    > = std::collections::HashMap::with_capacity(preloaded_component_nodes.len());
    let mut node_max_value_received_at: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut node_currency_evidence: std::collections::HashMap<
        String,
        crate::node_currency::CurrencyEvidence,
    > = preloaded_component_nodes
        .iter()
        .map(|nid| {
            (
                nid.clone(),
                crate::node_currency::CurrencyEvidence::default(),
            )
        })
        .collect();
    for ((scope_key, component_key), row) in loaded_node_components {
        if let Some(vr) = row.value_received_at {
            node_max_value_received_at
                .entry(scope_key.clone())
                .and_modify(|cur| {
                    if vr > *cur {
                        cur.clone_from(&vr);
                    }
                })
                .or_insert(vr);
        }
        if let Some(ev) = node_currency_evidence.get_mut(&scope_key) {
            let instant = row.observation_at.as_deref().or(row.received_at.as_deref());
            ev.record_component(&component_key, row.state.clone(), instant);
        }
        node_components.entry(scope_key).or_default().insert(
            component_key,
            crate::alerts::ComponentRow {
                state: row.state,
                error_code: row.error_code,
                error_message: row.error_message,
                value_revision: row.value_revision,
                observation_at: row.observation_at,
            },
        );
    }
    let mut cached_node_metrics = std::collections::HashMap::new();
    for &nid in &node_id_strings {
        if let Some(hit) = cache.get_node_metrics(nid) {
            cached_node_metrics.insert(nid.to_owned(), hit);
        }
    }
    let node_metric_cache_out = crate::metric_history::record_batch_with_cache(
        tx,
        history,
        &raw_window,
        crate::metric_history::NODE_HISTORY,
        &node_deliveries,
        &cached_node_metrics,
    )
    .await?;
    cache_update.node_metrics = node_metric_cache_out.updated;
    cache_update.evict_node_metrics = node_metric_cache_out.evicted;
    Ok(ProjectionOutput {
        cache_update,
        preloaded_hwms,
        pending_head_states,
        block_states: preloaded_block_states,
        chain_obs: preloaded_chain_obs,
        host_disk: host_disk_preload,
        host_memory: host_memory_preload,
        node_components,
        node_max_value_received_at,
        node_currency_evidence,
        preloaded_component_nodes,
    })
}

#[cfg(test)]
mod tests {

    use crate::http::report_ingestion::test_helpers::*;

    use std::sync::Arc;

    use axum::extract::{Extension, State};

    use crate::auth::{format_rfc3339, now_utc};

    use crate::http::{AppState, RequestId};

    use crate::network::create_network;

    use platpulse_core::component::{ComponentKey, ComponentObservation, ComponentStatus};

    use platpulse_core::{AgentReport, ReceiptDisposition};

    /// The report fixture with every instant moved onto the Server clock.
    pub(super) fn report_near_now() -> AgentReport {
        let mut raw: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        restamp_fixture(&mut raw, now_utc());
        serde_json::from_value(raw).unwrap()
    }

    #[tokio::test]
    pub(super) async fn persists_node_data_directory_size_and_preserves_last_good_value() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut report = report_near_now();
        let observed_at = report.generated_at;
        report.nodes[0].data_directory_size_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(observed_at),
            latest_observed_at: Some(observed_at),
            received_at: None,
            state_revision: 1,
            value_revision: 1,
            latest: Some(12_884_901_888),
            error: None,
        });
        report.nodes[0].data_directory_capacity_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(observed_at),
            latest_observed_at: Some(observed_at),
            received_at: None,
            state_revision: 1,
            value_revision: 1,
            latest: Some(51_539_607_552),
            error: None,
        });

        let receipt = submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert!(
            receipt.nodes[0]
                .accepted_component_revisions
                .iter()
                .any(|revision| revision.component == ComponentKey::DataDirectorySizeBytes)
        );
        assert!(
            receipt.nodes[0]
                .accepted_component_revisions
                .iter()
                .any(|revision| revision.component == ComponentKey::DataDirectoryCapacityBytes)
        );
        let stored: (i64, Option<i64>) = sqlx::query_as(
            "SELECT size_bytes, capacity_bytes FROM current_node_data_directory_observations WHERE node_id=$1",
        )
        .bind(report.nodes[0].node_id.to_string())
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(stored, (12_884_901_888, Some(51_539_607_552)));
        let disk_sample: (f64, String) = sqlx::query_as(
            "SELECT value, received_at FROM node_metric_samples WHERE node_id=$1 AND metric='data_directory_percent'",
        )
        .bind(report.nodes[0].node_id.to_string())
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(disk_sample.0, 25.0);
        assert!(!disk_sample.1.is_empty());
        let host_network_samples: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM host_metric_samples WHERE agent_id=$1 AND metric IN ('network_rx_bytes_per_sec', 'network_tx_bytes_per_sec')",
        )
        .bind(&agent_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(host_network_samples, 2);

        report.report_sequence += 1;
        report.report_id = "0195f2a1-0090-4090-8090-000000000090".parse().unwrap();
        report.nodes[0].data_directory_size_bytes = Some(ComponentObservation {
            status: ComponentStatus::Error,
            attempted_at: Some(observed_at),
            latest_observed_at: None,
            received_at: None,
            state_revision: 2,
            value_revision: 1,
            latest: None,
            error: Some(platpulse_core::BoundedError {
                code: "data_directory_scan_failed".to_owned(),
                message: "PlatON data directory could not be measured".to_owned(),
            }),
        });
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        let stored: i64 = sqlx::query_scalar(
            "SELECT size_bytes FROM current_node_data_directory_observations WHERE node_id=$1",
        )
        .bind(report.nodes[0].node_id.to_string())
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(stored, 12_884_901_888);

        report.report_sequence += 1;
        report.report_id = "0195f2a1-0091-4091-8091-000000000091".parse().unwrap();
        report.nodes[0].data_directory_size_bytes = None;
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        let stored: i64 = sqlx::query_scalar(
            "SELECT size_bytes FROM current_node_data_directory_observations WHERE node_id=$1",
        )
        .bind(report.nodes[0].node_id.to_string())
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(stored, 12_884_901_888);
    }

    /// Issue #213: the series ledger counts what the series observed. A
    /// restated delivery — the same observation arriving again, including a
    /// carried last-good — is not a new observation, and a restated value that
    /// really did change is counted as a correction instead.
    #[tokio::test]
    pub(super) async fn replay_and_correction_never_inflate_the_series_observation_count() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut report = report_near_now();
        let node_id = report.nodes[0].node_id.to_string();
        let observed_at = report.generated_at;
        report.nodes[0].data_directory_size_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(observed_at),
            latest_observed_at: Some(observed_at),
            received_at: None,
            state_revision: 1,
            value_revision: 1,
            latest: Some(12_884_901_888),
            error: None,
        });
        report.nodes[0].data_directory_capacity_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(observed_at),
            latest_observed_at: Some(observed_at),
            received_at: None,
            state_revision: 1,
            value_revision: 1,
            latest: Some(51_539_607_552),
            error: None,
        });
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(
            metric_ledger(state.db().pool(), &node_id, "data_directory_percent").await,
            (1, 0, 0)
        );

        // The same observation delivered again in a new Report: the value is
        // already stored, so this is a replay and not a second observation.
        report.report_sequence += 1;
        report.report_id = "0195f2a1-0092-4092-8092-000000000092".parse().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(
            metric_ledger(state.db().pool(), &node_id, "data_directory_percent").await,
            (1, 1, 0)
        );
        let stored_series: (String, String) = sqlx::query_as(
            "SELECT first_observed_at, last_observed_at FROM node_metric_series_state WHERE node_id = $1 AND metric = 'data_directory_percent'",
        )
        .bind(&node_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(stored_series.0, observed_at.to_string());
        assert_eq!(stored_series.1, observed_at.to_string());

        // The same instant observed with a different value is a correction: it
        // rewrites the sample without inventing an observation or advancing the
        // series clock.
        report.report_sequence += 1;
        report.report_id = "0195f2a1-0093-4093-8093-000000000093".parse().unwrap();
        report.nodes[0].data_directory_size_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(observed_at),
            latest_observed_at: Some(observed_at),
            received_at: None,
            state_revision: 2,
            value_revision: 2,
            latest: Some(25_769_803_776),
            error: None,
        });
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(
            metric_ledger(state.db().pool(), &node_id, "data_directory_percent").await,
            (1, 1, 1)
        );

        // A genuinely newer observation is the only thing that advances the
        // count and the series clock.
        let later: platpulse_core::Rfc3339 =
            format_rfc3339(observed_at.as_datetime() + time::Duration::minutes(5))
                .parse()
                .unwrap();
        report.report_sequence += 1;
        report.report_id = "0195f2a1-0094-4094-8094-000000000094".parse().unwrap();
        report.nodes[0].data_directory_size_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(later),
            latest_observed_at: Some(later),
            received_at: None,
            state_revision: 3,
            value_revision: 3,
            latest: Some(12_884_901_888),
            error: None,
        });
        report.nodes[0].data_directory_capacity_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(later),
            latest_observed_at: Some(later),
            received_at: None,
            state_revision: 3,
            value_revision: 3,
            latest: Some(51_539_607_552),
            error: None,
        });
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(
            metric_ledger(state.db().pool(), &node_id, "data_directory_percent").await,
            (2, 1, 1)
        );
        let samples: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM node_metric_samples WHERE node_id = $1 AND metric = 'data_directory_percent'",
        )
        .bind(&node_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(samples, 2, "a replay must not add a second sample row");
        let last_observed: String = sqlx::query_scalar(
            "SELECT last_observed_at FROM node_metric_series_state WHERE node_id = $1 AND metric = 'data_directory_percent'",
        )
        .bind(&node_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(last_observed, later.to_string());
    }

    /// The scenario the review raised: an observation is retained, released by a
    /// cleanup, and then the Operator widens the retention window past it. Its
    /// row is gone from the sample table, so the only evidence that can keep a
    /// carried copy from being counted a second time is the series'
    /// released-before floor, and that floor has to survive a restart.
    #[tokio::test]
    pub(super) async fn a_retention_widening_cannot_recount_an_observation_it_released() {
        let (dir, state, agent_id) = state_with_agent().await;
        let mut report = report_near_now();
        let node_id = report.nodes[0].node_id.to_string();
        let observed_at = report.generated_at;
        report.nodes[0].data_directory_size_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(observed_at),
            latest_observed_at: Some(observed_at),
            received_at: None,
            state_revision: 1,
            value_revision: 1,
            latest: Some(12_884_901_888),
            error: None,
        });
        report.nodes[0].data_directory_capacity_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(observed_at),
            latest_observed_at: Some(observed_at),
            received_at: None,
            state_revision: 1,
            value_revision: 1,
            latest: Some(51_539_607_552),
            error: None,
        });
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(
            metric_ledger(state.db().pool(), &node_id, "data_directory_percent").await,
            (1, 0, 0)
        );

        // Time passes. The cleanup runs with a clock far enough ahead that the
        // real one-day cutoff reaches the stored observation: it releases the
        // row and stamps the series with the cutoff it applied.
        let released_at = now_utc() + time::Duration::days(2);
        let removed = crate::metric_history::release_expired(state.db().pool(), released_at)
            .await
            .unwrap();
        assert!(removed >= 1, "the cleanup released the stored observation");
        let released_before: String = sqlx::query_scalar(
            "SELECT released_before FROM node_metric_series_state WHERE node_id = $1 AND metric = 'data_directory_percent'",
        )
        .bind(&node_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert!(
            released_before.as_str() > observed_at.to_string().as_str(),
            "the series is stamped with a cutoff the released observation is below: {released_before}"
        );

        // The Operator then widens the window to two days. The observation is
        // inside the widened window again while its row is gone, so the current
        // cutoff on its own would call the carried copy a brand new observation.
        sqlx::query(
            "UPDATE retention_policies SET retention_days = 2 WHERE family = 'raw_metric_sample'",
        )
        .execute(state.db().pool())
        .await
        .unwrap();

        // Restart: the floor is durable evidence, not a memory of this process.
        // The old Server has to let go of the file first, exactly as a restart
        // would.
        state.db().pool().close().await;
        drop(state);
        let state = restart(&dir).await;
        let after_restart: String = sqlx::query_scalar(
            "SELECT released_before FROM node_metric_series_state WHERE node_id = $1 AND metric = 'data_directory_percent'",
        )
        .bind(&node_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(after_restart, released_before);

        // The Agent carries its last good reading in a new Report. It is the
        // observation that was already counted, so it is a replay: the lifetime
        // count does not move, and no row comes back for it. Recreating the row
        // would restamp receipt evidence for an instant the Server released on
        // purpose, and a carry of adjacent expired instants would rebuild an
        // interval the retention window deliberately stopped holding.
        report.report_sequence += 1;
        report.report_id = "0195f2a1-0095-4095-8095-000000000095".parse().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(
            metric_ledger(state.db().pool(), &node_id, "data_directory_percent").await,
            (1, 1, 0)
        );
        let samples: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM node_metric_samples WHERE node_id = $1 AND metric = 'data_directory_percent'",
        )
        .bind(&node_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(
            samples, 0,
            "a replay never writes a row back, however wide the window is: the count of observations is what a replay must never move"
        );
    }

    /// The reviewer's second scenario: the very first observation of a series is
    /// older than the raw window, so it is counted while no row can answer for
    /// it. Counting it is what leaves an evidence floor behind; without that
    /// floor a later widening of the window over the same instant would turn the
    /// Agent's carried last good reading into a brand new observation.
    #[tokio::test]
    pub(super) async fn an_observation_counted_below_the_window_is_not_recounted_by_a_widening() {
        let (dir, state, agent_id) = state_with_agent().await;
        let mut report = report_near_now();
        let node_id = report.nodes[0].node_id.to_string();
        // Forty hours back: outside the one-day window, inside a two-day one.
        let observed_at = format_rfc3339(now_utc() - time::Duration::hours(40));
        report.generated_at = observed_at.parse().unwrap();
        report.nodes[0].data_directory_size_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(report.generated_at),
            latest_observed_at: Some(report.generated_at),
            received_at: None,
            state_revision: 1,
            value_revision: 1,
            latest: Some(12_884_901_888),
            error: None,
        });
        report.nodes[0].data_directory_capacity_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(report.generated_at),
            latest_observed_at: Some(report.generated_at),
            received_at: None,
            state_revision: 1,
            value_revision: 1,
            latest: Some(51_539_607_552),
            error: None,
        });
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(
            metric_ledger(state.db().pool(), &node_id, "data_directory_percent").await,
            (1, 0, 0),
            "the first observation of a series is counted even though the window cannot hold it"
        );
        let samples: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM node_metric_samples WHERE node_id = $1 AND metric = 'data_directory_percent'",
        )
        .bind(&node_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(samples, 0, "and no row can answer for it");
        let floor: String = sqlx::query_scalar(
            "SELECT released_before FROM node_metric_series_state WHERE node_id = $1 AND metric = 'data_directory_percent'",
        )
        .bind(&node_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert!(
            floor.as_str() > observed_at.as_str(),
            "counting an observation nothing holds leaves an evidence floor above it: {floor}"
        );

        // The Operator widens the window past the instant. Its row never comes
        // back, so the floor is the only thing that can refuse a second count.
        sqlx::query(
            "UPDATE retention_policies SET retention_days = 2 WHERE family = 'raw_metric_sample'",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        // Restart: the floor is durable evidence, not a memory of this process.
        state.db().pool().close().await;
        drop(state);
        let state = restart(&dir).await;

        report.report_sequence += 1;
        report.report_id = "0195f2a1-0096-4096-8096-000000000096".parse().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(
            metric_ledger(state.db().pool(), &node_id, "data_directory_percent").await,
            (1, 1, 0),
            "the widened window reads the carried instant again, it does not count it again"
        );
    }

    pub(super) async fn metric_ledger(
        pool: &sqlx::AnyPool,
        node_id: &str,
        metric: &str,
    ) -> (i64, i64, i64) {
        sqlx::query_as(
            "SELECT observation_count, replayed_count, corrected_count FROM node_metric_series_state WHERE node_id = $1 AND metric = $2",
        )
        .bind(node_id)
        .bind(metric)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    pub(super) async fn admin_agent_json(state: &AppState, agent_id: &str) -> serde_json::Value {
        let response = crate::http::admin::admin_agent_detail(
            State(state.clone()),
            axum::extract::Path(agent_id.to_owned()),
            Extension(crate::http::AuthenticatedSession(
                crate::auth::SessionInfo {
                    session_id: "session".to_owned(),
                    user_id: "owner".to_owned(),
                    username: "owner".to_owned(),
                    role: "owner".to_owned(),
                    created_at: crate::auth::now_utc(),
                    last_seen_at: crate::auth::now_utc(),
                    expires_at: crate::auth::now_utc(),
                    csrf_token: "csrf".to_owned(),
                },
            )),
            Extension(RequestId(Arc::from("test-request"))),
        )
        .await;
        body_json(response).await
    }

    pub(super) fn disabled_process()
    -> ComponentObservation<platpulse_core::observation::ProcessCurrent> {
        ComponentObservation {
            status: ComponentStatus::Disabled,
            attempted_at: None,
            latest_observed_at: None,
            received_at: None,
            state_revision: 1,
            value_revision: 0,
            latest: None,
            error: None,
        }
    }

    #[tokio::test]
    pub(super) async fn supervisor_process_selector_projects_real_values_and_keeps_last_good() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut report: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let node_id = report.inventory.nodes[0].node_id.to_string();
        report.inventory.nodes[0].process = Some(platpulse_core::ProcessSelector::Supervisor {
            program: "validators:platon-validator-a".into(),
        });
        report.agent_capabilities = vec![platpulse_core::AgentCapability::ProcessSupervisor];
        let observed_at = report.generated_at;
        report.nodes[0].process = ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some(observed_at),
            latest_observed_at: Some(observed_at),
            received_at: None,
            state_revision: 1,
            value_revision: 1,
            latest: Some(platpulse_core::observation::ProcessCurrent {
                pid: 4242,
                started_at: observed_at,
                cpu_percent: 12.5,
                memory_bytes: 268_435_456,
                uptime_ms: 86_400_000,
            }),
            error: None,
        };
        report.validate().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;

        // Ingestion persisted the supervisor observation before projection.
        let stored: (i64, f64, i64, i64) = sqlx::query_as(
            "SELECT pid, cpu_percent, memory_bytes, uptime_ms FROM current_node_process_observations WHERE node_id=$1",
        )
        .bind(&node_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(stored, (4242, 12.5, 268_435_456, 86_400_000));

        // Public and Admin both render real values instead of Unknown.
        let public = public_home_node(&state, &node_id).await;
        assert_eq!(public["processState"], "ok");
        assert_eq!(public["processCpuPercent"], 12.5);
        assert_eq!(public["processUptimeMs"], 86_400_000);
        assert_eq!(public["processStartedAt"], observed_at.to_string());
        assert!(public["processMemoryPercent"].as_f64().unwrap() > 0.0);
        let admin = admin_agent_json(&state, &agent_id).await;
        let process = &admin["nodes"][0]["process"];
        assert_eq!(process["state"], "ok");
        assert_eq!(process["pid"], 4242);
        assert_eq!(process["cpu_percent"], 12.5);
        assert_eq!(process["uptime_ms"], 86_400_000);

        // A failed collection keeps the last-good value with an explicit error.
        report.report_sequence += 1;
        report.report_id = "0195f2a1-0091-4091-8091-000000000091".parse().unwrap();
        report.nodes[0].process = ComponentObservation {
            status: ComponentStatus::Error,
            attempted_at: Some(observed_at),
            latest_observed_at: None,
            received_at: None,
            state_revision: 2,
            value_revision: 1,
            latest: None,
            error: Some(platpulse_core::BoundedError {
                code: "process_selector_error".into(),
                message: "supervisor control command failed".into(),
            }),
        };
        report.validate().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;

        let public = public_home_node(&state, &node_id).await;
        assert_eq!(public["processState"], "error");
        assert_eq!(public["processCpuPercent"], 12.5);
        assert_eq!(public["processUptimeMs"], 86_400_000);
        let admin = admin_agent_json(&state, &agent_id).await;
        let process = &admin["nodes"][0]["process"];
        assert_eq!(process["state"], "error");
        assert_eq!(process["error_code"], "process_selector_error");
        assert_eq!(process["cpu_percent"], 12.5);

        // A Node with no selector stays Disabled: unknown is never rendered as 0.
        let second_id = "0195f2a1-0015-4015-8015-000000000015".parse().unwrap();
        let mut second = report.inventory.nodes[0].clone();
        second.node_id = second_id;
        second.rpc_endpoint = "ws://127.0.0.1:6791".parse().unwrap();
        second.process = None;
        report.inventory.nodes.push(second);
        report.inventory.revision = 2;
        report.report_sequence += 1;
        report.report_id = "0195f2a1-0092-4092-8092-000000000092".parse().unwrap();
        let mut second_obs = report.nodes[0].clone();
        second_obs.node_id = second_id;
        second_obs.process = disabled_process();
        report.nodes.push(second_obs);
        report.validate().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;

        let public = public_home_node(&state, &second_id.to_string()).await;
        assert_eq!(public["processState"], "disabled");
        assert!(public["processCpuPercent"].is_null());
        assert!(public["processUptimeMs"].is_null());
        let admin = admin_agent_json(&state, &agent_id).await;
        let second_diagnostic = admin["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["node_id"] == second_id.to_string())
            .unwrap();
        assert_eq!(second_diagnostic["process"]["state"], "disabled");
        assert!(second_diagnostic["process"]["pid"].is_null());
        assert!(second_diagnostic["process"]["cpu_percent"].is_null());
    }

    #[tokio::test]
    pub(super) async fn two_node_inventory_keeps_host_scoped_once_and_nodes_separate() {
        let (_dir, state, agent_id) = state_with_agent().await;
        create_network(
            state.db(),
            "platon-testnet",
            "PlatON Testnet",
            "0x0000000000000000000000000000000000000000000000000000000000000002",
            210426,
            210426,
            "lat",
        )
        .await
        .unwrap();
        let mut report: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let first_node = report.inventory.nodes[0].clone();
        let first_observation = report.nodes[0].clone();
        let second_id = "0195f2a1-0015-4015-8015-000000000015".parse().unwrap();
        let mut second_node = first_node;
        second_node.node_id = second_id;
        second_node.network_key = "platon-testnet".parse().unwrap();
        second_node.rpc_endpoint = "ws://127.0.0.1:6791".parse().unwrap();
        let mut second_observation = first_observation;
        second_observation.node_id = second_id;
        second_observation
            .chain
            .rpc
            .latest
            .as_mut()
            .unwrap()
            .client_version = "fake-platon/testnet".to_owned();
        report.inventory.nodes.push(second_node);
        report.nodes.push(second_observation);
        report.report_id = "0195f2a1-0013-4013-8013-000000000015".parse().unwrap();
        report.validate().unwrap();
        let receipt = submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(receipt.disposition, ReceiptDisposition::Accepted);
        assert_eq!(receipt.nodes.len(), 2);
        let node_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nodes WHERE agent_id = $1")
            .bind(&agent_id)
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(node_count, 2);
        let host_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM current_host_observations WHERE agent_id = $1",
        )
        .bind(&agent_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(host_count, 1);
        let node_rpc_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM component_status WHERE agent_id = $1 AND scope = 'node' AND component_key = 'rpc'",
        )
        .bind(&agent_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(node_rpc_count, 2);
        let node_identity_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM component_status WHERE agent_id = $1 AND scope = 'node' AND component_key = 'network_identity'",
        )
        .bind(&agent_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(
            node_identity_count, 2,
            "accepted Network Identity observations use the stable snake_case component key"
        );
        let clients: Vec<String> = sqlx::query_scalar(
            "SELECT rpc_client_version FROM current_node_chain_observations ORDER BY node_id",
        )
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert_eq!(
            clients,
            vec![
                "PlatON/v1.4.0-unstable/linux-amd64/go1.21.1",
                "fake-platon/testnet"
            ]
        );
    }

    #[tokio::test]
    pub(super) async fn accepted_empty_inventory_retires_omitted_node() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let original: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&original).unwrap()).await;
        let mut empty = original;
        empty.report_sequence = 2;
        empty.report_id = "0195f2a1-0013-4013-8013-000000000099".parse().unwrap();
        empty.inventory.revision = 2;
        empty.inventory.nodes.clear();
        empty.nodes.clear();
        submit(&state, &agent_id, serde_json::to_vec(&empty).unwrap()).await;
        let lifecycle: String =
            sqlx::query_scalar("SELECT lifecycle FROM nodes WHERE node_id = $1")
                .bind("0195f2a1-0014-4014-8014-000000000014")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(lifecycle, "retired");
        assert!(
            state
                .public_realtime()
                .pending_events()
                .iter()
                .find(|event| event.wire_resource() == "node" && event.resource_id.is_none())
                .is_some_and(|event| event.revision == event.event_id && event.revision > 0)
        );

        let mut stale = empty.clone();
        stale.report_sequence = 3;
        stale.report_id = "0195f2a1-0013-4013-8013-000000000098".parse().unwrap();
        stale.inventory.revision = 1;
        let stale_receipt = submit(&state, &agent_id, serde_json::to_vec(&stale).unwrap()).await;
        assert_eq!(stale_receipt.disposition, ReceiptDisposition::Rejected);
        assert_eq!(
            stale_receipt.rejections[0].code,
            platpulse_core::RejectionCode::InventoryRevisionConflict
        );

        let mut restored: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        restored.report_sequence = 4;
        restored.report_id = "0195f2a1-0013-4013-8013-000000000100".parse().unwrap();
        restored.inventory.revision = 3;
        submit(&state, &agent_id, serde_json::to_vec(&restored).unwrap()).await;
        let lifecycle: String =
            sqlx::query_scalar("SELECT lifecycle FROM nodes WHERE node_id = $1")
                .bind("0195f2a1-0014-4014-8014-000000000014")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(lifecycle, "active");
    }

    #[tokio::test]
    pub(super) async fn current_head_regresses_without_rewriting_history_and_restart_preserves_state()
     {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut first: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let node_id = first.inventory.nodes[0].node_id;
        first.nodes[0]
            .chain
            .sync
            .latest
            .as_mut()
            .unwrap()
            .current_block = 100;
        first.nodes[0]
            .chain
            .sync
            .latest
            .as_mut()
            .unwrap()
            .highest_block = 100;
        first.report_id = "0195f2a1-0013-4013-8013-000000000104".parse().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&first).unwrap()).await;
        // A below-high-water episode is already underway: a real resync lasts
        // far longer than the grace window, so the regression is classified as
        // resyncing rather than a transient poll/subscription skew.
        sqlx::query("UPDATE block_history_state SET historical_high_watermark=100, cumulative_block_count=4, resync_started_at='2026-08-12T08:00:00Z' WHERE node_id=$1")
            .bind(node_id.to_string()).execute(state.db().pool()).await.unwrap();
        let mut replay = first.clone();
        replay.report_sequence = 2;
        replay.report_id = "0195f2a1-0013-4013-8013-000000000105".parse().unwrap();
        replay.nodes[0]
            .chain
            .sync
            .latest
            .as_mut()
            .unwrap()
            .current_block = 4;
        replay.nodes[0]
            .chain
            .sync
            .latest
            .as_mut()
            .unwrap()
            .highest_block = 4;
        submit(&state, &agent_id, serde_json::to_vec(&replay).unwrap()).await;
        let current: i64 =
            sqlx::query_scalar("SELECT current_head FROM block_history_state WHERE node_id=$1")
                .bind(node_id.to_string())
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        let high: i64 = sqlx::query_scalar(
            "SELECT historical_high_watermark FROM block_history_state WHERE node_id=$1",
        )
        .bind(node_id.to_string())
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        let cumulative: i64 = sqlx::query_scalar(
            "SELECT cumulative_block_count FROM block_history_state WHERE node_id=$1",
        )
        .bind(node_id.to_string())
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        let state_name: String =
            sqlx::query_scalar("SELECT resync_state FROM block_history_state WHERE node_id=$1")
                .bind(node_id.to_string())
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(current, 4);
        assert_eq!(high, 100);
        assert_eq!(cumulative, 4);
        assert_eq!(state_name, "resyncing");
        // The restart asks for the same directory, so the shared helper hands
        // back the same database on either Storage Backend (ADR 0013).
        // A restart is a new process: the previous connection is gone before
        // the next one opens. The Server holds exclusive locking, so the
        // AppState-owned pool must be closed here to model that.
        state.db().close().await;
        let reopened = crate::test_support::test_database_in(_dir.path()).await;
        let persisted: (i64, i64, String) = sqlx::query_as("SELECT current_head, historical_high_watermark, resync_state FROM block_history_state WHERE node_id=$1").bind(node_id.to_string()).fetch_one(reopened.pool()).await.unwrap();
        assert_eq!(persisted, (4, 100, "resyncing".to_owned()));
    }

    #[tokio::test]
    pub(super) async fn transient_below_high_water_sample_does_not_flap_resync() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut first: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let node_id = first.inventory.nodes[0].node_id;
        first.nodes[0]
            .chain
            .sync
            .latest
            .as_mut()
            .unwrap()
            .current_block = 100;
        first.nodes[0]
            .chain
            .sync
            .latest
            .as_mut()
            .unwrap()
            .highest_block = 100;
        first.report_id = "0195f2a1-0013-4013-8013-000000000204".parse().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&first).unwrap()).await;
        sqlx::query("UPDATE block_history_state SET historical_high_watermark=100, cumulative_block_count=4 WHERE node_id=$1")
            .bind(node_id.to_string()).execute(state.db().pool()).await.unwrap();

        // The subscription observed a block that the polled Chain Head had not
        // returned yet. That is observation skew, not a resync, and a healthy
        // Node must not flap on it.
        let mut replay = first.clone();
        replay.report_sequence = 2;
        replay.report_id = "0195f2a1-0013-4013-8013-000000000205".parse().unwrap();
        replay.nodes[0]
            .chain
            .sync
            .latest
            .as_mut()
            .unwrap()
            .current_block = 4;
        replay.nodes[0]
            .chain
            .sync
            .latest
            .as_mut()
            .unwrap()
            .highest_block = 4;
        submit(&state, &agent_id, serde_json::to_vec(&replay).unwrap()).await;

        let (state_name, episode_started_at, progress_at): (
            String,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT resync_state, resync_started_at, resync_last_progress_at FROM block_history_state WHERE node_id=$1",
        )
        .bind(node_id.to_string())
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(state_name, "normal");
        assert!(
            episode_started_at.is_some(),
            "a below-high-water sample still opens an episode clock"
        );
        assert_eq!(
            progress_at.as_deref(),
            Some("2026-08-12T09:00:00Z"),
            "a regressed head must not advance the last-progress time"
        );
    }

    #[tokio::test]
    pub(super) async fn sustained_below_high_water_marks_resyncing_and_catch_up_clears_it() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut base: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let node_id = base.inventory.nodes[0].node_id;
        base.nodes[0]
            .chain
            .sync
            .latest
            .as_mut()
            .unwrap()
            .current_block = 100;
        base.nodes[0]
            .chain
            .sync
            .latest
            .as_mut()
            .unwrap()
            .highest_block = 100;
        base.report_id = "0195f2a1-0013-4013-8013-000000000304".parse().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&base).unwrap()).await;
        sqlx::query("UPDATE block_history_state SET historical_high_watermark=100, cumulative_block_count=4 WHERE node_id=$1")
            .bind(node_id.to_string()).execute(state.db().pool()).await.unwrap();

        let body = |sequence: u64, report_id: &str, head: u64| {
            let mut report = base.clone();
            report.report_sequence = sequence;
            report.report_id = report_id.parse().unwrap();
            report.nodes[0]
                .chain
                .sync
                .latest
                .as_mut()
                .unwrap()
                .current_block = head;
            report.nodes[0]
                .chain
                .sync
                .latest
                .as_mut()
                .unwrap()
                .highest_block = head;
            serde_json::to_vec(&report).unwrap()
        };

        // First below-high-water report: the episode opens but stays normal.
        submit(
            &state,
            &agent_id,
            body(2, "0195f2a1-0013-4013-8013-000000000305", 4),
        )
        .await;
        // Age the episode past the grace window, then report the same head.
        sqlx::query("UPDATE block_history_state SET resync_started_at='2026-08-12T08:00:00Z' WHERE node_id=$1")
            .bind(node_id.to_string()).execute(state.db().pool()).await.unwrap();
        submit(
            &state,
            &agent_id,
            body(3, "0195f2a1-0013-4013-8013-000000000306", 4),
        )
        .await;
        let state_name: String =
            sqlx::query_scalar("SELECT resync_state FROM block_history_state WHERE node_id=$1")
                .bind(node_id.to_string())
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(state_name, "resyncing");

        // Re-reaching the high-water mark clears the episode.
        submit(
            &state,
            &agent_id,
            body(4, "0195f2a1-0013-4013-8013-000000000307", 101),
        )
        .await;
        let cleared: (String, Option<String>) = sqlx::query_as(
            "SELECT resync_state, resync_started_at FROM block_history_state WHERE node_id=$1",
        )
        .bind(node_id.to_string())
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(cleared, ("normal".to_owned(), None));
    }

    #[tokio::test]
    pub(super) async fn failed_node_keeps_host_and_other_node_projection() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut report: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let second_id = "0195f2a1-0015-4015-8015-000000000015".parse().unwrap();
        let mut second = report.inventory.nodes[0].clone();
        second.node_id = second_id;
        second.rpc_endpoint = "ws://127.0.0.1:6791".parse().unwrap();
        report.inventory.nodes.push(second);
        let mut second_obs = report.nodes[0].clone();
        second_obs.node_id = second_id;
        second_obs.chain.rpc.latest.as_mut().unwrap().client_version = "other".into();
        report.nodes.push(second_obs);
        report.report_id = "0195f2a1-0013-4013-8013-000000000102".parse().unwrap();
        report.validate().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        let mut failed = report.clone();
        failed.report_sequence = 2;
        failed.report_id = "0195f2a1-0013-4013-8013-000000000103".parse().unwrap();
        failed.nodes[0].chain.rpc.status = ComponentStatus::Error;
        failed.nodes[0].chain.rpc.latest = None;
        failed.nodes[0].chain.rpc.latest_observed_at = None;
        failed.nodes[0].chain.rpc.value_revision = 0;
        failed.nodes[0].chain.rpc.error = Some(platpulse_core::component::BoundedError {
            code: "rpc_unreachable".into(),
            message: "RPC probe failed".into(),
        });
        failed.validate().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&failed).unwrap()).await;
        let client: String = sqlx::query_scalar(
            "SELECT rpc_client_version FROM current_node_chain_observations WHERE node_id = $1",
        )
        .bind(second_id.to_string())
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(client, "other");
        let memory: i64 = sqlx::query_scalar(
            "SELECT memory_used_bytes FROM current_host_observations WHERE agent_id = $1",
        )
        .bind(&agent_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(memory, 4_294_967_296);
        let state: String = sqlx::query_scalar(
            "SELECT state FROM component_status WHERE node_id = $1 AND component_key = 'rpc'",
        )
        .bind("0195f2a1-0014-4014-8014-000000000014")
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(state, "error");
    }

    #[tokio::test]
    pub(super) async fn missing_spool_and_sync_latest_preserve_last_good_diagnostics_and_head() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut initial = report_near_now();
        let node_id = initial.nodes[0].node_id.to_string();
        let sync_observed_at = initial.nodes[0].chain.sync.latest_observed_at.unwrap();
        let expected_head = initial.nodes[0].chain.sync.latest.unwrap().current_block as i64;
        initial.host.clock_skew.latest = Some(0);
        initial.host.spool.latest = Some(platpulse_core::observation::SpoolDiagnostics {
            queued_bytes: 128,
            queued_reports: 2,
            oldest_queued_age_ms: 500,
            dropped_reports: 1,
            dropped_samples: 3,
            in_flight: Some(false),
            last_delivery_error: None,
            last_delivery_at: None,
            capacity_bytes: Some(4096),
            max_age_seconds: Some(3600),
            dropped_sequence_range: Some((1, 2)),
            dropped_time_range: None,
            dropped_height_range: Some((10, 20)),
            pending_history_gaps: Some(1),
            report_too_large: Some(false),
            store_fatal: Some(false),
            store_error: Some("spool error".into()),
            shutdown_state: None,
            shutdown_started_at: None,
            shutdown_deadline_at: None,
            shutdown_finished_at: None,
            shutdown_unresolved_range: None,
            shutdown_last_error: None,
            shutdown_forced: None,
            shutdown_report_id: None,
        });
        initial.validate().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&initial).unwrap()).await;

        let initial_head_row: (Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT current_head, observation_at FROM block_history_state WHERE node_id=$1",
        )
        .bind(&node_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(
            initial_head_row,
            (Some(expected_head), Some(sync_observed_at.to_string()))
        );

        let mut degraded = initial.clone();
        degraded.report_sequence = 2;
        degraded.report_id = "0195f2a1-0013-4013-8013-000000000310".parse().unwrap();
        let later = crate::auth::format_rfc3339(
            initial.generated_at.as_datetime() + time::Duration::minutes(5),
        )
        .parse()
        .unwrap();
        degraded.generated_at = later;
        degraded.host.spool.status = ComponentStatus::Error;
        degraded.host.spool.attempted_at = Some(later);
        degraded.host.spool.latest_observed_at = None;
        degraded.host.spool.latest = None;
        degraded.host.spool.error = Some(platpulse_core::component::BoundedError {
            code: "spool_unavailable".into(),
            message: "spool read failed".into(),
        });
        degraded.nodes[0].chain.sync.status = ComponentStatus::Error;
        degraded.nodes[0].chain.sync.attempted_at = Some(later);
        degraded.nodes[0].chain.sync.latest_observed_at = None;
        degraded.nodes[0].chain.sync.latest = None;
        degraded.nodes[0].chain.sync.error = Some(platpulse_core::component::BoundedError {
            code: "sync_unavailable".into(),
            message: "sync probe failed".into(),
        });
        // Keep another chain component present so the chain projection branch runs.
        degraded.nodes[0].chain.rpc.attempted_at = Some(later);
        degraded.nodes[0].chain.rpc.latest_observed_at = Some(later);
        degraded.validate().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&degraded).unwrap()).await;

        let spool_row: (Option<i64>, Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT max_bytes, dropped_sequence_from, store_error FROM agent_spool_diagnostics WHERE agent_id=$1",
        )
        .bind(&agent_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(
            spool_row,
            (Some(4096), Some(1), Some("spool error".to_owned())),
            "missing host.spool.latest must preserve last-good agent_spool_diagnostics"
        );

        let head_row: (Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT current_head, observation_at FROM block_history_state WHERE node_id=$1",
        )
        .bind(&node_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(
            head_row,
            (Some(expected_head), Some(sync_observed_at.to_string())),
            "missing sync.latest must preserve last-good current_head and observation_at"
        );
    }

    #[tokio::test]
    pub(super) async fn unchanged_rpc_namespaces_and_methods_are_not_rewritten() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut report = report_near_now();
        let node_id = report.nodes[0].node_id.to_string();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;

        let sentinel = "2020-01-01T00:00:00Z";
        sqlx::query("UPDATE current_node_rpc_namespaces SET updated_at = $1 WHERE node_id = $2")
            .bind(sentinel)
            .bind(&node_id)
            .execute(state.db().pool())
            .await
            .unwrap();
        sqlx::query("UPDATE current_node_rpc_methods SET updated_at = $1 WHERE node_id = $2")
            .bind(sentinel)
            .bind(&node_id)
            .execute(state.db().pool())
            .await
            .unwrap();

        // Identical RPC surface on the next report must skip DELETE+INSERT.
        report.report_sequence += 1;
        report.report_id = "0195f2a1-0099-4099-8099-000000000099".parse().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        let ns_stamps: Vec<String> = sqlx::query_scalar(
            "SELECT updated_at FROM current_node_rpc_namespaces WHERE node_id = $1",
        )
        .bind(&node_id)
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert!(
            !ns_stamps.is_empty() && ns_stamps.iter().all(|s| s == sentinel),
            "unchanged namespaces must keep their sentinel updated_at, got {ns_stamps:?}"
        );
        let method_stamps: Vec<String> = sqlx::query_scalar(
            "SELECT updated_at FROM current_node_rpc_methods WHERE node_id = $1",
        )
        .bind(&node_id)
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert!(
            !method_stamps.is_empty() && method_stamps.iter().all(|s| s == sentinel),
            "unchanged methods must keep their sentinel updated_at, got {method_stamps:?}"
        );

        // Changing a method rewrites the methods table while leaving namespaces untouched.
        report.report_sequence += 1;
        report.report_id = "0195f2a1-009a-409a-809a-00000000009a".parse().unwrap();
        if let Some(rpc) = report.nodes[0].chain.rpc.latest.as_mut() {
            rpc.methods.push("platon_newMethod".to_owned());
        }
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        let ns_after: Vec<String> = sqlx::query_scalar(
            "SELECT updated_at FROM current_node_rpc_namespaces WHERE node_id = $1",
        )
        .bind(&node_id)
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert!(
            ns_after.iter().all(|s| s == sentinel),
            "unchanged namespaces must remain untouched when only methods change"
        );
        let methods_after: Vec<String> = sqlx::query_scalar(
            "SELECT method FROM current_node_rpc_methods WHERE node_id = $1 ORDER BY method",
        )
        .bind(&node_id)
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert!(methods_after.iter().any(|m| m == "platon_newMethod"));
        let method_stamps_after: Vec<String> = sqlx::query_scalar(
            "SELECT updated_at FROM current_node_rpc_methods WHERE node_id = $1",
        )
        .bind(&node_id)
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert!(
            method_stamps_after.iter().all(|s| s != sentinel),
            "changed methods must be rewritten with the new updated_at"
        );
    }

    #[test]
    fn component_storage_key_matches_legacy_debug_lowercase() {
        let all = [
            ComponentKey::CpuPercent,
            ComponentKey::Memory,
            ComponentKey::Load,
            ComponentKey::Disk,
            ComponentKey::NetworkThroughput,
            ComponentKey::ClockSkew,
            ComponentKey::Spool,
            ComponentKey::Process,
            ComponentKey::DataDirectorySizeBytes,
            ComponentKey::DataDirectoryCapacityBytes,
            ComponentKey::Rpc,
            ComponentKey::Sync,
            ComponentKey::Consensus,
            ComponentKey::NetworkIdentity,
            ComponentKey::StaticMetadata,
            ComponentKey::Peers,
        ];
        for key in all {
            let expected = match key {
                ComponentKey::NetworkIdentity => "network_identity".to_owned(),
                other => format!("{other:?}").to_lowercase(),
            };
            assert_eq!(super::component_storage_key(key), expected);
        }
    }
}
