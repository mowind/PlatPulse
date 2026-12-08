//! Minimal one-shot collection pipeline for the first Agent vertical slice.
//!
//! The collector samples Host state once, queries each configured Node through
//! its own injected RPC adapter call, builds a complete AgentReport, and
//! stores the immutable bytes before any sender can deliver them. The adapter
//! is deliberately injected so production transports and scripted RPC fakes
//! use the same report-building path.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use platpulse_core::WireError;
use platpulse_core::block::BlockSummary;
use platpulse_core::component::{BoundedError, ComponentObservation, ComponentStatus};
use platpulse_core::envelope::BLOCK_TIMESTAMP_FIELD;
use platpulse_core::identity::{AgentId, BootId, NodeId, ReportId};
use platpulse_core::inventory::{InventoryNode, NodeInventory};
use platpulse_core::network::{NetworkIdentity, RpcEndpoint};
use platpulse_core::observation::{
    ConsensusCurrent, DiskCurrent, HostObservation, LoadCurrent, MemoryCurrent,
    NodeChainObservation, NodeObservation, NodeStaticMetadata, PeerSnapshot, RpcCurrent,
    SpoolDiagnostics, SyncCurrent,
};
use platpulse_core::{
    AgentCapability, AgentReport, BootTransition, FingerprintHex, InventoryDeclaration, Rfc3339,
};
use serde::{Deserialize, Serialize};
use sysinfo::{Disks, Networks, System};
use thiserror::Error;
use time::OffsetDateTime;
use uuid::Uuid;

use tokio_util::sync::CancellationToken;

use crate::block::{
    BlockSummaryStoreError, HeadSubscription, NodeSubscriptions, WebSocketBlockTransport,
    load_block_summaries,
};
use crate::config::AgentConfig;
use crate::database::{AgentDatabaseConfig, AgentStore, AgentStoreWritePermit};
use crate::reporting::{ReportStoreError, ReportTransport};
use crate::spool::{SendBudget, Sent, send_oldest};
/// Shipped Durable Spool capacity (design §7.2, issue #273). The byte bound is
/// what actually binds during a Server outage: at roughly 33.7 KB per report
/// and 0.83 reports/s (a Host with about 60 peers at a one-second collection
/// interval) 512 MiB absorbs about 5.3 hours of reports, so the reference
/// four-hour outage does not overflow into History Gaps.
pub const MAX_SPOOL_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_SPOOL_AGE_SECONDS: u64 = 24 * 60 * 60;
/// Flush reserve for a byte capacity: three quarters of it. The single
/// definition keeps the shipped capacity and a configured one in step.
pub const fn spool_preflush_bytes(max_bytes: u64) -> u64 {
    max_bytes / 4 * 3
}

/// Flush reserve for the shipped capacity.
pub const PREFLUSH_SPOOL_BYTES: u64 = spool_preflush_bytes(MAX_SPOOL_BYTES);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolPolicy {
    pub max_bytes: u64,
    pub max_age_seconds: u64,
    pub preflush_bytes: u64,
}

impl Default for SpoolPolicy {
    fn default() -> Self {
        Self {
            max_bytes: MAX_SPOOL_BYTES,
            max_age_seconds: MAX_SPOOL_AGE_SECONDS,
            preflush_bytes: PREFLUSH_SPOOL_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpoolCleanupSummary {
    pub dropped_reports: u64,
    pub dropped_samples: u64,
    pub sequence_range: Option<(u64, u64)>,
    pub time_range: Option<(String, String)>,
    pub height_range: Option<(u64, u64)>,
    pub pending_history_gaps: u64,
}

/// Result of probing one bounded RPC component. `Unsupported` means the
/// capability was absent on this running Node; `Error` means the call failed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
pub enum ProbeValue<T> {
    Supported(T),
    Unsupported,
    Error(String),
}

/// One bounded result from the Node RPC capability/identity probe.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSnapshot {
    pub client_version: String,
    pub namespaces: Vec<String>,
    pub methods: Vec<String>,
    pub network_identity: NetworkIdentity,
    pub node_key_fingerprint: FingerprintHex,
    #[serde(default)]
    pub enode: Option<String>,
    pub sync: ProbeValue<SyncCurrent>,
    pub consensus: ProbeValue<ConsensusCurrent>,
    pub peers: ProbeValue<PeerSnapshot>,
}

/// Injected Node RPC adapter. Implementations must perform one connection
/// probe and return bounded, already-redacted values.
pub trait RpcAdapter {
    fn collect(&self, endpoint: &RpcEndpoint) -> Result<RpcSnapshot, RpcCollectError>;
}

struct PrecollectedRpcAdapter {
    snapshots: HashMap<String, Result<RpcSnapshot, String>>,
}

impl RpcAdapter for PrecollectedRpcAdapter {
    fn collect(&self, endpoint: &RpcEndpoint) -> Result<RpcSnapshot, RpcCollectError> {
        match self.snapshots.get(endpoint.as_str()) {
            Some(Ok(snapshot)) => Ok(snapshot.clone()),
            Some(Err(error)) => Err(RpcCollectError::Failed(error.clone())),
            None => Err(RpcCollectError::Failed(
                "no precollected snapshot for endpoint".to_owned(),
            )),
        }
    }
}

/// Deterministic adapter useful for scripted local fakes and integration tests.
#[derive(Debug, Clone)]
pub struct ScriptedRpcAdapter {
    snapshots: HashMap<String, RpcSnapshot>,
    failures: HashSet<String>,
}

impl ScriptedRpcAdapter {
    pub fn new(snapshot: RpcSnapshot) -> Self {
        Self {
            snapshots: HashMap::new(),
            failures: HashSet::new(),
        }
        .with_default(snapshot)
    }

    fn with_default(mut self, snapshot: RpcSnapshot) -> Self {
        self.snapshots.insert("*".to_owned(), snapshot);
        self
    }

    /// Build a deterministic multi-Node fake keyed by each Node's endpoint.
    pub fn for_nodes(nodes: impl IntoIterator<Item = (RpcEndpoint, RpcSnapshot)>) -> Self {
        Self {
            snapshots: nodes
                .into_iter()
                .map(|(endpoint, snapshot)| (endpoint.as_str().to_owned(), snapshot))
                .collect(),
            failures: HashSet::new(),
        }
    }

    /// Make one endpoint fail without affecting other endpoints.
    pub fn fail_endpoint(mut self, endpoint: &RpcEndpoint) -> Self {
        self.failures.insert(endpoint.as_str().to_owned());
        self
    }
    /// Parse one scripted snapshot from JSON.
    pub fn from_json(body: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(body).map(Self::new)
    }
}
impl RpcAdapter for ScriptedRpcAdapter {
    fn collect(&self, endpoint: &RpcEndpoint) -> Result<RpcSnapshot, RpcCollectError> {
        let key = endpoint.as_str();
        if self.failures.contains(key) {
            return Err(RpcCollectError::Failed(
                "scripted transport failure".to_owned(),
            ));
        }
        self.snapshots
            .get(key)
            .or_else(|| self.snapshots.get("*"))
            .cloned()
            .ok_or_else(|| RpcCollectError::Failed("no scripted snapshot for endpoint".to_owned()))
    }
}
/// Adapter used by the production CLI until a real RPC transport is wired.
/// It fails closed instead of inventing Node data or persisting a misleading
/// Healthy report.
#[derive(Debug, Clone, Copy, Default)]
pub struct FailClosedRpcAdapter;

impl RpcAdapter for FailClosedRpcAdapter {
    fn collect(&self, _endpoint: &RpcEndpoint) -> Result<RpcSnapshot, RpcCollectError> {
        Err(RpcCollectError::Failed(
            "RPC transport is not configured; no report was persisted".to_owned(),
        ))
    }
}

#[derive(Debug, Error)]
pub enum RpcCollectError {
    #[error("RPC probe failed: {0}")]
    Failed(String),
}

#[derive(Debug, Error)]
pub enum CollectionError {
    #[error("Agent Store initialization failed: {0}")]
    Store(#[from] crate::database::AgentDatabaseError),
    #[error("Agent recovery drain is required before starting a new collector")]
    RecoveryRequired,
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Agent is not enrolled")]
    NotEnrolled,
    #[error("Agent runtime ownership failed: {0}")]
    RuntimeOwnership(String),
    #[error("invalid persisted Agent identity: {0}")]
    Identity(String),
    /// A sample already in the Agent Store violates the AgentReport v1
    /// contract, so every report assembled from it is refused (issue #243).
    /// This is deliberately *not* an identity problem: nothing about the
    /// Agent's identity changed, one stored sample is simply unusable. The
    /// Store no longer writes such a sample and
    /// [`crate::block::load_block_summaries`] no longer selects one, so this
    /// variant is the fail-loud fallback for a Store that was poisoned before
    /// the guard existed.
    #[error("persisted Agent sample is outside the AgentReport v1 contract: {0}")]
    PersistedSampleOutOfContract(String),
    #[error("RPC collection failed: {0}")]
    Rpc(#[from] RpcCollectError),
    #[error("report persistence failed: {0}")]
    Report(#[from] ReportStoreError),
    #[error("report serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("Agent state changed while assembling the report")]
    ConcurrentStateChange,
    /// The declared Inventory conflicts with the last Inventory the Server
    /// accepted, so the report would be refused whole (issue #181). This is an
    /// operator configuration error, not a transient failure: it repeats every
    /// collection tick until `inventory_revision` is bumped.
    #[error("{0}")]
    InventoryDeclaration(#[from] crate::inventory_declaration::InventoryDeclarationConflict),
}

impl From<crate::boot::BootStateError> for CollectionError {
    fn from(error: crate::boot::BootStateError) -> Self {
        match error {
            crate::boot::BootStateError::Database(error) => Self::Database(error),
            crate::boot::BootStateError::Invalid(detail) => Self::Identity(detail),
        }
    }
}

impl From<crate::inventory_declaration::InventoryGuardError> for CollectionError {
    fn from(error: crate::inventory_declaration::InventoryGuardError) -> Self {
        use crate::inventory_declaration::InventoryGuardError;
        match error {
            InventoryGuardError::Conflict(conflict) => Self::InventoryDeclaration(conflict),
            InventoryGuardError::Database(error) => Self::Database(error),
        }
    }
}

/// Map a report validation failure to the collection error an operator should
/// see (issue #243). A chain timestamp outside the v1 contract is a stored
/// sample problem with an actionable cause, not an Agent identity problem, and
/// the old catch-all made it look like one forever.
pub(crate) fn report_validation_error(error: WireError) -> CollectionError {
    match &error {
        WireError::ValueOutOfRange { field } if *field == BLOCK_TIMESTAMP_FIELD => {
            CollectionError::PersistedSampleOutOfContract(error.to_string())
        }
        _ => CollectionError::Identity(error.to_string()),
    }
}

/// Persist one collected Block Summary, dropping a sample the wire contract
/// refuses instead of stalling the Agent (issue #243).
///
/// A contract refusal is a per-sample data problem with an actionable cause:
/// the other samples of the same collection and the report built from them
/// stay valuable, so the sample is dropped with an operator message and the
/// caller continues. Store failures stay fatal for the caller.
pub(crate) async fn persist_collected_block_summary(
    store: &mut AgentStore,
    summary: &BlockSummary,
    created_at: &str,
) -> Result<(), CollectionError> {
    store_block_summary_result(
        crate::block::persist_block_summary(store, summary, created_at).await,
    )
}

/// Apply the one Block Summary persistence policy both write paths share
/// (issue #243): a sample the v1 contract refuses is dropped with an operator
/// message, and a Store failure stays fatal to the caller. The standalone
/// write and the recovery transaction keep their own transaction boundaries;
/// only the mapping from a store error to a collection outcome is shared.
pub(crate) fn store_block_summary_result(
    result: Result<(), BlockSummaryStoreError>,
) -> Result<(), CollectionError> {
    match result {
        Ok(()) => Ok(()),
        Err(error @ BlockSummaryStoreError::ChainTimeOutOfContract { .. }) => {
            report_dropped_block_summary(&error);
            Ok(())
        }
        Err(BlockSummaryStoreError::Database(error)) => Err(CollectionError::Database(error)),
    }
}

/// Report a Block Summary the persistence guard refused, without failing the
/// surrounding collection (issue #243). The sample is dropped, so its height
/// stays a hole in the reported history; everything else keeps flowing.
pub(crate) fn report_dropped_block_summary(error: &BlockSummaryStoreError) {
    tracing::warn!(
        error = %error,
        "Dropped a Block Summary outside the AgentReport v1 contract"
    );
}

pub(crate) fn is_transient_database_lock(error: &CollectionError) -> bool {
    match error {
        CollectionError::Database(error) => crate::database::is_lock_contention(error),
        CollectionError::Report(crate::reporting::ReportStoreError::Database(error)) => {
            crate::database::is_lock_contention(error)
        }
        _ => false,
    }
}

/// A collection that lost a race with another Agent Store writer is safe to
/// retry: the failed transaction rolled back, and the next attempt reloads the
/// authoritative state and rebuilds the report. In particular, accepting the
/// first drained_previous report flips boot_state from drained_pending to
/// active; when the collection interval is shorter than the delivery round
/// trip, the next assembly observes that benign transition and must retry
/// instead of turning a normal Boot settlement into a fatal startup loop.
pub(crate) fn is_deferrable_collection(error: &CollectionError) -> bool {
    is_transient_database_lock(error)
        || matches!(
            error,
            CollectionError::ConcurrentStateChange | CollectionError::InventoryDeclaration(_)
        )
}

/// Refuse to declare an Inventory the Server would refuse (issue #181).
///
/// The check is deliberately at the declaration site rather than only at
/// startup: `validated_inventory()` re-reads `agent.toml` for every report, so
/// an operator edit while the Agent is running is exactly the case that must
/// be caught, and a startup-only check could neither see it nor heal after the
/// revision is bumped.
pub(crate) async fn guard_inventory_declaration(
    store: &mut AgentStore,
    inventory: &NodeInventory,
) -> Result<(), crate::inventory_declaration::InventoryGuardError> {
    let recorded =
        crate::inventory_declaration::read_inventory_declaration(store.connection()).await?;
    crate::inventory_declaration::guard_declaration(recorded.as_ref(), inventory)?;
    Ok(())
}

/// The startup form of [`guard_inventory_declaration`]: open the Agent Store,
/// check the declaration, and close it again.
///
/// This runs before boot recovery so the Agent never emits a Closing report
/// that is doomed to the same refusal, while still failing fast: the issue
/// asks the Agent to refuse to start with an actionable message rather than
/// report forever against a frozen projection.
pub(crate) async fn guard_startup_inventory_declaration(
    config: &AgentConfig,
    inventory: &NodeInventory,
    write_permit: AgentStoreWritePermit,
) -> Result<(), CollectionError> {
    let mut store = AgentStore::open_with_write_permit(
        AgentDatabaseConfig::new(&config.state_db),
        write_permit,
    )
    .await?;
    let guarded = guard_inventory_declaration(&mut store, inventory).await;
    let closed = store.close().await;
    guarded?;
    closed?;
    Ok(())
}

pub(crate) fn timestamp() -> Rfc3339 {
    let value = OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .expect("zero nanoseconds is valid")
        .format(&time::format_description::well_known::Rfc3339)
        .expect("UTC timestamp is valid");
    value.parse().expect("UTC timestamp is valid")
}

pub(crate) fn ok<T>(value: T, at: Rfc3339) -> ComponentObservation<T> {
    ComponentObservation {
        status: ComponentStatus::Ok,
        attempted_at: Some(at),
        latest_observed_at: Some(at),
        received_at: None,
        state_revision: 1,
        value_revision: 1,
        latest: Some(value),
        error: None,
    }
}

#[cfg(test)]
#[allow(dead_code)]
fn disabled<T>() -> ComponentObservation<T> {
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

fn unsupported<T>() -> ComponentObservation<T> {
    ComponentObservation {
        status: ComponentStatus::Unsupported,
        attempted_at: None,
        latest_observed_at: None,
        received_at: None,
        state_revision: 1,
        value_revision: 0,
        latest: None,
        error: None,
    }
}

/// Build a component error without fabricating a value when the exchange is
/// unavailable. The Server can still accept the rest of the report.
pub(crate) fn clock_skew_error(at: Rfc3339, message: &str) -> ComponentObservation<i64> {
    error(at, "clock_exchange_unavailable", message)
}

/// Exchange wall-clock time with the Server over the Agent's shared HTTP
/// client (issue #244), degrading to an explicit component error when the
/// client or the exchange is unavailable. The Server still accepts the rest of
/// the report.
async fn observe_clock_skew(
    config: &AgentConfig,
    observed_at: Rfc3339,
) -> ComponentObservation<i64> {
    let client = match crate::http_client::shared_client() {
        Ok(client) => client,
        Err(error) => return clock_skew_error(observed_at, &error.to_string()),
    };
    match crate::time_exchange::exchange_server_time(config, client).await {
        Ok(estimate) => ok(estimate.offset_ms, observed_at),
        Err(error) => clock_skew_error(observed_at, &error.to_string()),
    }
}

const HOST_SAMPLING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn sanitize_host_cpu_percent(raw: f32) -> Option<f64> {
    raw.is_finite().then(|| f64::from(raw).clamp(0.0, 100.0))
}

fn sanitize_host_load(one: f64, five: f64, fifteen: f64) -> Option<LoadCurrent> {
    [one, five, fifteen]
        .into_iter()
        .all(|value| value.is_finite() && value >= 0.0)
        .then_some(LoadCurrent {
            load1: one,
            load5: five,
            load15: fifteen,
        })
}

/// Persistent host and node-process sampler so `sysinfo` keeps cross-tick
/// CPU and network deltas without rebuilding `System::new_all()` each round.
pub(crate) struct HostProcessSampler {
    system: System,
    disks: Disks,
    networks: Networks,
    last_network_sample: std::time::Instant,
    #[cfg(test)]
    last_sample_slept: bool,
}

impl HostProcessSampler {
    pub(crate) fn new() -> Self {
        let refresh = sysinfo::RefreshKind::new()
            .with_cpu(sysinfo::CpuRefreshKind::new().with_cpu_usage())
            .with_memory(sysinfo::MemoryRefreshKind::everything());
        Self {
            system: System::new_with_specifics(refresh),
            disks: Disks::new_with_refreshed_list(),
            networks: Networks::new_with_refreshed_list(),
            last_network_sample: std::time::Instant::now(),
            #[cfg(test)]
            last_sample_slept: false,
        }
    }

    pub(crate) fn sample_host(
        &mut self,
        at: Rfc3339,
        clock_skew: ComponentObservation<i64>,
    ) -> HostObservation {
        let (host, slept) = collect_host_from_parts(
            &mut self.system,
            &mut self.disks,
            &mut self.networks,
            &mut self.last_network_sample,
            at,
            clock_skew,
        );
        #[cfg(test)]
        {
            self.last_sample_slept = slept;
        }
        #[cfg(not(test))]
        let _ = slept;
        host
    }

    pub(crate) fn sample_host_and_processes(
        &mut self,
        inventory: &NodeInventory,
        at: Rfc3339,
        clock_skew: ComponentObservation<i64>,
    ) -> (
        HostObservation,
        HashMap<NodeId, ComponentObservation<platpulse_core::observation::ProcessCurrent>>,
    ) {
        let host = self.sample_host(at, clock_skew);
        let processes = inventory
            .nodes
            .iter()
            .map(|node| {
                let obs = crate::process::collect(
                    &crate::process::SystemSelectorRunner,
                    &mut self.system,
                    node.process.as_ref(),
                    at,
                );
                (node.node_id, obs)
            })
            .collect();
        (host, processes)
    }
}

/// Collect Host metrics once for this Agent. Disk/network structures are
/// intentionally bounded; empty disk is an authoritative snapshot, and
/// network throughput is measured over a short local sampling interval.
pub fn collect_host(
    system: &mut System,
    disks: &mut Disks,
    at: Rfc3339,
    clock_skew: ComponentObservation<i64>,
) -> HostObservation {
    let mut last_network_sample = std::time::Instant::now();
    let mut networks = Networks::new_with_refreshed_list();
    let (host, _) = collect_host_from_parts(
        system,
        disks,
        &mut networks,
        &mut last_network_sample,
        at,
        clock_skew,
    );
    host
}

fn collect_host_from_parts(
    system: &mut System,
    disks: &mut Disks,
    networks: &mut Networks,
    last_network_sample: &mut std::time::Instant,
    at: Rfc3339,
    clock_skew: ComponentObservation<i64>,
) -> (HostObservation, bool) {
    let started = std::time::Instant::now();
    let min_interval = std::time::Duration::from_millis(100);
    let mut slept = false;
    if let Some(remaining) = min_interval.checked_sub(last_network_sample.elapsed())
        && !remaining.is_zero()
    {
        std::thread::sleep(remaining);
        slept = true;
    }
    system.refresh_cpu_usage();
    system.refresh_memory();
    disks.refresh();
    networks.refresh();
    let elapsed = last_network_sample.elapsed().as_secs_f64().max(0.001);
    *last_network_sample = std::time::Instant::now();
    let cpu_percent = match sanitize_host_cpu_percent(system.global_cpu_info().cpu_usage()) {
        Some(cpu) => ok(cpu, at),
        None => error(at, "host_cpu_invalid", "host CPU usage is not finite"),
    };
    let raw_load = System::load_average();
    let load = match sanitize_host_load(raw_load.one, raw_load.five, raw_load.fifteen) {
        Some(load) => ok(load, at),
        None => error(at, "host_load_invalid", "host load average is invalid"),
    };
    let (received, transmitted) = networks.values().fold((0_u64, 0_u64), |(rx, tx), network| {
        (
            rx.saturating_add(network.received()),
            tx.saturating_add(network.transmitted()),
        )
    });
    let rate = |bytes: u64| (bytes as f64 / elapsed).round() as u64;
    let network_throughput = ok(
        platpulse_core::NetworkThroughput {
            rx_bytes_per_sec: rate(received),
            tx_bytes_per_sec: rate(transmitted),
        },
        at,
    );
    (
        HostObservation {
            cpu_percent,
            memory: ok(
                MemoryCurrent {
                    total_bytes: system.total_memory(),
                    used_bytes: system.used_memory(),
                },
                at,
            ),
            load,
            disk: ok(
                DiskCurrent {
                    mounts: dedup_mounts(disks.list().iter().map(|disk| {
                        let total = disk.total_space();
                        let available = disk.available_space();
                        platpulse_core::MountUsage {
                            mount_path: disk.mount_point().to_string_lossy().into_owned(),
                            total_bytes: total,
                            used_bytes: total.saturating_sub(available),
                        }
                    })),
                },
                at,
            ),
            network_throughput,
            monotonic_elapsed_ms: Some(started.elapsed().as_millis() as u64),
            clock_skew,
            spool: ok(
                SpoolDiagnostics {
                    queued_bytes: 0,
                    queued_reports: 0,
                    oldest_queued_age_ms: 0,
                    dropped_reports: 0,
                    dropped_samples: 0,
                    in_flight: None,
                    last_delivery_error: None,
                    last_delivery_at: None,
                    capacity_bytes: Some(MAX_SPOOL_BYTES),
                    max_age_seconds: Some(MAX_SPOOL_AGE_SECONDS),
                    dropped_sequence_range: None,
                    dropped_time_range: None,
                    dropped_height_range: None,
                    pending_history_gaps: Some(0),
                    report_too_large: Some(false),
                    store_fatal: Some(false),
                    store_error: None,
                    shutdown_state: None,
                    shutdown_started_at: None,
                    shutdown_deadline_at: None,
                    shutdown_finished_at: None,
                    shutdown_unresolved_range: None,
                    shutdown_last_error: None,
                    shutdown_forced: None,
                    shutdown_report_id: None,
                },
                at,
            ),
        },
        slept,
    )
}

fn dedup_mounts(
    mounts: impl IntoIterator<Item = platpulse_core::MountUsage>,
) -> Vec<platpulse_core::MountUsage> {
    let mut seen = std::collections::HashSet::new();
    mounts
        .into_iter()
        .filter(|mount| seen.insert(mount.mount_path.clone()))
        .take(128)
        .collect()
}

fn sync_sample_capabilities(report: &mut AgentReport) {
    let has_blocks = !report.block_summaries.is_empty();
    let has_capability = report
        .agent_capabilities
        .contains(&AgentCapability::BlockSummary);
    if has_blocks && !has_capability {
        report
            .agent_capabilities
            .push(AgentCapability::BlockSummary);
    } else if !has_blocks && has_capability {
        report
            .agent_capabilities
            .retain(|cap| *cap != AgentCapability::BlockSummary);
    }
}

fn encode_validated_report(
    report: &mut AgentReport,
    server_managed_inventory: bool,
) -> Result<Vec<u8>, CollectionError> {
    sync_sample_capabilities(report);
    report.validate().map_err(report_validation_error)?;
    report_body_bytes(report, server_managed_inventory)
}

fn fit_prefix_within_limit<T: Clone>(
    items: Vec<T>,
    set_items: impl Fn(&mut AgentReport, Vec<T>),
    report: &mut AgentReport,
    server_managed_inventory: bool,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, CollectionError> {
    if items.is_empty() {
        return Ok(None);
    }
    set_items(report, Vec::new());
    let mut best_body = encode_validated_report(report, server_managed_inventory)?;
    if best_body.len() > max_bytes {
        return Ok(None);
    }
    let mut best_len = 0usize;
    let mut low = 1usize;
    let mut high = items.len() - 1;
    while low <= high {
        let mid = low + (high - low) / 2;
        set_items(report, items[..mid].to_vec());
        let candidate = encode_validated_report(report, server_managed_inventory)?;
        if candidate.len() <= max_bytes {
            best_len = mid;
            best_body = candidate;
            low = mid + 1;
        } else {
            high = mid - 1;
        }
    }
    set_items(report, items[..best_len].to_vec());
    sync_sample_capabilities(report);
    Ok(Some(best_body))
}

fn fit_report_body_within_limit(
    report: &mut AgentReport,
    server_managed_inventory: bool,
    max_bytes: usize,
) -> Result<Vec<u8>, CollectionError> {
    let initial = encode_validated_report(report, server_managed_inventory)?;
    if initial.len() <= max_bytes {
        return Ok(initial);
    }
    let all_blocks = std::mem::take(&mut report.block_summaries);
    if let Some(body) = fit_prefix_within_limit(
        all_blocks,
        |target, prefix| target.block_summaries = prefix,
        report,
        server_managed_inventory,
        max_bytes,
    )? {
        return Ok(body);
    }
    let all_gaps = std::mem::take(&mut report.history_gaps);
    if let Some(body) = fit_prefix_within_limit(
        all_gaps,
        |target, prefix| target.history_gaps = prefix,
        report,
        server_managed_inventory,
        max_bytes,
    )? {
        return Ok(body);
    }
    Err(CollectionError::Report(
        crate::reporting::ReportStoreError::ReportTooLarge,
    ))
}

/// Validate and serialize a report within the protocol body-size limit,
/// shedding excess block summaries and then history gaps oldest-first when
/// needed. Reports whose sample-free body still exceeds the limit latch
/// `spool_state.report_too_large` and fail closed.
pub(crate) async fn serialize_bounded_report(
    store: &mut AgentStore,
    report: &mut AgentReport,
    server_managed_inventory: bool,
) -> Result<Vec<u8>, CollectionError> {
    match fit_report_body_within_limit(
        report,
        server_managed_inventory,
        platpulse_core::protocol::MAX_REPORT_BODY_BYTES,
    ) {
        Ok(body) => Ok(body),
        Err(CollectionError::Report(crate::reporting::ReportStoreError::ReportTooLarge)) => {
            let _ =
                crate::reporting::mark_report_too_large(store, &report.generated_at.to_string())
                    .await;
            Err(CollectionError::Report(
                crate::reporting::ReportStoreError::ReportTooLarge,
            ))
        }
        Err(error) => Err(error),
    }
}

/// Serialize a built report under the Agent's configured protocol. A
/// Server-managed (v2) Agent persists the revision-excluded declaration form;
/// the transient v1 shape never reaches the wire.
pub(crate) fn report_body_bytes(
    report: &AgentReport,
    server_managed_inventory: bool,
) -> Result<Vec<u8>, CollectionError> {
    if server_managed_inventory {
        let declaration = crate::reporting::into_v2_report(report);
        declaration
            .validate()
            .map_err(|error| CollectionError::Identity(error.to_string()))?;
        Ok(serde_json::to_vec(&declaration)?)
    } else {
        Ok(serde_json::to_vec(report)?)
    }
}

pub(crate) async fn load_last_report(
    store: &mut AgentStore,
) -> Result<Option<AgentReport>, sqlx::Error> {
    let body: Option<Option<Vec<u8>>> = sqlx::query_scalar::<_, Option<Vec<u8>>>(
        "SELECT last_report_body FROM agent_state WHERE singleton=1",
    )
    .fetch_optional(store.connection())
    .await?;
    let Some(body) = body.flatten() else {
        return Ok(None);
    };
    let report = if crate::reporting::report_protocol_major(&body)
        == platpulse_core::protocol::PROTOCOL_VERSION_V2
    {
        let stored: AgentReport<InventoryDeclaration> =
            serde_json::from_slice(&body).map_err(|error| {
                sqlx::Error::Protocol(format!("last report snapshot is invalid: {error}"))
            })?;
        stored.validate().map_err(|error| {
            sqlx::Error::Protocol(format!("last report snapshot failed validation: {error}"))
        })?;
        crate::reporting::into_v1_snapshot(stored)
    } else {
        let stored: AgentReport = serde_json::from_slice(&body).map_err(|error| {
            sqlx::Error::Protocol(format!("last report snapshot is invalid: {error}"))
        })?;
        stored.validate().map_err(|error| {
            sqlx::Error::Protocol(format!("last report snapshot failed validation: {error}"))
        })?;
        stored
    };
    Ok(Some(report))
}

fn error<T>(at: Rfc3339, code: &str, message: &str) -> ComponentObservation<T> {
    ComponentObservation {
        status: ComponentStatus::Error,
        attempted_at: Some(at),
        latest_observed_at: None,
        received_at: None,
        state_revision: 1,
        value_revision: 0,
        latest: None,
        error: Some(BoundedError {
            code: code.to_owned(),
            message: crate::truncate_utf8_bytes(
                message,
                platpulse_core::protocol::MAX_ERROR_MESSAGE_BYTES,
            )
            .to_owned(),
        }),
    }
}

fn probe_component<T>(probe: ProbeValue<T>, at: Rfc3339) -> ComponentObservation<T> {
    match probe {
        ProbeValue::Supported(value) => ok(value, at),
        ProbeValue::Unsupported => unsupported(),
        ProbeValue::Error(message) => error(at, "rpc_method_failed", &message),
    }
}

fn collect_node<A: RpcAdapter>(
    process: ComponentObservation<platpulse_core::observation::ProcessCurrent>,
    node: &platpulse_core::inventory::InventoryNode,
    data_directory_size_bytes: Option<ComponentObservation<u64>>,
    data_directory_capacity_bytes: Option<ComponentObservation<u64>>,
    attempted: Rfc3339,
    adapter: &A,
) -> NodeObservation {
    let started = std::time::Instant::now();
    let (rpc, network_identity, static_metadata, sync, consensus, peers) =
        match adapter.collect(&node.rpc_endpoint) {
            Ok(snapshot) => (
                ok(
                    RpcCurrent {
                        client_version: snapshot.client_version,
                        namespaces: snapshot.namespaces,
                        methods: snapshot.methods,
                    },
                    attempted,
                ),
                ok(snapshot.network_identity, attempted),
                ok(
                    NodeStaticMetadata {
                        node_key_fingerprint: snapshot.node_key_fingerprint,
                        enode: snapshot.enode,
                    },
                    attempted,
                ),
                probe_component(snapshot.sync, attempted),
                probe_component(snapshot.consensus, attempted),
                probe_component(snapshot.peers, attempted),
            ),
            Err(_) => (
                error(attempted, "rpc_unreachable", "RPC probe failed"),
                error(attempted, "rpc_unreachable", "RPC probe failed"),
                error(attempted, "rpc_unreachable", "RPC probe failed"),
                error(attempted, "rpc_unreachable", "RPC probe failed"),
                error(attempted, "rpc_unreachable", "RPC probe failed"),
                error(attempted, "rpc_unreachable", "RPC probe failed"),
            ),
        };
    NodeObservation {
        node_id: node.node_id,
        process,
        data_directory_size_bytes,
        data_directory_capacity_bytes,
        monotonic_elapsed_ms: Some(started.elapsed().as_millis() as u64),
        chain: NodeChainObservation {
            rpc,
            sync,
            consensus,
            network_identity,
            static_metadata,
            peers: Some(peers),
        },
    }
}

pub fn collect_block_summaries<R: crate::block::BlockResolver>(
    subscriptions: &mut NodeSubscriptions,
    resolver: &R,
    identities: &HashMap<platpulse_core::identity::NodeId, NetworkIdentity>,
    observed_at: Rfc3339,
) -> Vec<platpulse_core::block::BlockSummary> {
    let mut summaries = Vec::new();
    let ids: Vec<_> = identities.keys().copied().collect();
    for node_id in ids {
        if let (Some(subscription), Some(identity)) =
            (subscriptions.get_mut(&node_id), identities.get(&node_id))
        {
            if let Ok(Some(summary)) =
                subscription.resolve_next(resolver, identity.clone(), observed_at)
            {
                summaries.push(summary);
            }
        }
    }
    summaries
}

#[allow(clippy::too_many_arguments)]
pub fn collect_report_with_clock_skew<A: RpcAdapter>(
    config: &AgentConfig,
    agent_id: AgentId,
    agent_epoch: u64,
    boot_id: BootId,
    sequence: u64,
    inventory: NodeInventory,
    adapter: &A,
    clock_skew: ComponentObservation<i64>,
) -> Result<AgentReport, CollectionError> {
    let data_directories = inventory
        .nodes
        .iter()
        .map(|node| (node.node_id, crate::data_directory::disabled_observations()))
        .collect();
    collect_report_with_data_directories(
        config,
        agent_id,
        agent_epoch,
        boot_id,
        sequence,
        inventory,
        adapter,
        clock_skew,
        &data_directories,
    )
}

fn reconcile_data_directory_observation(
    mut current: ComponentObservation<u64>,
    previous: Option<&ComponentObservation<u64>>,
) -> ComponentObservation<u64> {
    if let Some(previous) = previous {
        current.state_revision = previous.state_revision
            + u64::from(current.status != previous.status || current.error != previous.error);
        current.value_revision = previous.value_revision
            + u64::from(current.latest.is_some() && current.latest != previous.latest);
    }
    current
}

fn previous_data_directory_observations(
    previous: Option<&AgentReport>,
    node_id: NodeId,
) -> (
    Option<&ComponentObservation<u64>>,
    Option<&ComponentObservation<u64>>,
) {
    let node = previous.and_then(|report| {
        report
            .nodes
            .iter()
            .find(|candidate| candidate.node_id == node_id)
    });
    (
        node.and_then(|item| item.data_directory_size_bytes.as_ref()),
        node.and_then(|item| item.data_directory_capacity_bytes.as_ref()),
    )
}

fn reconcile_data_directory_observations(
    mut current: crate::data_directory::DataDirectoryObservations,
    previous_size: Option<&ComponentObservation<u64>>,
    previous_capacity: Option<&ComponentObservation<u64>>,
) -> crate::data_directory::DataDirectoryObservations {
    current.size_bytes = reconcile_data_directory_observation(current.size_bytes, previous_size);
    current.capacity_bytes =
        reconcile_data_directory_observation(current.capacity_bytes, previous_capacity);
    current
}

fn collect_directory_observations(
    paths: &HashMap<NodeId, std::path::PathBuf>,
    inventory: &NodeInventory,
    previous: Option<&AgentReport>,
    attempted: Rfc3339,
) -> HashMap<NodeId, crate::data_directory::DataDirectoryObservations> {
    inventory
        .nodes
        .iter()
        .map(|node| {
            let (previous_size, previous_capacity) =
                previous_data_directory_observations(previous, node.node_id);
            let observations = match paths.get(&node.node_id) {
                None => reconcile_data_directory_observations(
                    crate::data_directory::disabled_observations(),
                    previous_size,
                    previous_capacity,
                ),
                Some(path) => previous_size
                    .filter(|observation| {
                        previous_capacity.is_some()
                            && observation.attempted_at.is_some_and(|last_attempt| {
                                attempted.as_datetime() >= last_attempt.as_datetime()
                                    && (attempted.as_datetime() - last_attempt.as_datetime())
                                        .whole_seconds()
                                        < crate::data_directory::DATA_DIRECTORY_SAMPLE_INTERVAL
                                            .as_secs()
                                            as i64
                            })
                    })
                    .zip(previous_capacity)
                    .map(|(size_bytes, capacity_bytes)| {
                        crate::data_directory::DataDirectoryObservations {
                            size_bytes: size_bytes.clone(),
                            capacity_bytes: capacity_bytes.clone(),
                        }
                    })
                    .unwrap_or_else(|| {
                        reconcile_data_directory_observations(
                            crate::data_directory::collect_observations(path, attempted),
                            previous_size,
                            previous_capacity,
                        )
                    }),
            };
            (node.node_id, observations)
        })
        .collect()
}

fn reconcile_precollected_observation(
    current: ComponentObservation<u64>,
    previous: Option<&ComponentObservation<u64>>,
) -> ComponentObservation<u64> {
    if current.status == ComponentStatus::Starting {
        if let Some(previous) = previous {
            return previous.clone();
        }
    }
    reconcile_data_directory_observation(current, previous)
}

fn reconcile_precollected_directory_observations(
    mut current: HashMap<NodeId, crate::data_directory::DataDirectoryObservations>,
    inventory: &NodeInventory,
    previous: Option<&AgentReport>,
) -> HashMap<NodeId, crate::data_directory::DataDirectoryObservations> {
    inventory
        .nodes
        .iter()
        .map(|node| {
            let (previous_size, previous_capacity) =
                previous_data_directory_observations(previous, node.node_id);
            let observations = match current.remove(&node.node_id) {
                Some(observations) => crate::data_directory::DataDirectoryObservations {
                    size_bytes: reconcile_precollected_observation(
                        observations.size_bytes,
                        previous_size,
                    ),
                    capacity_bytes: reconcile_precollected_observation(
                        observations.capacity_bytes,
                        previous_capacity,
                    ),
                },
                None => reconcile_data_directory_observations(
                    crate::data_directory::disabled_observations(),
                    previous_size,
                    previous_capacity,
                ),
            };
            (node.node_id, observations)
        })
        .collect()
}

pub(crate) fn closing_directory_observations(
    paths: &HashMap<NodeId, std::path::PathBuf>,
    inventory: &NodeInventory,
    previous: Option<&AgentReport>,
    attempted_at: Rfc3339,
) -> HashMap<NodeId, crate::data_directory::DataDirectoryObservations> {
    inventory
        .nodes
        .iter()
        .map(|node| {
            let (previous_size, previous_capacity) =
                previous_data_directory_observations(previous, node.node_id);
            let observations = if paths.contains_key(&node.node_id) {
                crate::data_directory::DataDirectoryObservations {
                    size_bytes: previous_size
                        .cloned()
                        .unwrap_or_else(|| crate::data_directory::starting(attempted_at)),
                    capacity_bytes: previous_capacity
                        .cloned()
                        .unwrap_or_else(|| crate::data_directory::starting(attempted_at)),
                }
            } else {
                reconcile_data_directory_observations(
                    crate::data_directory::disabled_observations(),
                    previous_size,
                    previous_capacity,
                )
            };
            (node.node_id, observations)
        })
        .collect()
}

pub(crate) struct ReportIdentity {
    pub(crate) agent_id: AgentId,
    pub(crate) agent_epoch: u64,
    pub(crate) boot_id: BootId,
    pub(crate) sequence: u64,
}

pub(crate) struct SampledObservations<'a> {
    pub(crate) host: HostObservation,
    pub(crate) processes:
        HashMap<NodeId, ComponentObservation<platpulse_core::observation::ProcessCurrent>>,
    pub(crate) attempted: Rfc3339,
    pub(crate) data_directories:
        &'a HashMap<NodeId, crate::data_directory::DataDirectoryObservations>,
}

pub(crate) async fn collect_host_and_processes_blocking(
    inventory: NodeInventory,
    at: Rfc3339,
    clock_skew: ComponentObservation<i64>,
) -> Result<
    (
        HostObservation,
        HashMap<NodeId, ComponentObservation<platpulse_core::observation::ProcessCurrent>>,
    ),
    CollectionError,
> {
    let join = tokio::task::spawn_blocking(move || {
        let mut sampler = HostProcessSampler::new();
        sampler.sample_host_and_processes(&inventory, at, clock_skew)
    });
    tokio::time::timeout(HOST_SAMPLING_TIMEOUT, join)
        .await
        .map_err(|_| CollectionError::Identity("host sampling timed out".to_owned()))?
        .map_err(|error| CollectionError::Identity(format!("host sampling task failed: {error}")))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_report_with_data_directories<A: RpcAdapter>(
    config: &AgentConfig,
    agent_id: AgentId,
    agent_epoch: u64,
    boot_id: BootId,
    sequence: u64,
    inventory: NodeInventory,
    adapter: &A,
    clock_skew: ComponentObservation<i64>,
    data_directories: &HashMap<NodeId, crate::data_directory::DataDirectoryObservations>,
) -> Result<AgentReport, CollectionError> {
    let mut sampler = HostProcessSampler::new();
    let at = timestamp();
    let (host, processes) = sampler.sample_host_and_processes(&inventory, at, clock_skew);
    assemble_report_with_samples(
        config,
        ReportIdentity {
            agent_id,
            agent_epoch,
            boot_id,
            sequence,
        },
        inventory,
        adapter,
        SampledObservations {
            host,
            processes,
            attempted: at,
            data_directories,
        },
    )
}

pub(crate) fn assemble_report_with_samples<A: RpcAdapter>(
    config: &AgentConfig,
    identity: ReportIdentity,
    inventory: NodeInventory,
    adapter: &A,
    mut samples: SampledObservations<'_>,
) -> Result<AgentReport, CollectionError> {
    let ReportIdentity {
        agent_id,
        agent_epoch,
        boot_id,
        sequence,
    } = identity;
    if inventory.nodes.is_empty() {
        let report = AgentReport {
            protocol_version: platpulse_core::PROTOCOL_VERSION,
            agent_id,
            agent_epoch,
            boot_id,
            previous_boot_id: None,
            boot_transition: BootTransition::Continuing,
            report_sequence: sequence,
            report_id: ReportId::from_str(&Uuid::new_v4().to_string()).expect("UUID is valid"),
            generated_at: timestamp(),
            agent_version: crate::VERSION.to_owned(),
            agent_capabilities: vec![
                AgentCapability::RpcCapabilityProbe,
                AgentCapability::PeerSnapshot,
            ],
            inventory,
            host: samples.host,
            nodes: vec![],
            block_summaries: vec![],
            history_gaps: vec![],
        };
        report
            .validate()
            .map_err(|error| CollectionError::Identity(error.to_string()))?;
        return Ok(report);
    }
    let nodes = inventory
        .nodes
        .iter()
        .map(|node| {
            let process = samples
                .processes
                .remove(&node.node_id)
                .unwrap_or_else(crate::process::disabled);
            collect_node(
                process,
                node,
                samples
                    .data_directories
                    .get(&node.node_id)
                    .map(|observations| observations.size_bytes.clone()),
                samples
                    .data_directories
                    .get(&node.node_id)
                    .map(|observations| observations.capacity_bytes.clone()),
                samples.attempted,
                adapter,
            )
        })
        .collect::<Vec<_>>();
    let mut capabilities = vec![
        AgentCapability::RpcCapabilityProbe,
        AgentCapability::PeerSnapshot,
    ];
    for selector in inventory
        .nodes
        .iter()
        .filter_map(|node| node.process.as_ref())
    {
        let capability = selector.capability();
        if !capabilities.contains(&capability) {
            capabilities.push(capability);
        }
    }
    if nodes
        .iter()
        .any(|node| node.chain.sync.status != ComponentStatus::Unsupported)
    {
        capabilities.push(AgentCapability::SyncStatus);
    }
    if nodes
        .iter()
        .any(|node| node.chain.consensus.status != ComponentStatus::Unsupported)
    {
        capabilities.push(AgentCapability::ConsensusStatus);
    }
    let report = AgentReport {
        protocol_version: platpulse_core::PROTOCOL_VERSION,
        agent_id,
        agent_epoch,
        boot_id,
        previous_boot_id: None,
        boot_transition: BootTransition::Continuing,
        report_sequence: sequence,
        report_id: ReportId::from_str(&Uuid::new_v4().to_string()).expect("UUID is valid"),
        generated_at: timestamp(),
        agent_version: crate::VERSION.to_owned(),
        agent_capabilities: capabilities,
        inventory,
        host: samples.host,
        nodes,
        block_summaries: vec![],
        history_gaps: vec![],
    };
    report.validate().map_err(report_validation_error)?;
    let _ = config;
    Ok(report)
}

/// Build a complete report for every configured Node. Collection without a
/// time exchange is explicitly represented as an error, never as zero.
pub fn collect_report<A: RpcAdapter>(
    config: &AgentConfig,
    agent_id: AgentId,
    agent_epoch: u64,
    boot_id: BootId,
    sequence: u64,
    inventory: NodeInventory,
    adapter: &A,
) -> Result<AgentReport, CollectionError> {
    let at = timestamp();
    collect_report_with_clock_skew(
        config,
        agent_id,
        agent_epoch,
        boot_id,
        sequence,
        inventory,
        adapter,
        clock_skew_error(at, "Server time exchange was unavailable"),
    )
}

/// Recover an unclosed Agent boot before starting a new collector process.
/// Reports are delivered oldest-first, then an immutable Closing report is
/// persisted and delivered. A new boot is only created after apply_receipt
/// records the closing receipt transactionally.
pub async fn recover_previous_boot<A: RpcAdapter>(
    config: &AgentConfig,
    adapter: &A,
) -> Result<(), CollectionError> {
    let _runtime_lock = crate::database::AgentRuntimeLock::acquire(&config.state_db)
        .map_err(|error| CollectionError::RuntimeOwnership(error.to_string()))?;
    recover_previous_boot_with_permit(config, adapter, AgentStoreWritePermit::new()).await
}

pub(crate) async fn recover_previous_boot_with_permit<A: RpcAdapter>(
    config: &AgentConfig,
    adapter: &A,
    write_permit: AgentStoreWritePermit,
) -> Result<(), CollectionError> {
    let transport = crate::reporting::HttpReportTransport::from_config(config)?;
    recover_previous_boot_with_transport(config, adapter, write_permit, &transport).await
}

/// Recovery drain with an injected report transport, so the drain loop can be
/// exercised without a live Server.
pub(crate) async fn recover_previous_boot_with_transport<A: RpcAdapter, T: ReportTransport>(
    config: &AgentConfig,
    adapter: &A,
    write_permit: AgentStoreWritePermit,
    transport: &T,
) -> Result<(), CollectionError> {
    let mut store = AgentStore::open_with_write_permit(
        AgentDatabaseConfig::new(&config.state_db),
        write_permit,
    )
    .await?;
    crate::reporting::validate_receipt_history(&mut store).await?;
    // Record the configured Spool policy before any collection tick can drop a
    // report: the process owns the Store from here, and every later enforcement
    // and diagnostic reads this row.
    crate::reporting::apply_spool_policy(
        &mut store,
        &config.spool.policy(),
        &crate::database::now_rfc3339(),
    )
    .await?;
    let state = crate::boot::read(store.connection())
        .await?
        .ok_or(CollectionError::NotEnrolled)?;
    // Nothing to recover: no Boot was ever stored, or an accepted Closing
    // already closed the previous Boot and the current one has not reported.
    let Some(boot_id) = state.boot_id else {
        return Ok(());
    };
    if matches!(state.phase, crate::boot::BootPhase::DrainedPending { .. }) {
        return Ok(());
    }
    let mut tx = store.write().await?;
    let Some(draining) =
        crate::boot::begin_recovery_drain(&mut tx, &state, &timestamp().to_string()).await?
    else {
        tx.rollback().await?;
        return Err(CollectionError::ConcurrentStateChange);
    };
    tx.commit().await?;
    // Drain oldest-first. A Closing of a Boot the Agent already moved past
    // leaves the spool with its receipt and the drain continues; only the
    // Closing of the Boot being recovered ends it.
    loop {
        match send_oldest(&mut store, transport, SendBudget::Unbounded).await? {
            Sent::Applied(delivered) if delivered.closes_boot(boot_id) => {
                store.close().await?;
                return Ok(());
            }
            Sent::Applied(_) | Sent::Quarantined { .. } => {}
            Sent::Empty => break,
        }
    }

    crate::closing::store_probed_closing(&mut store, config, &draining, adapter).await?;
    match send_oldest(&mut store, transport, SendBudget::Unbounded).await? {
        Sent::Applied(delivered) if delivered.closes_boot(boot_id) => {
            store.close().await?;
            Ok(())
        }
        Sent::Applied(_) | Sent::Quarantined { .. } | Sent::Empty => {
            Err(CollectionError::RecoveryRequired)
        }
    }
}

/// Collect and persist one complete immutable report. Agent state (identity,
/// boot and sequence) is advanced in the same transaction as the report body.
pub async fn collect_and_persist<A: RpcAdapter>(
    config: &AgentConfig,
    adapter: &A,
) -> Result<String, CollectionError> {
    let _runtime_lock = crate::database::AgentRuntimeLock::acquire(&config.state_db)
        .map_err(|error| CollectionError::RuntimeOwnership(error.to_string()))?;
    collect_and_persist_with_permit(config, adapter, AgentStoreWritePermit::new()).await
}

pub(crate) async fn collect_and_persist_with_permit<A: RpcAdapter>(
    config: &AgentConfig,
    adapter: &A,
    write_permit: AgentStoreWritePermit,
) -> Result<String, CollectionError> {
    let mut store = AgentStore::open_with_write_permit(
        AgentDatabaseConfig::new(&config.state_db),
        write_permit,
    )
    .await?;
    let result = collect_and_persist_in_store(config, adapter, &mut store).await;
    store.close().await?;
    result
}

pub(crate) async fn collect_and_persist_precollected_in_store_with_sampler(
    config: &AgentConfig,
    snapshots: HashMap<String, Result<RpcSnapshot, String>>,
    data_directories: HashMap<NodeId, crate::data_directory::DataDirectoryObservations>,
    store: &mut AgentStore,
    sampler: Option<std::sync::Arc<std::sync::Mutex<Option<HostProcessSampler>>>>,
) -> Result<String, CollectionError> {
    collect_and_persist_in_store_with_data_directories(
        config,
        &PrecollectedRpcAdapter { snapshots },
        Some(data_directories),
        store,
        sampler,
    )
    .await
}

pub(crate) async fn collect_and_persist_in_store<A: RpcAdapter>(
    config: &AgentConfig,
    adapter: &A,
    store: &mut AgentStore,
) -> Result<String, CollectionError> {
    collect_and_persist_in_store_with_data_directories(config, adapter, None, store, None).await
}

async fn collect_and_persist_in_store_with_data_directories<A: RpcAdapter>(
    config: &AgentConfig,
    adapter: &A,
    precollected_data_directories: Option<
        HashMap<NodeId, crate::data_directory::DataDirectoryObservations>,
    >,
    store: &mut AgentStore,
    sampler: Option<std::sync::Arc<std::sync::Mutex<Option<HostProcessSampler>>>>,
) -> Result<String, CollectionError> {
    crate::reporting::ensure_spool_not_fatal(store).await?;
    let state = crate::boot::read(store.connection())
        .await?
        .ok_or(CollectionError::NotEnrolled)?;
    let next = state
        .next_report()
        .ok_or(CollectionError::RecoveryRequired)?;
    let validated = config
        .validated_inventory()
        .map_err(|error| CollectionError::Identity(error.to_string()))?;
    // Refuse to declare an Inventory the Server would refuse (issue #181). A
    // Server-managed (v2) Agent declares content only and has no local revision
    // to guard.
    if !validated.server_managed_inventory {
        guard_inventory_declaration(store, &validated.inventory).await?;
    }
    let previous = load_last_report(store).await?;
    let clock_at = timestamp();
    let clock_skew = observe_clock_skew(config, clock_at).await;
    let sample_at = timestamp();
    let inventory_for_sample = validated.inventory.clone();
    let data_dir_paths = validated.data_directories.clone();
    let previous_for_sample = previous.clone();
    let precollected_for_sample = precollected_data_directories;
    let join = tokio::task::spawn_blocking(move || {
        let data_directories = match precollected_for_sample {
            Some(current) => reconcile_precollected_directory_observations(
                current,
                &inventory_for_sample,
                previous_for_sample.as_ref(),
            ),
            None => collect_directory_observations(
                &data_dir_paths,
                &inventory_for_sample,
                previous_for_sample.as_ref(),
                clock_at,
            ),
        };
        let sampled = match sampler {
            Some(shared) => {
                let mut guard = shared
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let sampler = guard.get_or_insert_with(HostProcessSampler::new);
                sampler.sample_host_and_processes(&inventory_for_sample, sample_at, clock_skew)
            }
            None => {
                let mut ephemeral = HostProcessSampler::new();
                ephemeral.sample_host_and_processes(&inventory_for_sample, sample_at, clock_skew)
            }
        };
        (data_directories, sampled)
    });
    let (data_directories, (host, processes)) = tokio::time::timeout(HOST_SAMPLING_TIMEOUT, join)
        .await
        .map_err(|_| CollectionError::Identity("host sampling timed out".to_owned()))?
        .map_err(|error| {
            CollectionError::Identity(format!("host sampling task failed: {error}"))
        })?;
    let mut report = assemble_report_with_samples(
        config,
        ReportIdentity {
            agent_id: state.agent_id,
            agent_epoch: state.agent_epoch,
            boot_id: next.boot_id,
            sequence: next.report_sequence,
        },
        validated.inventory,
        adapter,
        SampledObservations {
            host,
            processes,
            attempted: sample_at,
            data_directories: &data_directories,
        },
    )?;
    if let Some(previous) = previous.as_ref() {
        report.keep_last_good(previous);
    }
    report.boot_transition = next.boot_transition;
    report.previous_boot_id = next.previous_boot_id;
    let monitored_nodes = report
        .inventory
        .nodes
        .iter()
        .map(|node| node.node_id)
        .collect::<Vec<_>>();
    report.block_summaries = load_block_summaries(store, &monitored_nodes).await?;
    report.history_gaps = crate::block::load_history_gaps(store, &monitored_nodes).await?;
    report.host.spool = ok(
        spool_diagnostics_for_transition(
            current_spool_diagnostics(store).await?,
            report.boot_transition,
        ),
        report.generated_at,
    );
    let body =
        serialize_bounded_report(store, &mut report, validated.server_managed_inventory).await?;
    let queued = crate::spool::NewReport::from_body(body).map_err(CollectionError::Report)?;
    let now = report.generated_at.to_string();
    let mut tx = store.write().await?;
    let transaction_result: Result<(), CollectionError> = async {
        if !crate::spool::enqueue(&mut tx, &queued).await? {
            return Err(CollectionError::ConcurrentStateChange);
        }
        if !crate::boot::record_report(
            &mut tx,
            &state,
            report.boot_id,
            report.report_sequence,
            &now,
        )
        .await?
        {
            return Err(CollectionError::ConcurrentStateChange);
        }
        record_inventory_revision(&mut tx, &report, validated.server_managed_inventory, &now)
            .await?;
        Ok(())
    }
    .await;
    match transaction_result {
        Ok(()) => tx.commit().await?,
        Err(error) => {
            tx.rollback().await?;
            return Err(error);
        }
    }
    crate::reporting::enforce_stored_spool_policy(store, &now)
        .await
        .map_err(CollectionError::Report)?;
    Ok(queued.body_sha256().to_owned())
}

pub struct BlockWorkerExit {
    pub subscription: HeadSubscription,
    pub error: Option<CollectionError>,
}

type NodeRecoveryState = (
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
);

struct NodeRecoveryWrite {
    expected: Option<NodeRecoveryState>,
    boot_id: String,
    head: u64,
    pending: Option<(u64, u64)>,
    pending_trigger: Option<String>,
    pending_reason: Option<String>,
    observed_at: Rfc3339,
    /// The declared range a later backlog step may still backfill (#281).
    backlog: Option<(u64, u64)>,
}

struct NodeRecoveryRequest<'a> {
    config: &'a AgentConfig,
    node: &'a InventoryNode,
    identity: NetworkIdentity,
    boot_id: BootId,
    observed_at: Rfc3339,
    reconnect_needed: bool,
    live: Option<&'a crate::block::LiveHeadSubscription>,
}

async fn persist_recovery_state(
    store: &mut AgentStore,
    node_id: NodeId,
    update: NodeRecoveryWrite,
    summaries: &[platpulse_core::block::BlockSummary],
    gaps: &[platpulse_core::gap::HistoryGap],
) -> Result<(), CollectionError> {
    let NodeRecoveryWrite {
        expected,
        boot_id,
        head,
        pending,
        pending_trigger,
        pending_reason,
        observed_at,
        backlog,
    } = update;
    let mut tx = store.write().await?;
    let transaction_result: Result<(), CollectionError> = async {
        let current = sqlx::query_as::<_, (
            Option<String>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<String>,
            Option<String>,
        )>(
            "SELECT boot_id, last_head, pending_from, pending_to, pending_trigger, pending_reason FROM node_recovery_state WHERE node_id=?",
        )
        .bind(node_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if current != expected {
            return Err(CollectionError::ConcurrentStateChange);
        }
        let created_at = observed_at.to_string();
        for summary in summaries {
            store_block_summary_result(
                crate::block::insert_block_summary(&mut tx, summary, &created_at).await,
            )?;
        }
        for gap in gaps {
            crate::block::insert_history_gap(&mut tx, gap).await?;
        }
        if let Some(range) = backlog {
            crate::block::queue_backfill_backlog(&mut tx, node_id, range, &created_at).await?;
        }
        sqlx::query("INSERT INTO node_recovery_state (node_id, boot_id, last_head, pending_from, pending_to, pending_trigger, pending_reason, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(node_id) DO UPDATE SET boot_id=excluded.boot_id,last_head=excluded.last_head,pending_from=excluded.pending_from,pending_to=excluded.pending_to,pending_trigger=excluded.pending_trigger,pending_reason=excluded.pending_reason,updated_at=excluded.updated_at")
            .bind(node_id.to_string())
            .bind(&boot_id)
            .bind(head as i64)
            .bind(pending.map(|value| value.0 as i64))
            .bind(pending.map(|value| value.1 as i64))
            .bind(pending_trigger)
            .bind(pending_reason)
            .bind(observed_at.to_string())
            .execute(&mut *tx)
            .await?;
        Ok(())
    }
    .await;
    match transaction_result {
        Ok(()) => tx.commit().await?,
        Err(error) => {
            tx.rollback().await?;
            return Err(error);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_gap_backfill(
    transport: &WebSocketBlockTransport,
    node: &InventoryNode,
    identity: NetworkIdentity,
    observed_at: Rfc3339,
    from_height: u64,
    to_height: u64,
    bounds: crate::block::BackfillBounds,
    trigger: crate::block::BackfillTrigger,
    live: Option<&crate::block::LiveHeadSubscription>,
) -> crate::block::BackfillOutcome {
    match live {
        Some(live) => {
            transport
                .gap_backfill_live(
                    live,
                    node.node_id,
                    identity,
                    observed_at,
                    from_height,
                    to_height,
                    bounds,
                    trigger,
                )
                .await
        }
        None => {
            transport
                .gap_backfill(
                    &node.rpc_endpoint,
                    node.node_id,
                    identity,
                    observed_at,
                    from_height,
                    to_height,
                    bounds,
                    trigger,
                )
                .await
        }
    }
}

async fn recover_node_blocks(
    store: &mut AgentStore,
    transport: &WebSocketBlockTransport,
    request: NodeRecoveryRequest<'_>,
) -> Result<bool, CollectionError> {
    let NodeRecoveryRequest {
        config,
        node,
        identity,
        boot_id,
        observed_at,
        reconnect_needed,
        live,
    } = request;
    let prior_recovery = sqlx::query_as::<_, NodeRecoveryState>(
        "SELECT boot_id, last_head, pending_from, pending_to, pending_trigger, pending_reason FROM node_recovery_state WHERE node_id=?",
    )
    .bind(node.node_id.to_string())
    .fetch_optional(store.connection())
    .await?;
    let head_result = match live {
        Some(live) => transport.current_head_live(live).await,
        None => transport.current_head_async(&node.rpc_endpoint).await,
    };
    let Ok(head) = head_result else {
        return Ok(false);
    };
    let boot_text = boot_id.to_string();
    let boot_changed =
        prior_recovery.as_ref().and_then(|row| row.0.as_deref()) != Some(boot_text.as_str());
    let plan = crate::block::plan_recovery(
        prior_recovery
            .as_ref()
            .and_then(|row| row.1)
            .map(|value| value as u64),
        head,
        boot_changed,
        reconnect_needed,
        false,
        None,
    );
    let bounds = crate::block::BackfillBounds {
        max_height_span: config.backfill.max_height_span,
        max_block_count: config.backfill.max_block_count,
        max_time: std::time::Duration::from_millis(config.backfill.max_time_ms),
    };
    if let Some(plan) = plan {
        let outcome = run_gap_backfill(
            transport,
            node,
            identity,
            observed_at,
            plan.from_height,
            plan.to_height,
            bounds,
            plan.trigger,
            live,
        )
        .await;
        let pending = outcome
            .gaps
            .first()
            .zip(outcome.gaps.last())
            .map(|(first, last)| (first.from_height, last.to_height));
        persist_recovery_state(
            store,
            node.node_id,
            NodeRecoveryWrite {
                expected: prior_recovery.clone(),
                boot_id: boot_text.clone(),
                head,
                pending,
                pending_trigger: pending
                    .as_ref()
                    .map(|_| format!("{:?}", plan.trigger).to_lowercase()),
                pending_reason: outcome.gaps.first().map(|gap| gap.reason.clone()),
                observed_at,
                backlog: outcome.remainder,
            },
            &outcome.summaries,
            &outcome.gaps,
        )
        .await?;
    } else {
        persist_recovery_state(
            store,
            node.node_id,
            NodeRecoveryWrite {
                expected: prior_recovery,
                boot_id: boot_text,
                head,
                pending: None,
                pending_trigger: None,
                pending_reason: None,
                observed_at,
                backlog: None,
            },
            &[],
            &[],
        )
        .await?;
    }
    Ok(true)
}

/// Take one bounded step through the lowest declared range a recovery could
/// not finish (issue #281). The range is already a declared History Gap, so a
/// step only adds the Block Summaries it recovered and leaves the rest queued;
/// it never declares the gap again. Returns whether a range was worked on.
async fn advance_backfill_backlog(
    store: &mut AgentStore,
    transport: &WebSocketBlockTransport,
    config: &AgentConfig,
    node: &InventoryNode,
    identity: NetworkIdentity,
    live: Option<&crate::block::LiveHeadSubscription>,
) -> Result<bool, CollectionError> {
    let Some(range) = crate::block::next_backfill_backlog(store.connection(), node.node_id).await?
    else {
        return Ok(false);
    };
    let bounds = crate::block::backlog_step_bounds(crate::block::BackfillBounds {
        max_height_span: config.backfill.max_height_span,
        max_block_count: config.backfill.max_block_count,
        max_time: std::time::Duration::from_millis(config.backfill.max_time_ms),
    });
    let observed_at = timestamp();
    let outcome = run_gap_backfill(
        transport,
        node,
        identity,
        observed_at,
        range.from_height,
        range.to_height,
        bounds,
        crate::block::BackfillTrigger::Backlog,
        live,
    )
    .await;
    let next = range.after_step(&outcome);
    let created_at = observed_at.to_string();
    let mut tx = store.write().await?;
    for summary in &outcome.summaries {
        store_block_summary_result(
            crate::block::insert_block_summary(&mut tx, summary, &created_at).await,
        )?;
    }
    crate::block::settle_backfill_backlog(&mut tx, node.node_id, range, next, &created_at).await?;
    tx.commit().await?;
    Ok(true)
}

const MAX_LIVE_HEAD_RESOLVE_ATTEMPTS: u32 = 3;

struct FailedLiveHead {
    height: u64,
    hash: platpulse_core::hex::Hash32,
    attempts: u32,
}

async fn persist_dropped_live_head(
    tx: &mut crate::database::WriteTx<'_>,
    node_id: NodeId,
    boot_id: BootId,
    height: u64,
    observed_at: Rfc3339,
    reason: String,
) -> Result<(), sqlx::Error> {
    let observed_at_text = observed_at.to_string();
    let already_accounted: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM block_summaries WHERE node_id = ? AND block_number = ? AND block_timestamp_ms BETWEEN 0 AND ?) OR EXISTS(SELECT 1 FROM history_gaps WHERE node_id = ? AND from_height <= ? AND to_height >= ? AND kind = 'unrecoverable_backfill')",
    )
    .bind(node_id.to_string())
    .bind(height as i64)
    .bind(platpulse_core::envelope::MAX_BLOCK_TIMESTAMP_MS as i64)
    .bind(node_id.to_string())
    .bind(height as i64)
    .bind(height as i64)
    .fetch_one(&mut **tx)
    .await?;
    if already_accounted == 0 {
        let gap = platpulse_core::gap::HistoryGap {
            node_id,
            kind: platpulse_core::gap::GapKind::UnrecoverableBackfill,
            from_height: height,
            to_height: height,
            reason: crate::truncate_utf8_bytes(&reason, 512).to_owned(),
            recorded_at: observed_at,
        };
        crate::block::insert_history_gap(tx, &gap).await?;
    }
    let current_last_head = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT last_head FROM node_recovery_state WHERE node_id = ?",
    )
    .bind(node_id.to_string())
    .fetch_optional(&mut **tx)
    .await?
    .flatten()
    .map(|value| value.max(0) as u64);
    let next_last_head = match current_last_head {
        None => Some(height),
        Some(prev) if height <= prev.saturating_add(1) => Some(prev.max(height)),
        Some(prev) => Some(prev),
    };
    sqlx::query(
        "INSERT INTO node_recovery_state (node_id, boot_id, last_head, pending_from, pending_to, pending_trigger, pending_reason, updated_at) VALUES (?, ?, ?, NULL, NULL, NULL, NULL, ?) ON CONFLICT(node_id) DO UPDATE SET boot_id=excluded.boot_id,last_head=excluded.last_head,pending_from=NULL,pending_to=NULL,pending_trigger=NULL,pending_reason=NULL,updated_at=excluded.updated_at",
    )
    .bind(node_id.to_string())
    .bind(boot_id.to_string())
    .bind(next_last_head.map(|value| value as i64))
    .bind(&observed_at_text)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn persist_resolved_live_head(
    tx: &mut crate::database::WriteTx<'_>,
    node_id: NodeId,
    boot_id: BootId,
    summary: &BlockSummary,
    jump_outcome: Option<&crate::block::BackfillOutcome>,
    observed_at_text: &str,
) -> Result<(), CollectionError> {
    if let Some(outcome) = jump_outcome {
        for backfill_summary in &outcome.summaries {
            store_block_summary_result(
                crate::block::insert_block_summary(tx, backfill_summary, observed_at_text).await,
            )?;
        }
        for gap in &outcome.gaps {
            crate::block::insert_history_gap(tx, gap).await?;
        }
        if let Some(range) = outcome.remainder {
            crate::block::queue_backfill_backlog(tx, node_id, range, observed_at_text).await?;
        }
    }
    store_block_summary_result(
        crate::block::insert_block_summary(tx, summary, observed_at_text).await,
    )?;
    sqlx::query(
        "INSERT INTO node_recovery_state (node_id, boot_id, last_head, pending_from, pending_to, pending_trigger, pending_reason, updated_at) VALUES (?, ?, ?, NULL, NULL, NULL, NULL, ?) ON CONFLICT(node_id) DO UPDATE SET boot_id=excluded.boot_id,last_head=CASE WHEN node_recovery_state.last_head IS NULL OR excluded.last_head > node_recovery_state.last_head THEN excluded.last_head ELSE node_recovery_state.last_head END,pending_from=NULL,pending_to=NULL,pending_trigger=NULL,pending_reason=NULL,updated_at=excluded.updated_at",
    )
    .bind(node_id.to_string())
    .bind(boot_id.to_string())
    .bind(summary.block_number as i64)
    .bind(observed_at_text)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Keep one Node's `newHeads` subscription open independently of report
/// assembly. Resolved Block Summaries are persisted immediately; the next
/// immutable report claims whatever summaries are pending at assembly time.
pub(crate) async fn run_node_block_worker(
    config: AgentConfig,
    node: InventoryNode,
    transport: WebSocketBlockTransport,
    cancel: CancellationToken,
    write_permit: AgentStoreWritePermit,
) -> BlockWorkerExit {
    run_node_block_worker_with_reconnect_delay(
        config,
        node,
        transport,
        cancel,
        write_permit,
        std::time::Duration::from_secs(1),
    )
    .await
}

async fn run_node_block_worker_with_reconnect_delay(
    config: AgentConfig,
    node: InventoryNode,
    transport: WebSocketBlockTransport,
    cancel: CancellationToken,
    write_permit: AgentStoreWritePermit,
    reconnect_delay: std::time::Duration,
) -> BlockWorkerExit {
    // The live Alloy channel can contain `max_heads` notifications while the
    // worker's queue already contains up to twice that amount. Reserve space
    // for both before cancellation drains the channel into the shutdown-owned
    // queue.
    let queue_capacity = transport.max_heads.saturating_mul(3).max(1);
    let mut subscription = HeadSubscription::new(node.node_id, queue_capacity);
    let mut failed_front_head: Option<FailedLiveHead> = None;
    let mut store = match AgentStore::open_with_write_permit(
        AgentDatabaseConfig::new(&config.state_db),
        write_permit,
    )
    .await
    {
        Ok(store) => store,
        Err(error) => {
            return BlockWorkerExit {
                subscription,
                error: Some(CollectionError::Store(error)),
            };
        }
    };

    loop {
        if cancel.is_cancelled() {
            return BlockWorkerExit {
                subscription,
                error: None,
            };
        }

        let latest = tokio::select! {
            _ = cancel.cancelled() => {
                return BlockWorkerExit { subscription, error: None };
            }
            result = load_last_report(&mut store) => match result {
                Ok(report) => report,
                Err(error) => {
                    return BlockWorkerExit {
                        subscription,
                        error: Some(CollectionError::Database(error)),
                    };
                }
            },
        };
        let Some((identity, boot_id)) = latest.and_then(|report| {
            report
                .nodes
                .iter()
                .find(|item| item.node_id == node.node_id)
                .and_then(|item| item.chain.network_identity.latest.clone())
                .map(|identity| (identity, report.boot_id))
        }) else {
            tokio::select! {
                _ = cancel.cancelled() => {
                    return BlockWorkerExit { subscription, error: None };
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
            }
            continue;
        };

        let live_result = tokio::select! {
            _ = cancel.cancelled() => {
                return BlockWorkerExit { subscription, error: None };
            }
            result = transport.open_live_head_subscription(&node.rpc_endpoint) => result,
        };
        let mut live = match live_result {
            Ok(live) => live,
            Err(_) => {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        return BlockWorkerExit { subscription, error: None };
                    }
                    _ = tokio::time::sleep(reconnect_delay) => {}
                }
                continue;
            }
        };
        let recovery_succeeded = match recover_node_blocks(
            &mut store,
            &transport,
            NodeRecoveryRequest {
                config: &config,
                node: &node,
                identity: identity.clone(),
                boot_id,
                observed_at: timestamp(),
                reconnect_needed: true,
                live: Some(&live),
            },
        )
        .await
        {
            Ok(succeeded) => succeeded,
            Err(error) => {
                return BlockWorkerExit {
                    subscription,
                    error: Some(error),
                };
            }
        };
        if recovery_succeeded {
            subscription.clear_loss();
        }
        let mut last_backlog_step = std::time::Instant::now();

        'connected: loop {
            while let Some(header) = subscription.front_header().cloned() {
                let observed_at = timestamp();
                let summary = match tokio::select! {
                    _ = cancel.cancelled() => {
                        transport.drain_live_heads(&mut live, &mut subscription);
                        return BlockWorkerExit { subscription, error: None };
                    }
                    result = transport.resolve_live_head(
                        &live,
                        node.node_id,
                        &header,
                        &identity,
                        observed_at,
                    ) => result,
                } {
                    Ok(summary) => {
                        failed_front_head = None;
                        summary
                    }
                    Err(error) => {
                        let is_identity_mismatch = matches!(
                            error,
                            crate::block::TransportError::Resolve(
                                crate::block::ResolveError::IdentityMismatch
                            )
                        );
                        let attempts = match &failed_front_head {
                            Some(failed)
                                if failed.height == header.block_number
                                    && failed.hash == header.block_hash =>
                            {
                                failed.attempts.saturating_add(1)
                            }
                            _ => 1,
                        };
                        if !is_identity_mismatch && attempts < MAX_LIVE_HEAD_RESOLVE_ATTEMPTS {
                            failed_front_head = Some(FailedLiveHead {
                                height: header.block_number,
                                hash: header.block_hash.clone(),
                                attempts,
                            });
                            tracing::warn!(
                                node_id = %node.node_id,
                                error = %error,
                                "Live head resolution failed at height {}; reconnecting to retry (attempt {attempts}/{MAX_LIVE_HEAD_RESOLVE_ATTEMPTS})",
                                header.block_number
                            );
                            break 'connected;
                        }
                        tracing::warn!(
                            node_id = %node.node_id,
                            error = %error,
                            "Dropping unresolvable live head at height {} after {attempts} attempt(s) and recording HistoryGap",
                            header.block_number
                        );
                        let reason = if is_identity_mismatch {
                            "live head resolution identity mismatch".to_owned()
                        } else {
                            format!(
                                "live head resolution failed after {attempts} attempts: {error}"
                            )
                        };
                        let write = tokio::select! {
                            _ = cancel.cancelled() => {
                                transport.drain_live_heads(&mut live, &mut subscription);
                                return BlockWorkerExit { subscription, error: None };
                            }
                            write = store.write() => write,
                        };
                        let drop_result = async {
                            let mut tx = write?;
                            let inner = persist_dropped_live_head(
                                &mut tx,
                                node.node_id,
                                boot_id,
                                header.block_number,
                                observed_at,
                                reason,
                            )
                            .await;
                            match inner {
                                Ok(()) => tx.commit().await,
                                Err(err) => {
                                    let _ = tx.rollback().await;
                                    Err(err)
                                }
                            }
                        }
                        .await;
                        if let Err(error) = drop_result {
                            return BlockWorkerExit {
                                subscription,
                                error: Some(CollectionError::Database(error)),
                            };
                        }
                        failed_front_head = None;
                        subscription.pop_front();
                        continue;
                    }
                };
                let last_head = match sqlx::query_scalar::<_, Option<i64>>(
                    "SELECT last_head FROM node_recovery_state WHERE node_id = ?",
                )
                .bind(node.node_id.to_string())
                .fetch_optional(store.connection())
                .await
                {
                    Ok(row) => row.flatten().map(|value| value.max(0) as u64),
                    Err(error) => {
                        return BlockWorkerExit {
                            subscription,
                            error: Some(CollectionError::Database(error)),
                        };
                    }
                };
                let jump_outcome = if let Some(previous_head) = last_head
                    && summary.block_number > previous_head.saturating_add(1)
                {
                    let bounds = crate::block::BackfillBounds {
                        max_height_span: config.backfill.max_height_span,
                        max_block_count: config.backfill.max_block_count,
                        max_time: std::time::Duration::from_millis(config.backfill.max_time_ms),
                    };
                    let outcome = tokio::select! {
                        _ = cancel.cancelled() => {
                            transport.drain_live_heads(&mut live, &mut subscription);
                            return BlockWorkerExit { subscription, error: None };
                        }
                        outcome = transport.gap_backfill_live(
                            &live,
                            node.node_id,
                            identity.clone(),
                            observed_at,
                            previous_head.saturating_add(1),
                            summary.block_number.saturating_sub(1),
                            bounds,
                            crate::block::BackfillTrigger::HeightJump,
                        ) => outcome,
                    };
                    Some(outcome)
                } else {
                    None
                };

                let observed_at_text = observed_at.to_string();
                let write = tokio::select! {
                    _ = cancel.cancelled() => {
                        transport.drain_live_heads(&mut live, &mut subscription);
                        return BlockWorkerExit { subscription, error: None };
                    }
                    write = store.write() => write,
                };
                let persist_result: Result<(), CollectionError> = async {
                    let mut tx = write?;
                    let inner = persist_resolved_live_head(
                        &mut tx,
                        node.node_id,
                        boot_id,
                        &summary,
                        jump_outcome.as_ref(),
                        &observed_at_text,
                    )
                    .await;
                    match inner {
                        Ok(()) => {
                            tx.commit().await?;
                            Ok(())
                        }
                        Err(err) => {
                            let _ = tx.rollback().await;
                            Err(err)
                        }
                    }
                }
                .await;
                if let Err(error) = persist_result {
                    return BlockWorkerExit {
                        subscription,
                        error: Some(error),
                    };
                }
                subscription.pop_front();
            }

            // Between live heads, take one bounded step through a range an
            // earlier recovery declared as a gap, at most once per second so
            // the subscription keeps priority.
            if last_backlog_step.elapsed() >= std::time::Duration::from_secs(1) {
                last_backlog_step = std::time::Instant::now();
                let step = tokio::select! {
                    _ = cancel.cancelled() => {
                        transport.drain_live_heads(&mut live, &mut subscription);
                        return BlockWorkerExit { subscription, error: None };
                    }
                    result = advance_backfill_backlog(
                        &mut store,
                        &transport,
                        &config,
                        &node,
                        identity.clone(),
                        Some(&live),
                    ) => result,
                };
                if let Err(error) = step {
                    return BlockWorkerExit {
                        subscription,
                        error: Some(error),
                    };
                }
            }

            let header = tokio::select! {
                _ = cancel.cancelled() => {
                    transport.drain_live_heads(&mut live, &mut subscription);
                    return BlockWorkerExit { subscription, error: None };
                }
                result = transport.receive_live_head(&mut live) => match result {
                    Ok(header) => header,
                    Err(crate::block::TransportError::HeadLagged
                        | crate::block::TransportError::MalformedHead(_)) => {
                        subscription.mark_loss();
                        break 'connected;
                    }
                    Err(_) => break 'connected,
                }
            };
            let header_height = header.block_number;
            if subscription.push(header).is_err() {
                break 'connected;
            }
            let write = tokio::select! {
                _ = cancel.cancelled() => {
                    transport.drain_live_heads(&mut live, &mut subscription);
                    return BlockWorkerExit { subscription, error: None };
                }
                write = store.write() => write,
            };
            let pending_result = async {
                let mut tx = write?;
                sqlx::query("INSERT INTO node_recovery_state (node_id, boot_id, last_head, pending_from, pending_to, pending_trigger, pending_reason, updated_at) VALUES (?, ?, NULL, ?, ?, 'live_head', 'live head awaiting resolution', ?) ON CONFLICT(node_id) DO UPDATE SET boot_id=excluded.boot_id, pending_from=excluded.pending_from, pending_to=excluded.pending_to, pending_trigger=excluded.pending_trigger, pending_reason=excluded.pending_reason, updated_at=excluded.updated_at")
                    .bind(node.node_id.to_string())
                    .bind(boot_id.to_string())
                    .bind(header_height as i64)
                    .bind(header_height as i64)
                    .bind(timestamp().to_string())
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await
            }
            .await;
            if pending_result.is_err() {
                break 'connected;
            }
        }
        transport.drain_live_heads(&mut live, &mut subscription);

        tokio::select! {
            _ = cancel.cancelled() => {
                transport.drain_live_heads(&mut live, &mut subscription);
                return BlockWorkerExit { subscription, error: None };
            }
            _ = tokio::time::sleep(reconnect_delay) => {}
        }
    }
}

/// Collect, persist, and include the normal per-Node subscription summaries in
/// the next immutable report. Each Node receives an independent subscription;
/// a transport failure is isolated and does not erase current observations.
pub async fn collect_and_persist_with_blocks<A: RpcAdapter>(
    config: &AgentConfig,
    adapter: &A,
    transport: &crate::block::WebSocketBlockTransport,
    subscriptions: &mut [crate::block::HeadSubscription],
) -> Result<String, CollectionError> {
    let _runtime_lock = crate::database::AgentRuntimeLock::acquire(&config.state_db)
        .map_err(|error| CollectionError::RuntimeOwnership(error.to_string()))?;
    collect_and_persist_with_blocks_with_permit(
        config,
        adapter,
        transport,
        subscriptions,
        AgentStoreWritePermit::new(),
    )
    .await
}

pub(crate) async fn collect_and_persist_with_blocks_with_permit<A: RpcAdapter>(
    config: &AgentConfig,
    adapter: &A,
    transport: &crate::block::WebSocketBlockTransport,
    subscriptions: &mut [crate::block::HeadSubscription],
    write_permit: AgentStoreWritePermit,
) -> Result<String, CollectionError> {
    let mut store = AgentStore::open_with_write_permit(
        AgentDatabaseConfig::new(&config.state_db),
        write_permit,
    )
    .await?;
    crate::reporting::ensure_spool_not_fatal(&mut store).await?;
    let state = crate::boot::read(store.connection())
        .await?
        .ok_or(CollectionError::NotEnrolled)?;
    let next = state
        .next_report()
        .ok_or(CollectionError::RecoveryRequired)?;
    let validated = config
        .validated_inventory()
        .map_err(|error| CollectionError::Identity(error.to_string()))?;
    // Refuse to declare an Inventory the Server would refuse (issue #181). A
    // Server-managed (v2) Agent declares content only and has no local revision
    // to guard.
    if !validated.server_managed_inventory {
        guard_inventory_declaration(&mut store, &validated.inventory).await?;
    }
    let clock_at = timestamp();
    let clock_skew = observe_clock_skew(config, clock_at).await;
    let previous = load_last_report(&mut store).await?;
    let data_directories = collect_directory_observations(
        &validated.data_directories,
        &validated.inventory,
        previous.as_ref(),
        clock_at,
    );
    let inventory = validated.inventory;
    let mut report = collect_report_with_data_directories(
        config,
        state.agent_id,
        state.agent_epoch,
        next.boot_id,
        next.report_sequence,
        inventory.clone(),
        adapter,
        clock_skew,
        &data_directories,
    )?;
    if let Some(previous) = previous.as_ref() {
        report.keep_last_good(previous);
    }
    for node in &inventory.nodes {
        let Some(identity) = report
            .nodes
            .iter()
            .find(|item| item.node_id == node.node_id)
            .and_then(|item| item.chain.network_identity.latest.clone())
        else {
            continue;
        };
        let mut reconnect_needed = false;
        let subscription = subscriptions
            .iter_mut()
            .find(|subscription| subscription.node_id() == node.node_id);
        let summaries_result = match subscription {
            Some(subscription) => {
                transport
                    .collect_node_summaries_into(
                        &node.rpc_endpoint,
                        subscription,
                        identity.clone(),
                        report.generated_at,
                    )
                    .await
            }
            None => {
                transport
                    .collect_node_summaries(
                        &node.rpc_endpoint,
                        node.node_id,
                        identity.clone(),
                        report.generated_at,
                    )
                    .await
            }
        };
        match summaries_result {
            Ok(summaries) => {
                for summary in summaries {
                    persist_collected_block_summary(
                        &mut store,
                        &summary,
                        &report.generated_at.to_string(),
                    )
                    .await?;
                }
            }
            Err(_) => reconnect_needed = true,
        }
        let recovery_succeeded = recover_node_blocks(
            &mut store,
            transport,
            NodeRecoveryRequest {
                config,
                node,
                identity: identity.clone(),
                boot_id: report.boot_id,
                observed_at: report.generated_at,
                reconnect_needed,
                live: None,
            },
        )
        .await?;
        // Issue #281: each round also advances one declared backlog range.
        advance_backfill_backlog(&mut store, transport, config, node, identity, None).await?;
        if recovery_succeeded {
            if let Some(subscription) = subscriptions
                .iter_mut()
                .find(|subscription| subscription.node_id() == node.node_id)
            {
                subscription.clear_loss();
            }
        }
    }
    report.boot_transition = next.boot_transition;
    report.previous_boot_id = next.previous_boot_id;
    let monitored_nodes = report
        .inventory
        .nodes
        .iter()
        .map(|node| node.node_id)
        .collect::<Vec<_>>();
    report.block_summaries = load_block_summaries(&mut store, &monitored_nodes).await?;
    report.history_gaps = crate::block::load_history_gaps(&mut store, &monitored_nodes).await?;
    report.host.spool = ok(
        spool_diagnostics_for_transition(
            current_spool_diagnostics(&mut store).await?,
            report.boot_transition,
        ),
        report.generated_at,
    );
    let body =
        serialize_bounded_report(&mut store, &mut report, validated.server_managed_inventory)
            .await?;
    let queued = crate::spool::NewReport::from_body(body).map_err(CollectionError::Report)?;
    let now = report.generated_at.to_string();
    let mut tx = store.write().await?;
    let transaction_result: Result<(), CollectionError> = async {
        if !crate::spool::enqueue(&mut tx, &queued).await? {
            return Err(CollectionError::ConcurrentStateChange);
        }
        if !crate::boot::record_report(
            &mut tx,
            &state,
            report.boot_id,
            report.report_sequence,
            &now,
        )
        .await?
        {
            return Err(CollectionError::ConcurrentStateChange);
        }
        record_inventory_revision(&mut tx, &report, validated.server_managed_inventory, &now)
            .await?;
        Ok(())
    }
    .await;
    match transaction_result {
        Ok(()) => tx.commit().await?,
        Err(error) => {
            tx.rollback().await?;
            return Err(error);
        }
    }
    crate::reporting::enforce_spool_policy(&mut store, &SpoolPolicy::default(), &now)
        .await
        .map_err(CollectionError::Report)?;
    store.close().await?;
    Ok(queued.body_sha256().to_owned())
}

fn spool_diagnostics_for_transition(
    mut diagnostics: SpoolDiagnostics,
    transition: BootTransition,
) -> SpoolDiagnostics {
    if transition == BootTransition::DrainedPrevious {
        crate::shutdown_record::ShutdownRecord::Running.describe(&mut diagnostics);
    }
    diagnostics
}

/// Record the Inventory revision a stored report declared. A Server-managed
/// (v2) Agent never declares a revision, so the legacy local column records 0
/// rather than an invented value.
async fn record_inventory_revision(
    tx: &mut crate::database::WriteTx<'_>,
    report: &AgentReport,
    server_managed_inventory: bool,
    now: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE agent_state SET inventory_revision=?, updated_at=? WHERE singleton=1")
        .bind(if server_managed_inventory {
            0
        } else {
            report.inventory.revision as i64
        })
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Read bounded local delivery state for the next immutable report.
pub(crate) async fn current_spool_diagnostics(
    store: &mut AgentStore,
) -> Result<SpoolDiagnostics, sqlx::Error> {
    let row = sqlx::query_as::<_, (i64, i64, i64, Option<String>)>(
        "SELECT COUNT(*), COALESCE(SUM(body_bytes), 0), COALESCE(MAX(in_flight), 0), MIN(created_at) FROM reports",
    )
    .fetch_one(store.connection())
    .await?;
    let failure = sqlx::query_as::<_, (Option<String>, Option<String>)>(
        "SELECT last_error, last_error_at FROM delivery_diagnostics WHERE singleton = 1",
    )
    .fetch_optional(store.connection())
    .await?;
    let oldest_queued_age_ms = row
        .3
        .as_deref()
        .and_then(|value| {
            time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
                .ok()
                .and_then(|created| {
                    (OffsetDateTime::now_utc() - created)
                        .whole_milliseconds()
                        .try_into()
                        .ok()
                })
        })
        .unwrap_or(0);
    let state = sqlx::query_as::<_, (i64, i64, i64, Option<i64>, Option<i64>, Option<String>, Option<String>, Option<i64>, Option<i64>, i64, Option<String>, i64, i64, i64, i64, String)>(
        "SELECT max_bytes, max_age_seconds, dropped_reports, dropped_sequence_from, dropped_sequence_to, dropped_time_from, dropped_time_to, dropped_height_from, dropped_height_to, pending_history_gaps, store_error, report_too_large, store_fatal, dropped_samples, preflush_bytes, updated_at FROM spool_state WHERE singleton=1",
    ).fetch_optional(store.connection()).await?;
    let (
        capacity_bytes,
        max_age_seconds,
        dropped_reports,
        dropped_sequence_from,
        dropped_sequence_to,
        dropped_time_from,
        dropped_time_to,
        dropped_height_from,
        dropped_height_to,
        pending_history_gaps,
        store_error,
        report_too_large,
        store_fatal,
        dropped_samples,
        _,
        _,
    ) = state.unwrap_or((
        MAX_SPOOL_BYTES as i64,
        MAX_SPOOL_AGE_SECONDS as i64,
        0,
        None,
        None,
        None,
        None,
        None,
        None,
        0,
        None,
        0,
        0,
        0,
        PREFLUSH_SPOOL_BYTES as i64,
        String::new(),
    ));
    let shutdown = sqlx::query_as::<_, (Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<i64>, Option<String>, Option<i64>, Option<i64>)>(
        "SELECT shutdown_state, shutdown_started_at, shutdown_deadline_at, shutdown_finished_at, shutdown_last_error, shutdown_forced, shutdown_report_id, shutdown_unresolved_from, shutdown_unresolved_to FROM agent_state WHERE singleton=1",
    ).fetch_optional(store.connection()).await?;
    let (
        shutdown_state,
        shutdown_started_at,
        shutdown_deadline_at,
        shutdown_finished_at,
        shutdown_last_error,
        shutdown_forced,
        shutdown_report_id,
        shutdown_unresolved_from,
        shutdown_unresolved_to,
    ) = shutdown.unwrap_or((None, None, None, None, None, None, None, None, None));
    Ok(SpoolDiagnostics {
        queued_bytes: row.1.max(0) as u64,
        queued_reports: row.0.max(0) as u64,
        oldest_queued_age_ms,
        dropped_reports: dropped_reports.max(0) as u64,
        dropped_samples: dropped_samples.max(0) as u64,
        in_flight: Some(row.2 != 0),
        last_delivery_error: failure.as_ref().and_then(|value| value.0.clone()),
        last_delivery_at: failure
            .and_then(|value| value.1)
            .and_then(|value| value.parse().ok()),
        capacity_bytes: Some(capacity_bytes.max(0) as u64),
        max_age_seconds: Some(max_age_seconds.max(0) as u64),
        dropped_sequence_range: dropped_sequence_from
            .zip(dropped_sequence_to)
            .map(|(from, to)| (from.max(0) as u64, to.max(0) as u64)),
        dropped_time_range: dropped_time_from
            .zip(dropped_time_to)
            .and_then(|(from, to)| Some((from.parse().ok()?, to.parse().ok()?))),
        dropped_height_range: dropped_height_from
            .zip(dropped_height_to)
            .map(|(from, to)| (from.max(0) as u64, to.max(0) as u64)),
        pending_history_gaps: Some(pending_history_gaps.max(0) as u64),
        report_too_large: Some(report_too_large != 0),
        store_fatal: Some(store_fatal != 0),
        store_error,
        shutdown_state,
        shutdown_started_at: shutdown_started_at.and_then(|value| value.parse().ok()),
        shutdown_deadline_at: shutdown_deadline_at.and_then(|value| value.parse().ok()),
        shutdown_finished_at: shutdown_finished_at.and_then(|value| value.parse().ok()),
        shutdown_unresolved_range: shutdown_unresolved_from
            .zip(shutdown_unresolved_to)
            .map(|(from, to)| (from.max(0) as u64, to.max(0) as u64)),
        shutdown_last_error,
        shutdown_forced: Some(shutdown_forced == Some(1)),
        shutdown_report_id: shutdown_report_id.and_then(|value| value.parse().ok()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::AgentDatabaseConfig;
    use crate::spool::{apply_receipt, apply_receipt_typed};
    use platpulse_core::observation::{PeerCurrent, PeerDirection};
    use platpulse_core::{
        InventoryAcceptance, InventoryDisposition, NodeCurrentDisposition, ReceiptDisposition,
        ReportReceipt,
    };
    use sha2::Digest;
    use tempfile::tempdir;

    #[tokio::test]
    async fn stale_recovery_outcome_rolls_back_before_writing_gaps() {
        let directory = tempdir().unwrap();
        let mut store =
            AgentStore::open(AgentDatabaseConfig::new(directory.path().join("agent.db")))
                .await
                .unwrap();
        let node_id: NodeId = "0195f2a1-0014-4014-8014-000000000014".parse().unwrap();
        sqlx::query(
            "INSERT INTO node_recovery_state (node_id, boot_id, last_head, pending_from, pending_to, pending_trigger, pending_reason, updated_at) VALUES (?, ?, ?, NULL, NULL, NULL, NULL, ?)",
        )
        .bind(node_id.to_string())
        .bind("new-boot")
        .bind(10_i64)
        .bind("2026-01-01T00:00:00Z")
        .execute(store.connection())
        .await
        .unwrap();
        let gap = crate::shutdown::shutdown_gap(
            node_id,
            (11, 12),
            "2026-01-01T00:00:00Z".parse().unwrap(),
            "stale recovery outcome",
        );
        let result = persist_recovery_state(
            &mut store,
            node_id,
            NodeRecoveryWrite {
                expected: Some((Some("old-boot".to_owned()), Some(9), None, None, None, None)),
                boot_id: "old-boot".to_owned(),
                head: 12,
                pending: Some((11, 12)),
                pending_trigger: Some("backfill".to_owned()),
                pending_reason: Some("stale".to_owned()),
                observed_at: "2026-01-01T00:00:01Z".parse().unwrap(),
                backlog: Some((11, 12)),
            },
            &[],
            &[gap],
        )
        .await;
        assert!(matches!(
            result,
            Err(CollectionError::ConcurrentStateChange)
        ));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM history_gaps")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM backfill_backlog")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            0,
            "a stale outcome queues no backlog either"
        );

        // The current owner's outcome declares the gap and queues the same
        // range for later bounded steps in the one transaction (issue #281).
        persist_recovery_state(
            &mut store,
            node_id,
            NodeRecoveryWrite {
                expected: Some((
                    Some("new-boot".to_owned()),
                    Some(10),
                    None,
                    None,
                    None,
                    None,
                )),
                boot_id: "new-boot".to_owned(),
                head: 12,
                pending: Some((11, 12)),
                pending_trigger: Some("backfill".to_owned()),
                pending_reason: Some("exceeded".to_owned()),
                observed_at: "2026-01-01T00:00:01Z".parse().unwrap(),
                backlog: Some((11, 12)),
            },
            &[],
            &[crate::shutdown::shutdown_gap(
                node_id,
                (11, 12),
                "2026-01-01T00:00:01Z".parse().unwrap(),
                "exceeded",
            )],
        )
        .await
        .unwrap();
        assert_eq!(
            crate::block::next_backfill_backlog(store.connection(), node_id)
                .await
                .unwrap(),
            Some(crate::block::BacklogRange::declared((11, 12)))
        );
    }

    fn snapshot() -> RpcSnapshot {
        RpcSnapshot {
            client_version: "fake-platon/1.0".into(),
            namespaces: vec!["platon".into(), "net".into()],
            methods: vec!["platon_blockNumber".into()],
            network_identity: NetworkIdentity {
                genesis_hash: "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .parse()
                    .unwrap(),
                chain_id: 210425,
                p2p_network_id: 210425,
                address_hrp: Some("lat".into()),
            },
            node_key_fingerprint: "0xdddddddddddddddddddddddddddddddddddddddd"
                .parse()
                .unwrap(),
            sync: ProbeValue::Supported(SyncCurrent {
                syncing: false,
                current_block: 100,
                highest_block: 100,
                pulled_states: 10,
                known_states: 10,
            }),
            consensus: ProbeValue::Supported(ConsensusCurrent {
                epoch: 1,
                view_number: 2,
                validator: true,
                highest_qc_block: 99,
                highest_lock_block: 98,
                highest_commit_block: 97,
            }),
            peers: ProbeValue::Supported(PeerSnapshot { peers: vec![] }),
            enode: None,
        }
    }

    #[test]
    fn scripted_adapter_builds_valid_one_node_report() {
        let dir = tempdir().unwrap();
        let config = AgentConfig {
            config_path: dir.path().join("agent.toml"),
            server_url: "https://example.com".into(),
            credential_file: dir.path().join("credential"),
            state_db: dir.path().join("agent.db"),
            collection_interval_seconds: 5,
            backfill: crate::config::BackfillConfig::default(),
            spool: crate::config::SpoolConfig::default(),
        };
        let inventory: NodeInventory = serde_json::from_str(r#"{"revision":1,"nodes":[{"node_id":"0195f2a1-0014-4014-8014-000000000014","network_key":"platon-mainnet","rpc_endpoint":"ws://127.0.0.1:6790"}]}"#).unwrap();
        let report = collect_report(
            &config,
            "0195f2a1-0011-4011-8011-000000000011".parse().unwrap(),
            1,
            "0195f2a1-0012-4012-8012-000000000012".parse().unwrap(),
            1,
            inventory,
            &ScriptedRpcAdapter::new(snapshot()),
        )
        .unwrap();
        assert_eq!(report.validate(), Ok(()));
        assert_eq!(
            report.nodes[0]
                .chain
                .rpc
                .latest
                .as_ref()
                .unwrap()
                .client_version,
            "fake-platon/1.0"
        );
        assert_eq!(
            report.host.cpu_percent.attempted_at,
            report.host.cpu_percent.latest_observed_at
        );
        assert_eq!(report.host.cpu_percent.state_revision, 1);
        assert_eq!(report.host.cpu_percent.value_revision, 1);
        assert_eq!(
            report.nodes[0].chain.rpc.attempted_at,
            report.nodes[0].chain.rpc.latest_observed_at
        );
        assert_eq!(report.nodes[0].chain.rpc.state_revision, 1);
        assert_eq!(report.nodes[0].chain.rpc.value_revision, 1);
        assert_eq!(
            report.nodes[0]
                .chain
                .rpc
                .latest
                .as_ref()
                .unwrap()
                .namespaces,
            ["platon", "net"]
        );
    }

    #[test]
    fn process_supervisor_capability_follows_declared_selectors() {
        let dir = tempdir().unwrap();
        let config = AgentConfig {
            config_path: dir.path().join("agent.toml"),
            server_url: "https://example.com".into(),
            credential_file: dir.path().join("credential"),
            state_db: dir.path().join("agent.db"),
            collection_interval_seconds: 5,
            backfill: crate::config::BackfillConfig::default(),
            spool: crate::config::SpoolConfig::default(),
        };
        let supervisor_inventory: NodeInventory = serde_json::from_str(
            r#"{"revision":1,"nodes":[{"node_id":"0195f2a1-0014-4014-8014-000000000014","network_key":"platon-mainnet","rpc_endpoint":"ws://127.0.0.1:6790","process":{"kind":"supervisor","program":"validators:platon-validator-a"}},{"node_id":"0195f2a1-0015-4015-8015-000000000015","network_key":"platon-mainnet","rpc_endpoint":"ws://127.0.0.1:6791"}]}"#
        )
        .unwrap();
        let report = collect_report(
            &config,
            "0195f2a1-0011-4011-8011-000000000011".parse().unwrap(),
            1,
            "0195f2a1-0012-4012-8012-000000000012".parse().unwrap(),
            1,
            supervisor_inventory,
            &ScriptedRpcAdapter::new(snapshot()),
        )
        .unwrap();
        assert!(
            report
                .agent_capabilities
                .contains(&AgentCapability::ProcessSupervisor)
        );
        assert!(
            !report
                .agent_capabilities
                .contains(&AgentCapability::ProcessSystemd)
        );
        // The Node without a selector stays Disabled, never 0 or Healthy.
        assert_eq!(report.nodes[1].process.status, ComponentStatus::Disabled);
        assert!(report.nodes[1].process.latest.is_none());

        // Without any declared selector the capability is not broadcast.
        let bare_inventory: NodeInventory = serde_json::from_str(
            r#"{"revision":1,"nodes":[{"node_id":"0195f2a1-0014-4014-8014-000000000014","network_key":"platon-mainnet","rpc_endpoint":"ws://127.0.0.1:6790"}]}"#
        )
        .unwrap();
        let bare = collect_report(
            &config,
            "0195f2a1-0011-4011-8011-000000000011".parse().unwrap(),
            1,
            "0195f2a1-0012-4012-8012-000000000012".parse().unwrap(),
            1,
            bare_inventory,
            &ScriptedRpcAdapter::new(snapshot()),
        )
        .unwrap();
        assert!(
            !bare
                .agent_capabilities
                .contains(&AgentCapability::ProcessSupervisor)
        );
        assert_eq!(bare.nodes[0].process.status, ComponentStatus::Disabled);
    }

    #[test]
    fn two_nodes_are_collected_independently_and_host_is_shared() {
        let dir = tempdir().unwrap();
        let config = AgentConfig {
            config_path: dir.path().join("agent.toml"),
            server_url: "https://example.com".into(),
            credential_file: dir.path().join("credential"),
            state_db: dir.path().join("agent.db"),
            collection_interval_seconds: 5,
            backfill: crate::config::BackfillConfig::default(),
            spool: crate::config::SpoolConfig::default(),
        };
        let first_endpoint: RpcEndpoint = "ws://127.0.0.1:6790".parse().unwrap();
        let second_endpoint: RpcEndpoint = "ws://127.0.0.1:6791".parse().unwrap();
        let first_id = "0195f2a1-0014-4014-8014-000000000014";
        let second_id = "0195f2a1-0015-4015-8015-000000000015";
        let inventory: NodeInventory = serde_json::from_str(&format!(
            r#"{{"revision":1,"nodes":[{{"node_id":"{first_id}","network_key":"platon-mainnet","rpc_endpoint":"{}"}},{{"node_id":"{second_id}","network_key":"platon-testnet","rpc_endpoint":"{}"}}]}}"#,
            first_endpoint.as_str(), second_endpoint.as_str()
        ))
        .unwrap();
        let adapter = ScriptedRpcAdapter::for_nodes([
            (first_endpoint.clone(), snapshot()),
            (
                second_endpoint.clone(),
                RpcSnapshot {
                    client_version: "fake-platon/testnet".into(),
                    namespaces: vec!["platon".into()],
                    methods: vec!["platon_blockNumber".into()],
                    network_identity: snapshot().network_identity,
                    node_key_fingerprint: "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
                        .parse()
                        .unwrap(),
                    enode: None,
                    sync: ProbeValue::Unsupported,
                    consensus: ProbeValue::Unsupported,
                    peers: ProbeValue::Unsupported,
                },
            ),
        ])
        .fail_endpoint(&first_endpoint);
        let report = collect_report(
            &config,
            "0195f2a1-0011-4011-8011-000000000011".parse().unwrap(),
            1,
            "0195f2a1-0012-4012-8012-000000000012".parse().unwrap(),
            1,
            inventory,
            &adapter,
        )
        .unwrap();
        assert_eq!(report.nodes.len(), 2);
        assert!(report.host.memory.latest.unwrap().total_bytes > 0);
        assert_eq!(report.nodes[0].node_id.to_string(), first_id);
        assert_eq!(report.nodes[0].chain.rpc.status, ComponentStatus::Error);
        assert_eq!(report.nodes[0].chain.rpc.latest, None);
        assert_eq!(report.nodes[1].node_id.to_string(), second_id);
        assert_eq!(report.nodes[1].chain.rpc.status, ComponentStatus::Ok);
        assert_eq!(
            report.nodes[0].chain.peers.as_ref().unwrap().status,
            ComponentStatus::Error
        );
        assert_eq!(
            report.nodes[1].chain.peers.as_ref().unwrap().status,
            ComponentStatus::Unsupported
        );
        assert_eq!(
            report.nodes[1]
                .chain
                .rpc
                .latest
                .as_ref()
                .unwrap()
                .client_version,
            "fake-platon/testnet"
        );
    }

    #[test]
    fn peer_outcomes_are_independent_and_non_empty_values_are_typed() {
        let dir = tempdir().unwrap();
        let config = AgentConfig {
            config_path: dir.path().join("agent.toml"),
            server_url: "https://example.com".into(),
            credential_file: dir.path().join("credential"),
            state_db: dir.path().join("agent.db"),
            collection_interval_seconds: 5,
            backfill: crate::config::BackfillConfig::default(),
            spool: crate::config::SpoolConfig::default(),
        };
        let first_endpoint: RpcEndpoint = "ws://127.0.0.1:6790".parse().unwrap();
        let second_endpoint: RpcEndpoint = "ws://127.0.0.1:6791".parse().unwrap();
        let first_id = "0195f2a1-0014-4014-8014-000000000014";
        let second_id = "0195f2a1-0015-4015-8015-000000000015";
        let inventory: NodeInventory = serde_json::from_str(&format!(
            r#"{{"revision":1,"nodes":[{{"node_id":"{first_id}","network_key":"platon-mainnet","rpc_endpoint":"{}"}},{{"node_id":"{second_id}","network_key":"platon-testnet","rpc_endpoint":"{}"}}]}}"#,
            first_endpoint.as_str(),
            second_endpoint.as_str()
        ))
        .unwrap();
        let mut first = snapshot();
        first.peers = ProbeValue::Supported(PeerSnapshot {
            peers: vec![PeerCurrent {
                peer_id: "peer-a".to_owned(),
                remote_ip: Some("203.0.113.4".to_owned()),
                direction: PeerDirection::Inbound,
                trusted: true,
                static_peer: false,
                consensus_peer: true,
                client_name: Some("PlatON/v1.5.1".to_owned()),
                caps: vec!["cbft/1".to_owned()],
                cbft_protocol_version: Some(1),
                cbft_highest_qc_block: Some(100),
                cbft_locked_block: Some(99),
                cbft_commit_block: Some(98),
            }],
        });
        let mut second = snapshot();
        second.peers = ProbeValue::Error("admin_peers failed".to_owned());
        let adapter =
            ScriptedRpcAdapter::for_nodes([(first_endpoint, first), (second_endpoint, second)]);
        let report = collect_report(
            &config,
            "0195f2a1-0011-4011-8011-000000000011".parse().unwrap(),
            1,
            "0195f2a1-0012-4012-8012-000000000012".parse().unwrap(),
            1,
            inventory,
            &adapter,
        )
        .unwrap();
        assert_eq!(
            report.nodes[0].chain.peers.as_ref().unwrap().status,
            ComponentStatus::Ok
        );
        assert_eq!(
            report.nodes[0]
                .chain
                .peers
                .as_ref()
                .unwrap()
                .latest
                .as_ref()
                .unwrap()
                .peers[0]
                .peer_id,
            "peer-a"
        );
        assert_eq!(
            report.nodes[1].chain.peers.as_ref().unwrap().status,
            ComponentStatus::Error
        );
        assert!(
            report.nodes[1]
                .chain
                .peers
                .as_ref()
                .unwrap()
                .latest
                .is_none()
        );
    }

    #[test]
    fn node_error_does_not_overwrite_other_nodes() {
        let node = collect_node(
            crate::process::disabled(),
            &platpulse_core::inventory::InventoryNode {
                node_id: "0195f2a1-0014-4014-8014-000000000014".parse().unwrap(),
                display_name: None,
                network_key: "platon-mainnet".parse().unwrap(),
                rpc_endpoint: "ws://127.0.0.1:6790".parse().unwrap(),
                process: None,
            },
            None,
            None,
            timestamp(),
            &FailClosedRpcAdapter,
        );
        assert_eq!(node.chain.rpc.status, ComponentStatus::Error);
        assert!(node.chain.rpc.error.is_some());
        assert_eq!(node.chain.sync.status, ComponentStatus::Error);
    }

    #[test]
    fn failed_directory_scan_is_cached_for_the_full_sample_interval() {
        let mut previous: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let last_good = "2026-08-20T00:00:00Z".parse().unwrap();
        let failed_at = "2026-08-20T00:05:00Z".parse().unwrap();
        previous.nodes[0].data_directory_size_bytes = Some(ComponentObservation {
            status: ComponentStatus::Error,
            attempted_at: Some(failed_at),
            latest_observed_at: Some(last_good),
            received_at: None,
            state_revision: 2,
            value_revision: 1,
            latest: Some(42),
            error: Some(BoundedError {
                code: "data_directory_scan_failed".to_owned(),
                message: "PlatON data directory could not be measured".to_owned(),
            }),
        });
        previous.nodes[0].data_directory_capacity_bytes = Some(ComponentObservation {
            status: ComponentStatus::Error,
            attempted_at: Some(failed_at),
            latest_observed_at: Some(last_good),
            received_at: None,
            state_revision: 2,
            value_revision: 1,
            latest: Some(100),
            error: Some(BoundedError {
                code: "data_directory_capacity_failed".to_owned(),
                message: "PlatON data directory filesystem capacity could not be measured"
                    .to_owned(),
            }),
        });
        let mut paths = HashMap::new();
        paths.insert(
            previous.nodes[0].node_id,
            std::path::PathBuf::from("/definitely/missing/platon-data"),
        );

        let inventory = previous.inventory.clone();
        let observations = collect_directory_observations(
            &paths,
            &inventory,
            Some(&previous),
            "2026-08-20T00:05:01Z".parse().unwrap(),
        );

        assert_eq!(
            observations[&previous.nodes[0].node_id]
                .size_bytes
                .attempted_at,
            Some(failed_at)
        );
    }

    #[test]
    fn disabled_directory_advances_state_without_rewinding_value_revision() {
        let mut previous: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        previous.nodes[0].data_directory_size_bytes = Some(ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some("2026-08-20T00:00:00Z".parse().unwrap()),
            latest_observed_at: Some("2026-08-20T00:00:00Z".parse().unwrap()),
            received_at: None,
            state_revision: 7,
            value_revision: 9,
            latest: Some(42),
            error: None,
        });
        let inventory = previous.inventory.clone();

        let observations = collect_directory_observations(
            &HashMap::new(),
            &inventory,
            Some(&previous),
            "2026-08-20T00:05:00Z".parse().unwrap(),
        );
        let observation = &observations[&previous.nodes[0].node_id];

        assert_eq!(observation.size_bytes.status, ComponentStatus::Disabled);
        assert_eq!(observation.size_bytes.state_revision, 8);
        assert_eq!(observation.size_bytes.value_revision, 9);
        assert_eq!(observation.size_bytes.latest, None);
    }

    #[test]
    fn precollected_directory_cache_preserves_restart_value_and_advances_revision() {
        let mut previous: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let previous_observation = ComponentObservation {
            status: ComponentStatus::Ok,
            attempted_at: Some("2026-08-20T00:00:00Z".parse().unwrap()),
            latest_observed_at: Some("2026-08-20T00:00:00Z".parse().unwrap()),
            received_at: None,
            state_revision: 4,
            value_revision: 6,
            latest: Some(42),
            error: None,
        };
        previous.nodes[0].data_directory_size_bytes = Some(previous_observation.clone());
        previous.nodes[0].data_directory_capacity_bytes =
            Some(ok(100_u64, "2026-08-20T00:00:00Z".parse().unwrap()));
        let node_id = previous.nodes[0].node_id;

        let starting = reconcile_precollected_directory_observations(
            HashMap::from([(
                node_id,
                crate::data_directory::DataDirectoryObservations {
                    size_bytes: crate::data_directory::starting(
                        "2026-08-20T00:00:00Z".parse().unwrap(),
                    ),
                    capacity_bytes: crate::data_directory::starting(
                        "2026-08-20T00:00:00Z".parse().unwrap(),
                    ),
                },
            )]),
            &previous.inventory,
            Some(&previous),
        );
        assert_eq!(starting[&node_id].size_bytes, previous_observation);

        let changed = reconcile_precollected_directory_observations(
            HashMap::from([(
                node_id,
                crate::data_directory::DataDirectoryObservations {
                    size_bytes: ok(43_u64, "2026-08-20T00:05:00Z".parse().unwrap()),
                    capacity_bytes: ok(101_u64, "2026-08-20T00:05:00Z".parse().unwrap()),
                },
            )]),
            &previous.inventory,
            Some(&previous),
        );
        assert_eq!(changed[&node_id].size_bytes.state_revision, 4);
        assert_eq!(changed[&node_id].size_bytes.value_revision, 7);
        assert_eq!(changed[&node_id].size_bytes.latest, Some(43));
    }

    #[test]
    fn closing_report_reuses_configured_directory_observation() {
        let mut previous: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let observation = ok(42_u64, "2026-08-20T00:00:00Z".parse().unwrap());
        previous.nodes[0].data_directory_size_bytes = Some(observation.clone());
        previous.nodes[0].data_directory_capacity_bytes =
            Some(ok(100_u64, "2026-08-20T00:00:00Z".parse().unwrap()));
        let mut paths = HashMap::new();
        paths.insert(
            previous.nodes[0].node_id,
            std::path::PathBuf::from("/configured/platon-data"),
        );

        let observations = closing_directory_observations(
            &paths,
            &previous.inventory,
            Some(&previous),
            "2026-08-20T00:05:00Z".parse().unwrap(),
        );

        assert_eq!(
            observations[&previous.nodes[0].node_id].size_bytes,
            observation
        );
    }

    #[test]
    fn starting_directory_observation_without_a_previous_report_is_reportable() {
        // A configured data directory has no persisted previous observation on
        // the first boot, or during crash recovery before the first report is
        // persisted. While the first scan is in flight the assembled report
        // must still satisfy the Observation Envelope invariants.
        let previous: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let node_id = previous.nodes[0].node_id;

        let mut paths = HashMap::new();
        paths.insert(node_id, std::path::PathBuf::from("/configured/platon-data"));
        let closing = closing_directory_observations(
            &paths,
            &previous.inventory,
            None,
            "2026-08-20T00:05:00Z".parse().unwrap(),
        );
        let precollected = reconcile_precollected_directory_observations(
            HashMap::from([(
                node_id,
                crate::data_directory::starting_observations(
                    "2026-08-20T00:05:00Z".parse().unwrap(),
                ),
            )]),
            &previous.inventory,
            None,
        );

        for (label, observations) in [("closing", closing), ("precollected", precollected)] {
            let mut report = previous.clone();
            report.nodes[0].data_directory_size_bytes =
                Some(observations[&node_id].size_bytes.clone());
            report.nodes[0].data_directory_capacity_bytes =
                Some(observations[&node_id].capacity_bytes.clone());
            report
                .validate()
                .unwrap_or_else(|error| panic!("{label}: {error}"));
        }
    }

    #[test]
    fn multiple_nodes_keep_distinct_directory_measurements() {
        let temp = tempdir().unwrap();
        let first_path = temp.path().join("first");
        let second_path = temp.path().join("second");
        std::fs::create_dir_all(&first_path).unwrap();
        std::fs::create_dir_all(&second_path).unwrap();
        std::fs::write(first_path.join("data"), vec![0_u8; 3]).unwrap();
        std::fs::write(second_path.join("data"), vec![0_u8; 7]).unwrap();
        let previous: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let mut inventory = previous.inventory.clone();
        let second_id: NodeId = "0195f2a1-0099-4099-8099-000000000099".parse().unwrap();
        let mut second_node = inventory.nodes[0].clone();
        second_node.node_id = second_id;
        inventory.nodes.push(second_node);
        let mut paths = HashMap::new();
        paths.insert(inventory.nodes[0].node_id, first_path);
        paths.insert(second_id, second_path);

        let observations = collect_directory_observations(
            &paths,
            &inventory,
            None,
            "2026-08-20T00:00:00Z".parse().unwrap(),
        );

        assert_eq!(
            observations[&inventory.nodes[0].node_id].size_bytes.latest,
            Some(3)
        );
        assert_eq!(observations[&second_id].size_bytes.latest, Some(7));
    }

    #[test]
    fn fail_closed_adapter_never_fabricates_rpc_data() {
        let endpoint: RpcEndpoint = "ws://127.0.0.1:6790".parse().unwrap();
        let error = FailClosedRpcAdapter.collect(&endpoint).unwrap_err();
        assert!(error.to_string().contains("not configured"));
    }

    #[tokio::test]
    async fn collect_and_persist_advances_state_with_report_atomically() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("agent.toml");
        let db_path = dir.path().join("agent.db");
        std::fs::write(
            &config_path,
            format!(
                "server_url=\"https://example.com\"\ncredential_file=\"{}/credential\"\nstate_db=\"{}\"\ninventory_revision=1\nnodes=[{{node_id=\"0195f2a1-0014-4014-8014-000000000014\",network_key=\"platon-mainnet\",rpc_endpoint=\"ws://127.0.0.1:6790\"}}]\n",
                dir.path().display(),
                db_path.display()
            ),
        )
        .unwrap();
        let config = AgentConfig::resolve(&config_path).unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, report_sequence, inventory_revision, updated_at) VALUES (1, ?, 3, 4, 1, ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO block_summaries (node_id, block_number, block_hash, parent_hash, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp, block_timestamp_ms, observed_at, transaction_count, block_interval_ms, source, coinbase, seal_signer_match, protocol_proposer_kind, attribution_reason, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind("0195f2a1-0014-4014-8014-000000000014")
            .bind(9_i64)
            .bind(format!("0x{}", "00".repeat(32)))
            .bind(format!("0x{}", "11".repeat(32)))
            .bind(format!("0x{}", "22".repeat(32)))
            .bind(1_i64)
            .bind(1_i64)
            .bind("lat")
            .bind(0_i64)
            .bind("2026-08-12T08:00:00Z")
            .bind(0_i64)
            .bind(None::<i64>)
            .bind("subscription")
            .bind(format!("0x{}", "00".repeat(20)))
            .bind("unknown")
            .bind("unknown")
            .bind("test sample")
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        store.close().await.unwrap();

        collect_and_persist(&config, &ScriptedRpcAdapter::new(snapshot()))
            .await
            .unwrap();
        let endpoint: RpcEndpoint = "ws://127.0.0.1:6790".parse().unwrap();
        collect_and_persist(
            &config,
            &ScriptedRpcAdapter::new(snapshot()).fail_endpoint(&endpoint),
        )
        .await
        .unwrap();
        let mut reopened = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let state: (i64, i64) = sqlx::query_as(
            "SELECT agent_epoch, report_sequence FROM agent_state WHERE singleton=1",
        )
        .fetch_one(reopened.connection())
        .await
        .unwrap();
        assert_eq!(state, (3, 6));
        let reports: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM reports")
            .fetch_one(reopened.connection())
            .await
            .unwrap();
        assert_eq!(reports, 2);
        let first_body: Vec<u8> =
            sqlx::query_scalar("SELECT body FROM reports ORDER BY report_sequence ASC LIMIT 1")
                .fetch_one(reopened.connection())
                .await
                .unwrap();
        let first_report: AgentReport = serde_json::from_slice(&first_body).unwrap();
        assert_eq!(first_report.block_summaries.len(), 1);
        let second_body: Vec<u8> =
            sqlx::query_scalar("SELECT body FROM reports ORDER BY report_sequence DESC LIMIT 1")
                .fetch_one(reopened.connection())
                .await
                .unwrap();
        let report: AgentReport = serde_json::from_slice(&second_body).unwrap();
        assert!(report.block_summaries.is_empty());
        let node = &report.nodes[0];
        assert_eq!(node.chain.rpc.status, ComponentStatus::Error);
        assert_eq!(
            node.chain.rpc.latest.as_ref().unwrap().client_version,
            "fake-platon/1.0"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM report_sample_assignments")
                .fetch_one(reopened.connection())
                .await
                .unwrap(),
            1
        );
        reopened.close().await.unwrap();
    }

    /// The shutdown that closed the previous Boot stays on record until the
    /// Server applies the successor's drained_previous report: a local persist
    /// or a rejected receipt leaves it, only the accepted receipt that settles
    /// the Boot returns it to running.
    #[tokio::test]
    async fn drained_previous_transition_survives_persist_until_an_accepted_receipt() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("agent.toml");
        let db_path = dir.path().join("agent.db");
        std::fs::write(
            &config_path,
            format!(
                "server_url=\"https://example.com\"\ncredential_file=\"{}/credential\"\nstate_db=\"{}\"\ninventory_revision=1\nnodes=[{{node_id=\"0195f2a1-0014-4014-8014-000000000014\",network_key=\"platon-mainnet\",rpc_endpoint=\"ws://127.0.0.1:6790\"}}]\n",
                dir.path().display(),
                db_path.display()
            ),
        )
        .unwrap();
        let config = AgentConfig::resolve(&config_path).unwrap();
        let old_boot = "0195f2a1-0040-4040-8040-000000000040";
        let new_boot = "0195f2a1-0041-4041-8041-000000000041";
        let closing_id = "0195f2a1-0042-4042-8042-000000000042";
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, pending_transition, pending_previous_boot_id, previous_boot_id, close_report_id, shutdown_state, shutdown_started_at, shutdown_report_id, updated_at) VALUES (1, ?, 1, ?, 0, 1, 'drained_pending', 'drained_previous', ?, ?, ?, 'final_stored', ?, ?, ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind(new_boot)
            .bind(old_boot)
            .bind(old_boot)
            .bind(closing_id)
            .bind("2026-08-12T07:59:00Z")
            .bind(closing_id)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        store.close().await.unwrap();

        async fn boot_and_shutdown(
            store: &mut AgentStore,
        ) -> (String, Option<String>, String, Option<String>) {
            sqlx::query_as(
                "SELECT boot_state, pending_previous_boot_id, shutdown_state, shutdown_started_at FROM agent_state WHERE singleton=1",
            )
            .fetch_one(store.connection())
            .await
            .unwrap()
        }
        let pending = (
            "drained_pending".to_owned(),
            Some(old_boot.to_owned()),
            "final_stored".to_owned(),
            Some("2026-08-12T07:59:00Z".to_owned()),
        );

        let digest = collect_and_persist(&config, &ScriptedRpcAdapter::new(snapshot()))
            .await
            .unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let report: AgentReport =
            serde_json::from_slice(&read_spool_body(&mut store, &digest).await).unwrap();
        assert_eq!(report.boot_transition, BootTransition::DrainedPrevious);
        assert_eq!(report.previous_boot_id.unwrap().to_string(), old_boot);
        let spool = report.host.spool.latest.unwrap();
        assert_eq!(spool.shutdown_state.as_deref(), Some("running"));
        assert_eq!(spool.shutdown_started_at, None);
        assert_eq!(
            boot_and_shutdown(&mut store).await,
            pending,
            "storing the report must not settle the Boot or clear the shutdown record"
        );

        assert!(
            crate::spool::send_oldest_unbounded(&mut store, &RejectAllTransport)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            boot_and_shutdown(&mut store).await,
            pending,
            "a rejected receipt must not settle the Boot or clear the shutdown record"
        );
        store.close().await.unwrap();

        collect_and_persist(&config, &ScriptedRpcAdapter::new(snapshot()))
            .await
            .unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        assert!(
            crate::spool::send_oldest_unbounded(&mut store, &AcceptAllTransport)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            boot_and_shutdown(&mut store).await,
            ("active".to_owned(), None, "running".to_owned(), None)
        );
        let shutdown_report_id: Option<String> =
            sqlx::query_scalar("SELECT shutdown_report_id FROM agent_state WHERE singleton=1")
                .fetch_one(store.connection())
                .await
                .unwrap();
        assert_eq!(shutdown_report_id, None);
        store.close().await.unwrap();
    }

    /// Store a report body in the Durable Spool exactly as the Agent would.
    async fn insert_spooled_report(
        store: &mut AgentStore,
        report: &AgentReport,
    ) -> (Vec<u8>, String) {
        let body = serde_json::to_vec(report).unwrap();
        let hash = format!("0x{}", hex::encode(sha2::Sha256::digest(&body)));
        sqlx::query("INSERT INTO reports (report_id, agent_epoch, boot_id, report_sequence, generated_at, body, body_sha256, body_bytes, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(report.report_id.to_string())
            .bind(report.agent_epoch as i64)
            .bind(report.boot_id.to_string())
            .bind(report.report_sequence as i64)
            .bind(report.generated_at.to_string())
            .bind(&body)
            .bind(&hash)
            .bind(body.len() as i64)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        (body, hash)
    }

    fn drained_previous_report(boot: &str, sequence: u64, previous: &str, id: &str) -> AgentReport {
        let mut report: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        report.agent_epoch = 1;
        report.boot_id = boot.parse().unwrap();
        report.report_sequence = sequence;
        report.report_id = id.parse().unwrap();
        report.boot_transition = BootTransition::DrainedPrevious;
        report.previous_boot_id = Some(previous.parse().unwrap());
        report.validate().unwrap();
        report
    }

    /// A drained_previous report built before the Boot settled can still be
    /// queued when the process dies. Delivering it during the next Recovery
    /// Drain must not put the draining Boot back to active, or the drain could
    /// never store its Closing report.
    #[tokio::test]
    async fn recovery_drain_delivering_a_queued_drained_previous_report_still_closes_the_boot() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("agent.toml");
        let db_path = dir.path().join("agent.db");
        std::fs::write(
            &config_path,
            format!(
                "server_url=\"https://example.com\"\ncredential_file=\"{}/credential\"\nstate_db=\"{}\"\ninventory_revision=1\nnodes=[{{node_id=\"0195f2a1-0014-4014-8014-000000000014\",network_key=\"platon-mainnet\",rpc_endpoint=\"ws://127.0.0.1:6790\"}}]\n",
                dir.path().display(),
                db_path.display()
            ),
        )
        .unwrap();
        let config = AgentConfig::resolve(&config_path).unwrap();
        let old_boot = "0195f2a1-0040-4040-8040-000000000040";
        let boot = "0195f2a1-0041-4041-8041-000000000041";
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        // The first drained_previous report was accepted and settled the Boot;
        // the second one is still queued.
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, previous_boot_id, updated_at) VALUES (1, ?, 1, ?, 2, 1, 'active', ?, ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind(boot)
            .bind(old_boot)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        let queued =
            drained_previous_report(boot, 2, old_boot, "0195f2a1-0052-4052-8052-000000000052");
        insert_spooled_report(&mut store, &queued).await;
        store.close().await.unwrap();

        recover_previous_boot_with_transport(
            &config,
            &ScriptedRpcAdapter::new(snapshot()),
            AgentStoreWritePermit::new(),
            &AcceptAllTransport,
        )
        .await
        .unwrap();

        let mut reopened = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let state: (String, String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT boot_state, boot_id, pending_previous_boot_id, previous_boot_id FROM agent_state WHERE singleton=1",
        )
        .fetch_one(reopened.connection())
        .await
        .unwrap();
        assert_eq!(state.0, "drained_pending");
        assert_ne!(state.1, boot);
        assert_eq!(state.2.as_deref(), Some(boot));
        assert_eq!(state.3.as_deref(), Some(boot));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports")
                .fetch_one(reopened.connection())
                .await
                .unwrap(),
            0
        );
        reopened.close().await.unwrap();
    }

    /// Settling the Boot clears only the record of the shutdown that closed the
    /// previous Boot. A graceful shutdown of the current Boot that delivers a
    /// queued drained_previous report keeps its own in-progress record.
    #[tokio::test]
    async fn settling_the_boot_keeps_a_shutdown_the_current_boot_began() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("agent.db");
        let old_boot = "0195f2a1-0040-4040-8040-000000000040";
        let boot = "0195f2a1-0041-4041-8041-000000000041";
        let closing_id = "0195f2a1-0042-4042-8042-000000000042";
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, pending_transition, pending_previous_boot_id, previous_boot_id, close_report_id, shutdown_state, shutdown_started_at, shutdown_report_id, updated_at) VALUES (1, ?, 1, ?, 1, 1, 'drained_pending', 'drained_previous', ?, ?, ?, 'draining', ?, ?, ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind(boot)
            .bind(old_boot)
            .bind(old_boot)
            .bind(closing_id)
            .bind("2026-08-12T08:30:00Z")
            .bind(closing_id)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        let report =
            drained_previous_report(boot, 1, old_boot, "0195f2a1-0053-4053-8053-000000000053");
        let (body, hash) = insert_spooled_report(&mut store, &report).await;

        apply_receipt(
            &mut store,
            &report.report_id.to_string(),
            &hash,
            "accepted",
            &accepted_receipt(&body),
            "2026-08-12T08:30:01Z",
        )
        .await
        .unwrap();

        let state: (String, String, Option<String>) = sqlx::query_as(
            "SELECT boot_state, shutdown_state, shutdown_started_at FROM agent_state WHERE singleton=1",
        )
        .fetch_one(store.connection())
        .await
        .unwrap();
        assert_eq!(
            state,
            (
                "active".to_owned(),
                "draining".to_owned(),
                Some("2026-08-12T08:30:00Z".to_owned()),
            )
        );
        store.close().await.unwrap();
    }

    /// Build a rejected receipt for the exact report bytes, mirroring the
    /// Server's stable non-retryable rejection shape.
    fn rejected_receipt(body: &[u8], code: &str, reason: &str) -> Vec<u8> {
        let report: AgentReport = serde_json::from_slice(body).unwrap();
        let hash = format!("0x{}", hex::encode(sha2::Sha256::digest(body)));
        let receipt = serde_json::json!({"receipt": {
            "report_id": report.report_id.to_string(),
            "disposition": "rejected",
            "report_body_sha256": hash,
            "server_version": "test",
            "supported_protocol_majors": [1],
            "server_time": "2026-01-01T00:00:00Z",
            "inventory": "rejected",
            "rejections": [{"code": code, "retryable": false, "reason": reason}],
            "nodes": [],
            "samples": []
        }});
        serde_json::to_vec(&receipt).unwrap()
    }

    /// Build an accepted receipt that covers every Inventory Node, as the
    /// Server would for a report with no Block Summaries or History Gaps.
    fn accepted_receipt(body: &[u8]) -> Vec<u8> {
        let report: AgentReport = serde_json::from_slice(body).unwrap();
        let hash = format!("0x{}", hex::encode(sha2::Sha256::digest(body)));
        let nodes = report
            .inventory
            .nodes
            .iter()
            .map(|node| {
                serde_json::json!({
                    "node_id": node.node_id,
                    "current": "accepted",
                    "accepted_component_revisions": [],
                    "rejections": []
                })
            })
            .collect::<Vec<_>>();
        let receipt = serde_json::json!({"receipt": {
            "report_id": report.report_id.to_string(),
            "disposition": "accepted",
            "report_body_sha256": hash,
            "server_version": "test",
            "supported_protocol_majors": [1],
            "server_time": "2026-01-01T00:00:00Z",
            "inventory": "accepted",
            "rejections": [],
            "nodes": nodes,
            "samples": []
        }});
        serde_json::to_vec(&receipt).unwrap()
    }

    /// Rejects every report with a stable, non-retryable code, mirroring a
    /// Server that refuses a first drained_previous report (an Inventory
    /// revision conflict or a competing Boot).
    struct RejectAllTransport;

    impl ReportTransport for RejectAllTransport {
        fn send<'a>(
            &'a self,
            body: &'a [u8],
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<u8>, ReportStoreError>> + Send + 'a>,
        > {
            Box::pin(async move {
                Ok(rejected_receipt(
                    body,
                    "inventory_revision_conflict",
                    "Inventory content conflicts at the accepted revision",
                ))
            })
        }
    }

    /// Accepts every report, covering each Inventory Node as the Server would.
    struct AcceptAllTransport;

    impl ReportTransport for AcceptAllTransport {
        fn send<'a>(
            &'a self,
            body: &'a [u8],
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<u8>, ReportStoreError>> + Send + 'a>,
        > {
            Box::pin(async move { Ok(accepted_receipt(body)) })
        }
    }

    /// Issue #164: a rejected first drained_previous report used to consume the
    /// Boot transition at local persist, so every later report degraded to
    /// continuing while the Server kept waiting for drained_previous and
    /// answered conflicting_boot forever. The transition must survive until an
    /// accepted receipt proves the Server applied it.
    #[tokio::test]
    async fn rejected_drained_previous_report_keeps_the_transition_until_accepted() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("agent.toml");
        let db_path = dir.path().join("agent.db");
        std::fs::write(
            &config_path,
            format!(
                "server_url=\"https://example.com\"\ncredential_file=\"{}/credential\"\nstate_db=\"{}\"\ninventory_revision=1\nnodes=[{{node_id=\"0195f2a1-0014-4014-8014-000000000014\",network_key=\"platon-mainnet\",rpc_endpoint=\"ws://127.0.0.1:6790\"}}]\n",
                dir.path().display(),
                db_path.display()
            ),
        )
        .unwrap();
        let config = AgentConfig::resolve(&config_path).unwrap();
        let old_boot = "0195f2a1-0040-4040-8040-000000000040";
        let new_boot = "0195f2a1-0041-4041-8041-000000000041";
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, pending_transition, pending_previous_boot_id, shutdown_state, shutdown_started_at, updated_at) VALUES (1, ?, 1, ?, 0, 1, 'drained_pending', 'drained_previous', ?, 'draining', ?, ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind(new_boot)
            .bind(old_boot)
            .bind("2026-08-12T07:59:00Z")
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        store.close().await.unwrap();

        let first_digest = collect_and_persist(&config, &ScriptedRpcAdapter::new(snapshot()))
            .await
            .unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let first: AgentReport =
            serde_json::from_slice(&read_spool_body(&mut store, &first_digest).await).unwrap();
        assert_eq!(first.boot_transition, BootTransition::DrainedPrevious);
        assert_eq!(first.previous_boot_id.unwrap().to_string(), old_boot);

        // The Server rejects the first drained_previous report.
        assert!(
            crate::spool::send_oldest_unbounded(&mut store, &RejectAllTransport)
                .await
                .unwrap()
                .is_some()
        );
        let state: (String, Option<String>, Option<String>, String) = sqlx::query_as(
            "SELECT boot_state, pending_transition, pending_previous_boot_id, boot_id FROM agent_state WHERE singleton=1",
        )
        .fetch_one(store.connection())
        .await
        .unwrap();
        assert_eq!(state.0, "drained_pending");
        assert_eq!(state.1.as_deref(), Some("drained_previous"));
        assert_eq!(state.2.as_deref(), Some(old_boot));
        assert_eq!(state.3, new_boot);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            0
        );
        let diagnostic: Option<String> =
            sqlx::query_scalar("SELECT last_error FROM delivery_diagnostics WHERE singleton=1")
                .fetch_optional(store.connection())
                .await
                .unwrap()
                .flatten();
        assert!(
            diagnostic
                .as_deref()
                .is_some_and(|value| value.contains("inventory_revision_conflict")),
            "a rejected report must stay visible as a diagnostic: {diagnostic:?}"
        );
        store.close().await.unwrap();

        // The next collection still re-carries drained_previous; it must not
        // decay to continuing while the transition is unacknowledged.
        let second_digest = collect_and_persist(&config, &ScriptedRpcAdapter::new(snapshot()))
            .await
            .unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let second: AgentReport =
            serde_json::from_slice(&read_spool_body(&mut store, &second_digest).await).unwrap();
        assert_eq!(second.boot_transition, BootTransition::DrainedPrevious);
        assert_eq!(second.previous_boot_id.unwrap().to_string(), old_boot);
        assert_eq!(second.report_sequence, first.report_sequence + 1);

        // The Server is fixed and accepts; only now is the transition cleared
        // and the following report resumes as continuing.
        assert!(
            crate::spool::send_oldest_unbounded(&mut store, &AcceptAllTransport)
                .await
                .unwrap()
                .is_some()
        );
        let cleared: (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT boot_state, pending_transition, pending_previous_boot_id FROM agent_state WHERE singleton=1",
        )
        .fetch_one(store.connection())
        .await
        .unwrap();
        assert_eq!(cleared, ("active".to_owned(), None, None));
        store.close().await.unwrap();

        let third_digest = collect_and_persist(&config, &ScriptedRpcAdapter::new(snapshot()))
            .await
            .unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let third: AgentReport =
            serde_json::from_slice(&read_spool_body(&mut store, &third_digest).await).unwrap();
        assert_eq!(third.boot_transition, BootTransition::Continuing);
        assert_eq!(third.previous_boot_id, None);
        store.close().await.unwrap();
    }

    /// Issue #269 acceptance: with thousands of Reports and ~100 MiB queued, one
    /// collection tick reads no queued Report body at all. Queue integrity is a
    /// start-up boundary plus the Report being delivered, never a per-tick scan
    /// of the whole Durable Spool.
    #[tokio::test]
    async fn backlogged_collection_tick_reads_no_queued_spool_body() {
        const BACKLOG: u64 = 3_000;
        const FIRST_SEQUENCE: u64 = 1_000;
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("agent.toml");
        let db_path = dir.path().join("agent.db");
        std::fs::write(
            &config_path,
            format!(
                "server_url=\"https://example.com\"\ncredential_file=\"{}/credential\"\nstate_db=\"{}\"\ninventory_revision=1\nnodes=[{{node_id=\"0195f2a1-0014-4014-8014-000000000014\",network_key=\"platon-mainnet\",rpc_endpoint=\"ws://127.0.0.1:6790\"}}]\n[spool]\nmax_bytes = 536870912\n",
                dir.path().display(),
                db_path.display()
            ),
        )
        .unwrap();
        let config = AgentConfig::resolve(&config_path).unwrap();
        let boot = "0195f2a1-0040-4040-8040-000000000040";
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, updated_at) VALUES (1, ?, 1, ?, 1, 1, 'active', ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind(boot)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();

        // The backlog is stamped now, so the Spool age bound drops nothing and a
        // dropping policy cannot be mistaken for the read-count under test.
        let generated_at = crate::database::now_rfc3339();
        crate::reporting::apply_spool_policy(&mut store, &config.spool.policy(), &generated_at)
            .await
            .unwrap();
        let queued_bytes = crate::reporting::spool_backlog_fixture::seed(
            &mut store,
            boot,
            &generated_at,
            FIRST_SEQUENCE,
            BACKLOG,
        )
        .await;
        assert!(
            queued_bytes > 100 * 1024 * 1024,
            "the guarded backlog must be realistically large, got {queued_bytes} bytes"
        );

        let probe = store.spool_body_read_probe();
        probe.reset();
        collect_and_persist_in_store(&config, &ScriptedRpcAdapter::new(snapshot()), &mut store)
            .await
            .unwrap();
        assert_eq!(
            probe.reads(),
            0,
            "a collection tick must not read queued Report bodies"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            BACKLOG as i64 + 1
        );
        store.close().await.unwrap();
    }

    /// Issue #178: a Closing report the Server rejects must not close the Boot
    /// locally. The Server keeps that Boot active, so advancing the local Boot
    /// chain turns every later `drained_previous` report into a permanent
    /// `conflicting_boot` with no self-healing path.
    #[tokio::test]
    async fn rejected_closing_receipt_keeps_the_boot_open() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("agent.db");
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let boot = "0195f2a1-0040-4040-8040-000000000040";
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, updated_at) VALUES (1, ?, 1, ?, 1, 1, 'active', ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind(boot)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();

        let mut closing: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        closing.boot_id = boot.parse().unwrap();
        closing.report_sequence = 1;
        closing.report_id = "0195f2a1-0042-4042-8042-000000000042".parse().unwrap();
        closing.boot_transition = BootTransition::Closing;
        closing.previous_boot_id = None;
        closing.validate().unwrap();
        let body = serde_json::to_vec(&closing).unwrap();
        let hash = format!("0x{}", hex::encode(sha2::Sha256::digest(&body)));
        sqlx::query("INSERT INTO reports (report_id, agent_epoch, boot_id, report_sequence, generated_at, body, body_sha256, body_bytes, created_at) VALUES (?, 1, ?, 1, ?, ?, ?, ?, ?)")
            .bind(closing.report_id.to_string())
            .bind(boot)
            .bind(closing.generated_at.to_string())
            .bind(&body)
            .bind(&hash)
            .bind(body.len() as i64)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();

        let rejected = rejected_receipt(
            &body,
            "inventory_revision_conflict",
            "Inventory content conflicts at the accepted revision",
        );
        apply_receipt(
            &mut store,
            &closing.report_id.to_string(),
            &hash,
            "rejected",
            &rejected,
            "2026-08-12T08:00:01Z",
        )
        .await
        .unwrap();

        let state: (String, String, i64, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT boot_state, boot_id, report_sequence, pending_transition, pending_previous_boot_id FROM agent_state WHERE singleton=1",
        )
        .fetch_one(store.connection())
        .await
        .unwrap();
        assert_eq!(
            state.0, "active",
            "a rejected Closing must not stage the next Boot"
        );
        assert_eq!(
            state.1, boot,
            "a rejected Closing must not advance the Boot chain"
        );
        assert_eq!(state.2, 1);
        assert_eq!(state.3, None);
        assert_eq!(state.4, None);
        store.close().await.unwrap();
    }

    /// Issue #178 acceptance: a rejected Closing must leave the Boot open so a
    /// later recovery rebuilds and re-sends it, and the Agent heals as soon as
    /// the Server accepts again — with no manual Agent or Server database edit.
    #[tokio::test]
    async fn rejected_closing_report_is_rebuilt_and_heals_when_the_server_accepts() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("agent.toml");
        let db_path = dir.path().join("agent.db");
        std::fs::write(
            &config_path,
            format!(
                "server_url=\"https://example.com\"\ncredential_file=\"{}/credential\"\nstate_db=\"{}\"\ninventory_revision=1\nnodes=[{{node_id=\"0195f2a1-0014-4014-8014-000000000014\",network_key=\"platon-mainnet\",rpc_endpoint=\"ws://127.0.0.1:6790\"}}]\n",
                dir.path().display(),
                db_path.display()
            ),
        )
        .unwrap();
        let config = AgentConfig::resolve(&config_path).unwrap();
        let boot = "0195f2a1-0040-4040-8040-000000000040";
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, updated_at) VALUES (1, ?, 1, ?, 1, 1, 'active', ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind(boot)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        store.close().await.unwrap();

        // Every report is refused: the Boot must stay open and a fresh Closing
        // must be persisted for the next attempt.
        let refused = recover_previous_boot_with_transport(
            &config,
            &ScriptedRpcAdapter::new(snapshot()),
            AgentStoreWritePermit::new(),
            &RejectAllTransport,
        )
        .await;
        assert!(
            matches!(&refused, Err(CollectionError::RecoveryRequired)),
            "a rejected Closing must not be treated as a closed Boot: {refused:?}"
        );
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let state: (String, String, i64) = sqlx::query_as(
            "SELECT boot_state, boot_id, report_sequence FROM agent_state WHERE singleton=1",
        )
        .fetch_one(store.connection())
        .await
        .unwrap();
        assert_eq!(state.0, "draining");
        assert_eq!(state.1, boot, "the Boot chain must not advance");
        assert_eq!(state.2, 2);
        let last: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT last_report_body FROM agent_state WHERE singleton=1")
                .fetch_one(store.connection())
                .await
                .unwrap();
        let rebuilt: AgentReport = serde_json::from_slice(&last.unwrap()).unwrap();
        assert_eq!(rebuilt.boot_id.to_string(), boot);
        assert_eq!(rebuilt.boot_transition, BootTransition::Closing);
        assert_eq!(rebuilt.report_sequence, 2, "the Closing must be re-built");
        store.close().await.unwrap();

        // The Server accepts again: the rebuilt Closing rotates the Boot and
        // records the never-closed Boot as the pending previous one.
        recover_previous_boot_with_transport(
            &config,
            &ScriptedRpcAdapter::new(snapshot()),
            AgentStoreWritePermit::new(),
            &AcceptAllTransport,
        )
        .await
        .unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let state: (String, String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT boot_state, boot_id, pending_transition, pending_previous_boot_id FROM agent_state WHERE singleton=1",
        )
        .fetch_one(store.connection())
        .await
        .unwrap();
        assert_eq!(state.0, "drained_pending");
        assert_ne!(state.1, boot);
        assert_eq!(state.2.as_deref(), Some("drained_previous"));
        assert_eq!(state.3.as_deref(), Some(boot));
        // The healing must come from a freshly delivered Closing, not from a
        // local fast path that trusts the earlier rejected marker.
        let accepted_markers: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM report_receipts WHERE disposition != 'rejected'",
        )
        .fetch_one(store.connection())
        .await
        .unwrap();
        assert_eq!(
            accepted_markers, 1,
            "the rebuilt Closing must reach the Server and be accepted"
        );
        store.close().await.unwrap();
    }

    async fn read_spool_body(store: &mut AgentStore, digest: &str) -> Vec<u8> {
        sqlx::query_scalar("SELECT body FROM reports WHERE body_sha256=?")
            .bind(digest)
            .fetch_one(store.connection())
            .await
            .unwrap()
    }

    /// A graceful shutdown may run while the first drained_previous report is
    /// still unacknowledged, so the current Boot is still drained_pending.
    /// Closing it must rotate the Boot while preserving the last
    /// Server-accepted Boot as pending_previous_boot_id, instead of recording
    /// the unaccepted Boot as the previous one (issue #164).
    #[tokio::test]
    async fn closing_a_drained_pending_boot_preserves_the_accepted_previous_boot() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("agent.db");
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let accepted_boot = "0195f2a1-0040-4040-8040-000000000040";
        let current_boot = "0195f2a1-0041-4041-8041-000000000041";
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, pending_transition, pending_previous_boot_id, updated_at) VALUES (1, ?, 1, ?, 1, 1, 'drained_pending', 'drained_previous', ?, ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind(current_boot)
            .bind(accepted_boot)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();

        let mut closing: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        closing.boot_id = current_boot.parse().unwrap();
        closing.report_sequence = 1;
        closing.report_id = "0195f2a1-0042-4042-8042-000000000042".parse().unwrap();
        closing.boot_transition = BootTransition::Closing;
        closing.previous_boot_id = None;
        closing.validate().unwrap();
        let body = serde_json::to_vec(&closing).unwrap();
        let hash = format!("0x{}", hex::encode(sha2::Sha256::digest(&body)));
        let receipt = accepted_receipt(&body);
        sqlx::query("INSERT INTO reports (report_id, agent_epoch, boot_id, report_sequence, generated_at, body, body_sha256, body_bytes, created_at) VALUES (?, 1, ?, 1, ?, ?, ?, ?, ?)")
            .bind(closing.report_id.to_string())
            .bind(current_boot)
            .bind(closing.generated_at.to_string())
            .bind(&body)
            .bind(&hash)
            .bind(body.len() as i64)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();

        apply_receipt(
            &mut store,
            &closing.report_id.to_string(),
            &hash,
            "accepted",
            &receipt,
            "2026-08-12T08:00:01Z",
        )
        .await
        .unwrap();

        let state: (String, String, Option<String>, Option<String>, Option<String>) =
            sqlx::query_as(
                "SELECT boot_state, boot_id, pending_transition, pending_previous_boot_id, previous_boot_id FROM agent_state WHERE singleton=1",
            )
            .fetch_one(store.connection())
            .await
            .unwrap();
        assert_eq!(state.0, "drained_pending");
        assert_ne!(state.1, current_boot);
        assert_eq!(state.2.as_deref(), Some("drained_previous"));
        assert_eq!(state.3.as_deref(), Some(accepted_boot));
        assert_eq!(state.4.as_deref(), Some(current_boot));
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn receipt_application_expires_only_one_bounded_batch_of_old_markers() {
        let dir = tempdir().unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(dir.path().join("agent.db")))
            .await
            .unwrap();
        let marker_hash = "0x0000000000000000000000000000000000000000000000000000000000000000";
        for _ in 0..129 {
            sqlx::query("INSERT INTO report_receipts (report_id, report_body_sha256, disposition, applied_at) VALUES (?, ?, 'accepted', ?)")
                .bind(Uuid::new_v4().to_string())
                .bind(marker_hash)
                .bind("2025-12-31T23:59:59Z")
                .execute(store.connection())
                .await
                .unwrap();
        }
        for applied_at in ["2026-01-01T00:00:00Z", "2026-01-01T00:00:01Z"] {
            sqlx::query("INSERT INTO report_receipts (report_id, report_body_sha256, disposition, applied_at) VALUES (?, ?, 'accepted', ?)")
                .bind(Uuid::new_v4().to_string())
                .bind(marker_hash)
                .bind(applied_at)
                .execute(store.connection())
                .await
                .unwrap();
        }

        let report_id = "0195f2a1-0013-4013-8013-000000000013";
        let body = include_bytes!("../../platpulse-core/tests/fixtures/report_v1_minimal.json");
        let hash = format!("0x{}", hex::encode(sha2::Sha256::digest(body)));
        let receipt_body = format!(
            r#"{{"receipt":{{"report_id":"{report_id}","disposition":"rejected","report_body_sha256":"{hash}","server_version":"test","supported_protocol_majors":[1],"server_time":"2026-01-01T00:00:00Z","inventory":"rejected","rejections":[{{"code":"invalid_envelope","retryable":false,"reason":"test"}}],"nodes":[],"samples":[]}}}}"#
        );
        sqlx::query("INSERT INTO reports (report_id, agent_epoch, boot_id, report_sequence, generated_at, body, body_sha256, body_bytes, created_at) VALUES (?,1,?,1,?, ?, ?, ?, ?)")
            .bind(report_id)
            .bind("0195f2a1-0012-4012-8012-000000000012")
            .bind("2026-08-12T09:00:00Z")
            .bind(&body[..])
            .bind(&hash)
            .bind(body.len() as i64)
            .bind("2026-08-12T09:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        apply_receipt(
            &mut store,
            report_id,
            &hash,
            "rejected",
            receipt_body.as_bytes(),
            "2026-01-02T00:00:00Z",
        )
        .await
        .unwrap();

        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM report_receipts")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            68
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM report_receipts WHERE applied_at < '2026-01-01T00:00:00Z'",
            )
            .fetch_one(store.connection())
            .await
            .unwrap(),
            65
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM report_receipts WHERE report_id = ?",
            )
            .bind(report_id)
            .fetch_one(store.connection())
            .await
            .unwrap(),
            1
        );
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn receipt_application_keeps_a_marker_at_the_exact_retention_boundary() {
        let dir = tempdir().unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(dir.path().join("agent.db")))
            .await
            .unwrap();
        let boundary_id = Uuid::new_v4().to_string();
        let marker_hash = "0x0000000000000000000000000000000000000000000000000000000000000000";
        sqlx::query("INSERT INTO report_receipts (report_id, report_body_sha256, disposition, applied_at) VALUES (?, ?, 'accepted', ?)")
            .bind(&boundary_id)
            .bind(marker_hash)
            .bind("2026-01-01T00:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();

        let report_id = "0195f2a1-0013-4013-8013-000000000013";
        let body = include_bytes!("../../platpulse-core/tests/fixtures/report_v1_minimal.json");
        let hash = format!("0x{}", hex::encode(sha2::Sha256::digest(body)));
        let receipt_body = format!(
            r#"{{"receipt":{{"report_id":"{report_id}","disposition":"rejected","report_body_sha256":"{hash}","server_version":"test","supported_protocol_majors":[1],"server_time":"2026-01-01T00:00:00Z","inventory":"rejected","rejections":[{{"code":"invalid_envelope","retryable":false,"reason":"test"}}],"nodes":[],"samples":[]}}}}"#
        );
        sqlx::query("INSERT INTO reports (report_id, agent_epoch, boot_id, report_sequence, generated_at, body, body_sha256, body_bytes, created_at) VALUES (?, 1, ?, 1, ?, ?, ?, ?, ?)")
            .bind(report_id)
            .bind("0195f2a1-0012-4012-8012-000000000012")
            .bind("2026-08-12T09:00:00Z")
            .bind(&body[..])
            .bind(&hash)
            .bind(body.len() as i64)
            .bind("2026-08-12T09:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        apply_receipt(
            &mut store,
            report_id,
            &hash,
            "rejected",
            receipt_body.as_bytes(),
            "2026-01-02T00:00:00Z",
        )
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM report_receipts WHERE report_id = ?"
            )
            .bind(boundary_id)
            .fetch_one(store.connection())
            .await
            .unwrap(),
            1
        );
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn receipt_application_is_atomic_and_removes_report() {
        let dir = tempdir().unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(dir.path().join("agent.db")))
            .await
            .unwrap();
        let report_id = "0195f2a1-0013-4013-8013-000000000013";
        let body = include_bytes!("../../platpulse-core/tests/fixtures/report_v1_minimal.json");
        let hash = format!("0x{}", hex::encode(sha2::Sha256::digest(body)));
        let receipt_body = format!(
            r#"{{"receipt":{{"report_id":"{report_id}","disposition":"rejected","report_body_sha256":"{hash}","server_version":"test","supported_protocol_majors":[1],"server_time":"2026-01-01T00:00:00Z","inventory":"rejected","rejections":[{{"code":"invalid_envelope","retryable":false,"reason":"test"}}],"nodes":[],"samples":[]}}}}"#
        );
        let applied_at = crate::database::now_rfc3339();
        sqlx::query("INSERT INTO reports (report_id, agent_epoch, boot_id, report_sequence, generated_at, body, body_sha256, body_bytes, created_at) VALUES (?,1,?,1,?, ?, ?, ?, ?)")
            .bind(report_id)
            .bind("0195f2a1-0012-4012-8012-000000000012")
            .bind("2026-08-12T09:00:00Z")
            .bind(&body[..])
            .bind(&hash)
            .bind(body.len() as i64)
            .bind("2026-08-12T09:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER abort_receipt_marker BEFORE INSERT ON report_receipts BEGIN SELECT RAISE(ABORT, 'injected receipt marker failure'); END",
        )
        .execute(store.connection())
        .await
        .unwrap();
        assert!(
            apply_receipt(
                &mut store,
                report_id,
                &hash,
                "rejected",
                receipt_body.as_bytes(),
                &applied_at,
            )
            .await
            .is_err()
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports WHERE report_id = ?")
                .bind(report_id)
                .fetch_one(store.connection())
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM report_receipts WHERE report_id = ?"
            )
            .bind(report_id)
            .fetch_one(store.connection())
            .await
            .unwrap(),
            0
        );
        sqlx::query("DROP TRIGGER abort_receipt_marker")
            .execute(store.connection())
            .await
            .unwrap();
        apply_receipt(
            &mut store,
            report_id,
            &hash,
            "rejected",
            receipt_body.as_bytes(),
            &applied_at,
        )
        .await
        .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM reports WHERE report_id=?")
            .bind(report_id)
            .fetch_one(store.connection())
            .await
            .unwrap();
        assert_eq!(count, 0);
        let marker: (String, String, String) = sqlx::query_as(
            "SELECT report_body_sha256, disposition, applied_at FROM report_receipts WHERE report_id = ?",
        )
        .bind(report_id)
        .fetch_one(store.connection())
        .await
        .unwrap();
        assert_eq!(
            marker,
            (hash.clone(), "rejected".to_owned(), applied_at.clone())
        );
        store.close().await.unwrap();

        let mut reopened = AgentStore::open(AgentDatabaseConfig::new(dir.path().join("agent.db")))
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports WHERE report_id = ?")
                .bind(report_id)
                .fetch_one(reopened.connection())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM report_receipts WHERE report_id = ? AND report_body_sha256 = ? AND disposition = 'rejected'",
            )
            .bind(report_id)
            .bind(hash)
            .fetch_one(reopened.connection())
            .await
            .unwrap(),
            1
        );
        reopened.close().await.unwrap();
    }

    #[tokio::test]
    async fn duplicate_and_conflicting_receipts_preserve_the_queued_report() {
        let dir = tempdir().unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(dir.path().join("agent.db")))
            .await
            .unwrap();
        let report_id = "0195f2a1-0013-4013-8013-000000000013";
        let body = include_bytes!("../../platpulse-core/tests/fixtures/report_v1_minimal.json");
        let hash = format!("0x{}", hex::encode(sha2::Sha256::digest(body)));
        let receipt_body = format!(
            r#"{{"receipt":{{"report_id":"{report_id}","disposition":"rejected","report_body_sha256":"{hash}","server_version":"test","supported_protocol_majors":[1],"server_time":"2026-01-01T00:00:00Z","inventory":"rejected","rejections":[{{"code":"invalid_envelope","retryable":false,"reason":"test"}}],"nodes":[],"samples":[]}}}}"#
        );
        sqlx::query("INSERT INTO reports (report_id, agent_epoch, boot_id, report_sequence, generated_at, body, body_sha256, body_bytes, created_at) VALUES (?, 1, ?, 1, ?, ?, ?, ?, ?)")
            .bind(report_id)
            .bind("0195f2a1-0012-4012-8012-000000000012")
            .bind("2026-08-12T09:00:00Z")
            .bind(&body[..])
            .bind(&hash)
            .bind(body.len() as i64)
            .bind("2026-08-12T09:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO report_receipts (report_id, report_body_sha256, disposition, applied_at) VALUES (?, ?, 'accepted', ?)")
            .bind(report_id)
            .bind(&hash)
            .bind("2026-01-01T00:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();

        let conflict = apply_receipt(
            &mut store,
            report_id,
            &hash,
            "rejected",
            receipt_body.as_bytes(),
            "2026-01-02T00:00:00Z",
        )
        .await
        .unwrap_err();
        assert!(conflict.to_string().contains("conflicts"));

        let conflicting_hash = "0x0000000000000000000000000000000000000000000000000000000000000000";
        let hash_conflict = apply_receipt(
            &mut store,
            report_id,
            conflicting_hash,
            "rejected",
            receipt_body.replace(&hash, conflicting_hash).as_bytes(),
            "2026-01-02T00:00:00Z",
        )
        .await
        .unwrap_err();
        assert!(hash_conflict.to_string().contains("conflicts"));

        sqlx::query("UPDATE report_receipts SET disposition = 'rejected' WHERE report_id = ?")
            .bind(report_id)
            .execute(store.connection())
            .await
            .unwrap();
        let duplicate = apply_receipt(
            &mut store,
            report_id,
            &hash,
            "rejected",
            receipt_body.as_bytes(),
            "2026-01-02T00:00:00Z",
        )
        .await
        .unwrap_err();
        assert!(duplicate.to_string().contains("duplicate"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports WHERE report_id = ?")
                .bind(report_id)
                .fetch_one(store.connection())
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT store_fatal FROM spool_state WHERE singleton = 1")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            1
        );
        store.close().await.unwrap();

        let mut reopened = AgentStore::open(AgentDatabaseConfig::new(dir.path().join("agent.db")))
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT store_fatal FROM spool_state WHERE singleton = 1")
                .fetch_one(reopened.connection())
                .await
                .unwrap(),
            1
        );
        assert!(matches!(
            crate::reporting::ensure_spool_healthy(&mut reopened).await,
            Err(ReportStoreError::StoreFatal(_))
        ));
        reopened.close().await.unwrap();
    }

    #[tokio::test]
    async fn receipt_application_keeps_an_unclaimed_block_fork() {
        let dir = tempdir().unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(dir.path().join("agent.db")))
            .await
            .unwrap();
        let mut report: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let report_id = "0195f2a1-0013-4013-8013-000000000013";
        let node_id = report.inventory.nodes[0].node_id;
        report.report_id = report_id.parse().unwrap();
        report.report_sequence = 1;
        let mut sample = serde_json::from_slice::<AgentReport>(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_canonical.json"
        ))
        .unwrap()
        .block_summaries[0]
            .clone();
        sample.node_id = node_id;
        sample.block_number = 9;
        sample.block_hash = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa9"
            .parse()
            .unwrap();
        sample.parent_hash = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa8"
            .parse()
            .unwrap();
        sample.observed_at = report.generated_at;
        report.block_summaries.push(sample.clone());
        report.validate().unwrap();
        let body = serde_json::to_vec(&report).unwrap();
        let body_hash = format!("0x{}", hex::encode(sha2::Sha256::digest(&body)));
        let created_at = report.generated_at.to_string();
        crate::block::persist_block_summary(&mut store, &sample, &created_at)
            .await
            .unwrap();
        let mut fork = sample.clone();
        fork.block_hash = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab"
            .parse()
            .unwrap();
        crate::block::persist_block_summary(&mut store, &fork, &created_at)
            .await
            .unwrap();
        crate::reporting::persist_immutable_report(&mut store, &body)
            .await
            .unwrap();
        let receipt_body = serde_json::json!({
            "receipt": {
                "report_id": report_id,
                "disposition": "accepted",
                "report_body_sha256": body_hash,
                "server_version": "test",
                "supported_protocol_majors": [1],
                "server_time": created_at,
                "inventory": "accepted",
                "rejections": [],
                "nodes": [{
                    "node_id": node_id,
                    "current": "accepted",
                    "accepted_component_revisions": [],
                    "rejections": []
                }],
                "samples": [{
                    "node_id": node_id,
                    "sample": {"kind": "block", "height": 9},
                    "disposition": "accepted"
                }]
            }
        })
        .to_string();
        sqlx::query(
            "CREATE TRIGGER abort_accepted_marker BEFORE INSERT ON report_receipts BEGIN SELECT RAISE(ABORT, 'injected receipt marker failure'); END",
        )
        .execute(store.connection())
        .await
        .unwrap();
        assert!(
            apply_receipt(
                &mut store,
                report_id,
                &body_hash,
                "accepted",
                receipt_body.as_bytes(),
                &created_at,
            )
            .await
            .is_err()
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM block_summaries WHERE node_id=? AND block_number=? AND block_hash=?",
            )
            .bind(node_id.to_string())
            .bind(9_i64)
            .bind(sample.block_hash.to_string())
            .fetch_one(store.connection())
            .await
            .unwrap(),
            1
        );
        sqlx::query("DROP TRIGGER abort_accepted_marker")
            .execute(store.connection())
            .await
            .unwrap();
        apply_receipt(
            &mut store,
            report_id,
            &body_hash,
            "accepted",
            receipt_body.as_bytes(),
            &created_at,
        )
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM block_summaries WHERE node_id=? AND block_number=? AND block_hash=?",
            )
            .bind(node_id.to_string())
            .bind(9_i64)
            .bind(fork.block_hash.to_string())
            .fetch_one(store.connection())
            .await
            .unwrap(),
            1
        );
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn recovery_drain_drops_a_stale_closing_report_instead_of_failing() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("agent.toml");
        let db_path = dir.path().join("agent.db");
        std::fs::write(
            &config_path,
            format!(
                "server_url=\"https://example.com\"\ncredential_file=\"{}/credential\"\nstate_db=\"{}\"\ninventory_revision=1\nnodes=[{{node_id=\"0195f2a1-0014-4014-8014-000000000014\",network_key=\"platon-mainnet\",rpc_endpoint=\"ws://127.0.0.1:6790\"}}]\n",
                dir.path().display(),
                db_path.display()
            ),
        )
        .unwrap();
        let config = AgentConfig::resolve(&config_path).unwrap();

        let stale_boot = "0195f2a1-0050-4050-8050-000000000050";
        let stale_report_id = "0195f2a1-0051-4051-8051-000000000051";
        let current_boot = "0195f2a1-0060-4060-8060-000000000060";
        let mut stale: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        stale.agent_epoch = 1;
        stale.boot_id = stale_boot.parse().unwrap();
        stale.report_sequence = 3;
        stale.report_id = stale_report_id.parse().unwrap();
        stale.boot_transition = BootTransition::Closing;
        stale.previous_boot_id = None;
        stale.validate().unwrap();
        let stale_body = serde_json::to_vec(&stale).unwrap();
        let stale_hash = format!("0x{}", hex::encode(sha2::Sha256::digest(&stale_body)));

        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        // agent_state has already advanced to a newer Boot B.
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, updated_at) VALUES (1, ?, 1, ?, 5, 1, 'active', ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind(current_boot)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO reports (report_id, agent_epoch, boot_id, report_sequence, generated_at, body, body_sha256, body_bytes, created_at) VALUES (?, 1, ?, 3, ?, ?, ?, ?, ?)")
            .bind(stale_report_id)
            .bind(stale_boot)
            .bind(stale.generated_at.to_string())
            .bind(&stale_body)
            .bind(&stale_hash)
            .bind(stale_body.len() as i64)
            .bind("2026-08-12T07:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        // A durable sample is owned by the stale report; ON DELETE CASCADE must
        // return it to the re-assignable pool when the orphan is dropped.
        sqlx::query("INSERT INTO report_sample_assignments (report_id, node_id, sample_kind, from_height, to_height) VALUES (?, ?, 'block', 7, 7)")
            .bind(stale_report_id)
            .bind("0195f2a1-0014-4014-8014-000000000014")
            .execute(store.connection())
            .await
            .unwrap();
        store.close().await.unwrap();

        recover_previous_boot_with_transport(
            &config,
            &ScriptedRpcAdapter::new(snapshot()),
            AgentStoreWritePermit::new(),
            &AcceptAllTransport,
        )
        .await
        .unwrap();

        let mut reopened = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports WHERE report_id=?")
                .bind(stale_report_id)
                .fetch_one(reopened.connection())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM report_sample_assignments WHERE report_id=?"
            )
            .bind(stale_report_id)
            .fetch_one(reopened.connection())
            .await
            .unwrap(),
            0
        );
        let (boot_id, boot_state): (String, String) =
            sqlx::query_as("SELECT boot_id, boot_state FROM agent_state WHERE singleton=1")
                .fetch_one(reopened.connection())
                .await
                .unwrap();
        assert_ne!(boot_id, current_boot);
        assert_eq!(boot_state, "drained_pending");
        reopened.close().await.unwrap();
    }

    /// The delivery loop meets the same superseded Closing the recovery drain
    /// does. Its receipt is applied, so the Report leaves the spool and the pass
    /// carries on to the next Report instead of retrying it forever, while the
    /// Boot the Agent already moved to stays as it is.
    #[tokio::test]
    async fn delivery_loop_dequeues_a_superseded_closing_and_keeps_going() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("agent.db");
        let stale_boot = "0195f2a1-0050-4050-8050-000000000050";
        let current_boot = "0195f2a1-0060-4060-8060-000000000060";
        let queued = |report_id: &str, sequence: u64, transition: BootTransition| {
            let mut report: AgentReport = serde_json::from_slice(include_bytes!(
                "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
            ))
            .unwrap();
            report.agent_epoch = 1;
            report.boot_id = stale_boot.parse().unwrap();
            report.report_sequence = sequence;
            report.report_id = report_id.parse().unwrap();
            report.boot_transition = transition;
            report.previous_boot_id = None;
            report.validate().unwrap();
            report
        };
        let closing = queued(
            "0195f2a1-0051-4051-8051-000000000051",
            3,
            BootTransition::Closing,
        );
        let after = queued(
            "0195f2a1-0052-4052-8052-000000000052",
            4,
            BootTransition::Continuing,
        );

        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, updated_at) VALUES (1, ?, 1, ?, 5, 1, 'active', ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind(current_boot)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        for (report, created_at) in [
            (&closing, "2026-08-12T07:00:00Z"),
            (&after, "2026-08-12T07:00:01Z"),
        ] {
            let body = serde_json::to_vec(report).unwrap();
            sqlx::query("INSERT INTO reports (report_id, agent_epoch, boot_id, report_sequence, generated_at, body, body_sha256, body_bytes, created_at) VALUES (?, 1, ?, ?, ?, ?, ?, ?, ?)")
                .bind(report.report_id.to_string())
                .bind(stale_boot)
                .bind(report.report_sequence as i64)
                .bind(report.generated_at.to_string())
                .bind(&body)
                .bind(format!("0x{}", hex::encode(sha2::Sha256::digest(&body))))
                .bind(body.len() as i64)
                .bind(created_at)
                .execute(store.connection())
                .await
                .unwrap();
        }

        let pass = crate::reporting::deliver_backlog_with_send_timeout(
            &mut store,
            &AcceptAllTransport,
            std::time::Duration::from_secs(5),
            &tokio_util::sync::CancellationToken::new(),
            |_, _| {},
        )
        .await;

        assert!(
            matches!(pass.stop, crate::reporting::DeliveryStop::SpoolEmpty),
            "the pass must drain past the superseded Closing, stopped with {:?}",
            pass.stop
        );
        assert_eq!(pass.outcome.applied, 2);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM report_receipts")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            2,
            "both receipts are applied, so a replay of either is recognised"
        );
        let (boot_id, sequence, boot_state): (String, i64, String) = sqlx::query_as(
            "SELECT boot_id, report_sequence, boot_state FROM agent_state WHERE singleton=1",
        )
        .fetch_one(store.connection())
        .await
        .unwrap();
        assert_eq!(
            (boot_id.as_str(), sequence, boot_state.as_str()),
            (current_boot, 5, "active")
        );
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn recovery_drain_drops_a_superseded_closing_report_for_the_same_boot() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("agent.toml");
        let db_path = dir.path().join("agent.db");
        std::fs::write(
            &config_path,
            format!(
                "server_url=\"https://example.com\"\ncredential_file=\"{}/credential\"\nstate_db=\"{}\"\ninventory_revision=1\nnodes=[{{node_id=\"0195f2a1-0014-4014-8014-000000000014\",network_key=\"platon-mainnet\",rpc_endpoint=\"ws://127.0.0.1:6790\"}}]\n",
                dir.path().display(),
                db_path.display()
            ),
        )
        .unwrap();
        let config = AgentConfig::resolve(&config_path).unwrap();

        let current_boot = "0195f2a1-0060-4060-8060-000000000060";
        let stale_report_id = "0195f2a1-0051-4051-8051-000000000051";
        let mut stale: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        stale.agent_epoch = 1;
        stale.boot_id = current_boot.parse().unwrap();
        stale.report_sequence = 3;
        stale.report_id = stale_report_id.parse().unwrap();
        stale.boot_transition = BootTransition::Closing;
        stale.previous_boot_id = None;
        stale.validate().unwrap();
        let stale_body = serde_json::to_vec(&stale).unwrap();
        let stale_hash = format!("0x{}", hex::encode(sha2::Sha256::digest(&stale_body)));

        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        // Same Boot and epoch, but a later report already advanced the sequence.
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, boot_state, updated_at) VALUES (1, ?, 1, ?, 6, 1, 'active', ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind(current_boot)
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO reports (report_id, agent_epoch, boot_id, report_sequence, generated_at, body, body_sha256, body_bytes, created_at) VALUES (?, 1, ?, 3, ?, ?, ?, ?, ?)")
            .bind(stale_report_id)
            .bind(current_boot)
            .bind(stale.generated_at.to_string())
            .bind(&stale_body)
            .bind(&stale_hash)
            .bind(stale_body.len() as i64)
            .bind("2026-08-12T07:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        store.close().await.unwrap();

        recover_previous_boot_with_transport(
            &config,
            &ScriptedRpcAdapter::new(snapshot()),
            AgentStoreWritePermit::new(),
            &AcceptAllTransport,
        )
        .await
        .unwrap();

        let mut reopened = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports WHERE report_id=?")
                .bind(stale_report_id)
                .fetch_one(reopened.connection())
                .await
                .unwrap(),
            0
        );
        let boot_state: String =
            sqlx::query_scalar("SELECT boot_state FROM agent_state WHERE singleton=1")
                .fetch_one(reopened.connection())
                .await
                .unwrap();
        assert_eq!(boot_state, "drained_pending");
        reopened.close().await.unwrap();
    }

    /// Issue #181: an operator's Inventory mistake must not exit the long-lived
    /// Agent. The collection loop keeps ticking so the guard can re-read
    /// `agent.toml` and declare again once the revision is bumped.
    #[test]
    fn an_inventory_declaration_conflict_is_deferrable_not_fatal() {
        let error = CollectionError::InventoryDeclaration(
            crate::inventory_declaration::InventoryDeclarationConflict::ContentChanged {
                revision: 4,
                recorded_sha256: "0xaa".to_owned(),
                declared_sha256: "0xbb".to_owned(),
            },
        );
        assert!(is_deferrable_collection(&error));
        assert!(!is_transient_database_lock(&error));
    }

    /// The production collector -> spool conversion for a Server-managed Agent
    /// must emit the revision-excluded v2 declaration, while the v1 path keeps
    /// the revision-inclusive shape.
    #[test]
    fn server_managed_report_body_is_the_revision_excluded_v2_declaration() {
        let report: AgentReport = serde_json::from_str(include_str!(
            "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let body = report_body_bytes(&report, true).unwrap();
        let declaration: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(declaration["protocol_version"], 2);
        assert_eq!(declaration["inventory"].get("revision"), None);
        assert_eq!(
            declaration["inventory"]["nodes"].as_array().unwrap().len(),
            report.inventory.nodes.len()
        );

        let v1_body = report_body_bytes(&report, false).unwrap();
        let v1: serde_json::Value = serde_json::from_slice(&v1_body).unwrap();
        assert_eq!(v1["protocol_version"], 1);
        assert_eq!(v1["inventory"]["revision"], 1);
    }

    fn v2_test_report() -> (Vec<u8>, AgentReport<InventoryDeclaration>) {
        let body =
            include_bytes!("../../platpulse-core/tests/fixtures/report_v2_minimal.json").to_vec();
        let report: AgentReport<InventoryDeclaration> = serde_json::from_slice(&body).unwrap();
        (body, report)
    }

    fn v2_test_receipt(report: &AgentReport<InventoryDeclaration>, hash: &str) -> ReportReceipt {
        ReportReceipt {
            report_id: report.report_id,
            disposition: ReceiptDisposition::Accepted,
            report_body_sha256: hash.parse().unwrap(),
            server_version: "test".to_owned(),
            supported_protocol_majors: vec![2],
            server_time: report.generated_at,
            rotation_hint: None,
            inventory: Some(InventoryDisposition::Accepted),
            rejections: vec![],
            nodes: report
                .inventory
                .nodes
                .iter()
                .map(|node| platpulse_core::NodeReceipt {
                    node_id: node.node_id,
                    current: NodeCurrentDisposition::Accepted,
                    accepted_component_revisions: vec![],
                    rejections: vec![],
                })
                .collect(),
            samples: vec![],
        }
    }

    async fn spool_v2_test_report(
        store: &mut AgentStore,
    ) -> (AgentReport<InventoryDeclaration>, String) {
        let (body, report) = v2_test_report();
        let hash = format!("0x{}", hex::encode(sha2::Sha256::digest(&body)));
        crate::reporting::persist_immutable_report(store, &body)
            .await
            .unwrap();
        (report, hash)
    }

    async fn apply_v2_acceptance(
        store: &mut AgentStore,
        report: &AgentReport<InventoryDeclaration>,
        hash: &str,
        acceptance: InventoryAcceptance,
        receipt: ReportReceipt,
        applied_at: &str,
    ) -> Result<crate::spool::AppliedReport, sqlx::Error> {
        apply_receipt_typed::<InventoryDeclaration>(
            store,
            &report.report_id.to_string(),
            hash,
            "accepted",
            receipt,
            Some(acceptance),
            applied_at,
        )
        .await
    }

    /// Issue #187: the v2 confirmation record, the Applied Receipt Record, and
    /// the report dequeue are one transaction. A failure anywhere leaves the
    /// report queued with neither the record nor the marker written, and the
    /// committed result survives reopening the real database.
    #[tokio::test]
    async fn v2_receipt_application_is_atomic_and_records_the_confirmation() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("agent.db");
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&path))
            .await
            .unwrap();
        let (report, hash) = spool_v2_test_report(&mut store).await;
        let fingerprint = report.inventory.fingerprint();
        let acceptance = InventoryAcceptance {
            revision: 3,
            fingerprint: fingerprint.clone(),
        };
        let applied_at = crate::database::now_rfc3339();

        sqlx::query(
            "CREATE TRIGGER abort_v2_confirmation BEFORE INSERT ON report_receipts BEGIN SELECT RAISE(ABORT, 'injected marker failure'); END",
        )
        .execute(store.connection())
        .await
        .unwrap();
        assert!(
            apply_v2_acceptance(
                &mut store,
                &report,
                &hash,
                acceptance.clone(),
                v2_test_receipt(&report, &hash),
                &applied_at,
            )
            .await
            .is_err(),
            "the injected marker failure must fail the application"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            1,
            "the report must stay queued"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM report_receipts")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM inventory_declaration")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            0,
            "the confirmation record must not be half-written"
        );
        sqlx::query("DROP TRIGGER abort_v2_confirmation")
            .execute(store.connection())
            .await
            .unwrap();

        apply_v2_acceptance(
            &mut store,
            &report,
            &hash,
            acceptance,
            v2_test_receipt(&report, &hash),
            &applied_at,
        )
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            0
        );
        let record = crate::inventory_declaration::read_inventory_declaration(store.connection())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.revision, 3);
        assert_eq!(record.sha256, fingerprint.to_string());
        assert_eq!(record.report_id, report.report_id.to_string());
        store.close().await.unwrap();

        let mut reopened = AgentStore::open(AgentDatabaseConfig::new(&path))
            .await
            .unwrap();
        let record =
            crate::inventory_declaration::read_inventory_declaration(reopened.connection())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(record.revision, 3);
        assert_eq!(record.sha256, fingerprint.to_string());
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM report_receipts WHERE report_id = ?"
            )
            .bind(report.report_id.to_string())
            .fetch_one(reopened.connection())
            .await
            .unwrap(),
            1
        );
        reopened.close().await.unwrap();
    }

    /// Issue #187: the same revision bound to a different declaration
    /// fingerprint is a peer protocol violation. The report and the record stay
    /// put, and the store fails closed instead of silently dequeuing an
    /// acknowledgement that contradicts accepted state.
    #[tokio::test]
    async fn a_v2_acceptance_that_conflicts_with_the_record_fails_closed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("agent.db");
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&path))
            .await
            .unwrap();
        let (report, hash) = spool_v2_test_report(&mut store).await;
        let fingerprint = report.inventory.fingerprint();
        sqlx::query(
            "INSERT INTO inventory_declaration (singleton, revision, sha256, report_id, adopted_at) VALUES (1, 7, '0xdeadbeef', 'older', '2026-01-01T00:00:00Z')",
        )
        .execute(store.connection())
        .await
        .unwrap();

        let acceptance = InventoryAcceptance {
            revision: 7,
            fingerprint,
        };
        let error = apply_v2_acceptance(
            &mut store,
            &report,
            &hash,
            acceptance,
            v2_test_receipt(&report, &hash),
            &crate::database::now_rfc3339(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("conflicts"), "{error}");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            1,
            "a conflicting acceptance must not silently dequeue the report"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM report_receipts")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            0
        );
        let record = crate::inventory_declaration::read_inventory_declaration(store.connection())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.revision, 7);
        assert_eq!(record.sha256, "0xdeadbeef");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT store_fatal FROM spool_state WHERE singleton = 1")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            1,
            "the conflict must fail closed"
        );
        store.close().await.unwrap();

        let mut reopened = AgentStore::open(AgentDatabaseConfig::new(&path))
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports")
                .fetch_one(reopened.connection())
                .await
                .unwrap(),
            1
        );
        assert!(matches!(
            crate::reporting::ensure_spool_healthy(&mut reopened).await,
            Err(ReportStoreError::StoreFatal(_))
        ));
        reopened.close().await.unwrap();
    }

    /// Issue #187: a delayed lower revision may complete its Report
    /// acknowledgement but never moves the confirmation record backwards.
    #[tokio::test]
    async fn an_older_v2_acceptance_completes_acknowledgement_without_regressing_the_record() {
        let dir = tempdir().unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(dir.path().join("agent.db")))
            .await
            .unwrap();
        let (report, hash) = spool_v2_test_report(&mut store).await;
        let fingerprint = report.inventory.fingerprint();
        sqlx::query(
            "INSERT INTO inventory_declaration (singleton, revision, sha256, report_id, adopted_at) VALUES (1, 9, '0xfeedface', 'newer', '2026-01-01T00:00:00Z')",
        )
        .execute(store.connection())
        .await
        .unwrap();

        let acceptance = InventoryAcceptance {
            revision: 4,
            fingerprint,
        };
        apply_v2_acceptance(
            &mut store,
            &report,
            &hash,
            acceptance,
            v2_test_receipt(&report, &hash),
            &crate::database::now_rfc3339(),
        )
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            0,
            "the acknowledged report leaves the spool"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM report_receipts")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            1
        );
        let record = crate::inventory_declaration::read_inventory_declaration(store.connection())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            record.revision, 9,
            "a delayed receipt must not move the record backward"
        );
        assert_eq!(record.sha256, "0xfeedface");
        store.close().await.unwrap();
    }

    /// Issue #187: the confirmation-record write shares the receipt-application
    /// transaction. A failure there must roll back the Applied Receipt Record and
    /// the report deletion too, never leaving a half-applied acknowledgement.
    #[tokio::test]
    async fn v2_confirmation_failure_rolls_back_the_applied_receipt_record() {
        let dir = tempdir().unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(dir.path().join("agent.db")))
            .await
            .unwrap();
        let (report, hash) = spool_v2_test_report(&mut store).await;
        let fingerprint = report.inventory.fingerprint();
        let acceptance = InventoryAcceptance {
            revision: 5,
            fingerprint,
        };
        sqlx::query(
            "CREATE TRIGGER abort_v2_declaration BEFORE INSERT ON inventory_declaration BEGIN SELECT RAISE(ABORT, 'injected confirmation failure'); END",
        )
        .execute(store.connection())
        .await
        .unwrap();
        assert!(
            apply_v2_acceptance(
                &mut store,
                &report,
                &hash,
                acceptance,
                v2_test_receipt(&report, &hash),
                &crate::database::now_rfc3339(),
            )
            .await
            .is_err()
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reports")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            1,
            "the report must not be dequeued by a half-applied receipt"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM report_receipts")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            0,
            "the Applied Receipt Record must roll back with the confirmation"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM inventory_declaration")
                .fetch_one(store.connection())
                .await
                .unwrap(),
            0
        );
        sqlx::query("DROP TRIGGER abort_v2_declaration")
            .execute(store.connection())
            .await
            .unwrap();
        store.close().await.unwrap();
    }

    /// Issue #243: the reported symptom was a misleading
    /// "invalid persisted Agent identity" prefix. A Block chain timestamp outside
    /// the contract is a rejected sample with an actionable cause, not an
    /// identity problem, and it must not be deferrable: retrying changes nothing.
    #[test]
    fn an_out_of_contract_block_timestamp_is_not_reported_as_an_identity_error() {
        let refused = report_validation_error(WireError::ValueOutOfRange {
            field: platpulse_core::envelope::BLOCK_TIMESTAMP_FIELD,
        });
        assert!(matches!(
            refused,
            CollectionError::PersistedSampleOutOfContract(_)
        ));
        assert!(!is_deferrable_collection(&refused));
        assert!(
            refused
                .to_string()
                .contains("persisted Agent sample is outside the AgentReport v1 contract")
        );

        let other = report_validation_error(WireError::ValueOutOfRange {
            field: "block.observed_at",
        });
        assert!(matches!(other, CollectionError::Identity(_)));
        assert!(
            other
                .to_string()
                .starts_with("invalid persisted Agent identity:")
        );
    }

    /// A shutdown drain that left heights unresolved stores the range as
    /// INTEGER; reading it back must not fail, or every restart's boot
    /// recovery fails while building the Closing report's diagnostics.
    #[tokio::test]
    async fn spool_diagnostics_read_a_recorded_unresolved_shutdown_range() {
        let dir = tempdir().unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(dir.path().join("agent.db")))
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, updated_at) VALUES (1, 'now')")
            .execute(store.connection())
            .await
            .unwrap();
        crate::shutdown_record::record_unresolved(store.connection(), (5, 9), "drain deadline")
            .await
            .unwrap();

        let diagnostics = current_spool_diagnostics(&mut store).await.unwrap();

        assert_eq!(diagnostics.shutdown_unresolved_range, Some((5, 9)));
    }

    #[test]
    fn dedup_mounts_keeps_first_entry_per_mount_path_and_caps_at_128() {
        let input = (0..135).map(|i| platpulse_core::MountUsage {
            mount_path: if i == 1 {
                "/mnt/0".into()
            } else {
                format!("/mnt/{i}")
            },
            total_bytes: 1000,
            used_bytes: i as u64,
        });
        let mounts = dedup_mounts(input);
        assert_eq!(mounts.len(), 128);
        assert_eq!(mounts[0].mount_path, "/mnt/0");
        assert_eq!(mounts[0].used_bytes, 0);
        assert_eq!(mounts[1].mount_path, "/mnt/2");
    }

    #[tokio::test]
    async fn collect_and_persist_succeeds_when_a_removed_node_has_pending_block_summaries() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("agent.toml");
        let db_path = dir.path().join("agent.db");
        std::fs::write(
            &config_path,
            format!(
                "server_url=\"https://example.com\"\ncredential_file=\"{}/credential\"\nstate_db=\"{}\"\ninventory_revision=1\nnodes=[{{node_id=\"0195f2a1-0014-4014-8014-000000000014\",network_key=\"platon-mainnet\",rpc_endpoint=\"ws://127.0.0.1:6790\"}}]\n",
                dir.path().display(),
                db_path.display()
            ),
        )
        .unwrap();
        let config = AgentConfig::resolve(&config_path).unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, report_sequence, inventory_revision, updated_at) VALUES (1, ?, 3, 4, 1, ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO block_summaries (node_id, block_number, block_hash, parent_hash, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp, block_timestamp_ms, observed_at, transaction_count, block_interval_ms, source, coinbase, seal_signer_match, protocol_proposer_kind, attribution_reason, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind("0195f2a1-0099-4099-8099-000000000099")
            .bind(9_i64)
            .bind(format!("0x{}", "00".repeat(32)))
            .bind(format!("0x{}", "11".repeat(32)))
            .bind(format!("0x{}", "22".repeat(32)))
            .bind(1_i64)
            .bind(1_i64)
            .bind("lat")
            .bind(0_i64)
            .bind("2026-08-12T08:00:00Z")
            .bind(0_i64)
            .bind(None::<i64>)
            .bind("subscription")
            .bind(format!("0x{}", "00".repeat(20)))
            .bind("unknown")
            .bind("unknown")
            .bind("orphan sample")
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();
        store.close().await.unwrap();

        collect_and_persist(&config, &ScriptedRpcAdapter::new(snapshot()))
            .await
            .unwrap();

        let mut reopened = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let body: Vec<u8> =
            sqlx::query_scalar("SELECT body FROM reports ORDER BY report_sequence DESC LIMIT 1")
                .fetch_one(reopened.connection())
                .await
                .unwrap();
        let report: AgentReport = serde_json::from_slice(&body).unwrap();
        assert!(report.block_summaries.is_empty());
        assert_eq!(report.validate(), Ok(()));
        reopened.close().await.unwrap();
    }

    #[tokio::test]
    async fn collect_and_persist_sheds_excess_samples_to_fit_8mib_and_rejects_oversized_base_report()
     {
        use platpulse_core::observation::{PeerCurrent, PeerDirection};

        let dir = tempdir().unwrap();
        let config_path = dir.path().join("agent.toml");
        let db_path = dir.path().join("agent.db");
        std::fs::write(
            &config_path,
            format!(
                "server_url=\"https://example.com\"\ncredential_file=\"{}/credential\"\nstate_db=\"{}\"\ninventory_revision=1\nnodes=[{{node_id=\"0195f2a1-0014-4014-8014-000000000014\",network_key=\"platon-mainnet\",rpc_endpoint=\"ws://127.0.0.1:6790\"}}]\n",
                dir.path().display(),
                db_path.display()
            ),
        )
        .unwrap();
        let config = AgentConfig::resolve(&config_path).unwrap();
        let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, report_sequence, inventory_revision, updated_at) VALUES (1, ?, 3, 4, 1, ?)")
            .bind("0195f2a1-0011-4011-8011-000000000011")
            .bind("2026-08-12T08:00:00Z")
            .execute(store.connection())
            .await
            .unwrap();

        for block_number in 1..=60_i64 {
            sqlx::query("INSERT INTO block_summaries (node_id, block_number, block_hash, parent_hash, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp, block_timestamp_ms, observed_at, transaction_count, block_interval_ms, source, coinbase, seal_signer_match, protocol_proposer_kind, attribution_reason, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
                .bind("0195f2a1-0014-4014-8014-000000000014")
                .bind(block_number)
                .bind(format!("0x{block_number:064x}"))
                .bind(format!("0x{:064x}", block_number - 1))
                .bind(format!("0x{}", "22".repeat(32)))
                .bind(1_i64)
                .bind(1_i64)
                .bind("lat")
                .bind(0_i64)
                .bind("2026-08-12T08:00:00Z")
                .bind(0_i64)
                .bind(None::<i64>)
                .bind("subscription")
                .bind(format!("0x{}", "00".repeat(20)))
                .bind("unknown")
                .bind("unknown")
                .bind("heavy sample")
                .bind("2026-08-12T08:00:00Z")
                .execute(store.connection())
                .await
                .unwrap();
        }
        store.close().await.unwrap();

        let caps: Vec<String> = (0..64)
            .map(|cap| format!("cap-{cap:02}-{}", "x".repeat(121)))
            .collect();
        let heavy_peer = |idx: usize| PeerCurrent {
            peer_id: format!("peer-{idx:04}"),
            remote_ip: Some("192.0.2.1".to_owned()),
            direction: PeerDirection::Outbound,
            trusted: false,
            static_peer: false,
            consensus_peer: false,
            client_name: Some("platon/1.0".to_owned()),
            caps: caps.clone(),
            cbft_protocol_version: Some(1),
            cbft_highest_qc_block: Some(100),
            cbft_locked_block: Some(99),
            cbft_commit_block: Some(98),
        };
        let one_peer_len = serde_json::to_vec(&heavy_peer(0)).unwrap().len() + 1;
        let peer_count = (platpulse_core::protocol::MAX_REPORT_BODY_BYTES - 15_000) / one_peer_len;
        assert!(peer_count <= platpulse_core::protocol::MAX_PEERS);

        let mut near_limit_snapshot = snapshot();
        near_limit_snapshot.peers = ProbeValue::Supported(PeerSnapshot {
            peers: (0..peer_count).map(heavy_peer).collect(),
        });

        collect_and_persist(&config, &ScriptedRpcAdapter::new(near_limit_snapshot))
            .await
            .unwrap();

        let mut reopened = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let (body_bytes, body): (i64, Vec<u8>) = sqlx::query_as(
            "SELECT body_bytes, body FROM reports ORDER BY report_sequence DESC LIMIT 1",
        )
        .fetch_one(reopened.connection())
        .await
        .unwrap();
        assert!(
            body_bytes as usize <= platpulse_core::protocol::MAX_REPORT_BODY_BYTES,
            "stored report body_bytes={body_bytes} must not exceed MAX_REPORT_BODY_BYTES"
        );
        let stored_report: AgentReport = serde_json::from_slice(&body).unwrap();
        assert!(
            !stored_report.block_summaries.is_empty() && stored_report.block_summaries.len() < 60,
            "expected oldest prefix of block_summaries to be kept, got {}",
            stored_report.block_summaries.len()
        );
        assert_eq!(stored_report.block_summaries[0].block_number, 1);

        let unassigned_remaining = load_block_summaries(
            &mut reopened,
            &["0195f2a1-0014-4014-8014-000000000014".parse().unwrap()],
        )
        .await
        .unwrap();
        assert_eq!(
            unassigned_remaining.len(),
            60 - stored_report.block_summaries.len(),
            "shed block summaries must remain unassigned for the next report"
        );
        reopened.close().await.unwrap();

        // When even the sample-free base report exceeds MAX_REPORT_BODY_BYTES,
        // collection fails closed with ReportTooLarge and marks spool_state.
        let mut oversized_snapshot = snapshot();
        oversized_snapshot.peers = ProbeValue::Supported(PeerSnapshot {
            peers: (0..platpulse_core::protocol::MAX_PEERS)
                .map(heavy_peer)
                .collect(),
        });
        let error = collect_and_persist(&config, &ScriptedRpcAdapter::new(oversized_snapshot))
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                CollectionError::Report(crate::reporting::ReportStoreError::ReportTooLarge)
            ),
            "expected ReportTooLarge, got {error:?}"
        );

        let mut reopened = AgentStore::open(AgentDatabaseConfig::new(&db_path))
            .await
            .unwrap();
        let (report_too_large, queued_reports): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT report_too_large FROM spool_state WHERE singleton = 1), (SELECT COUNT(*) FROM reports)",
        )
        .fetch_one(reopened.connection())
        .await
        .unwrap();
        assert_eq!(report_too_large, 1);
        assert_eq!(queued_reports, 1);
        reopened.close().await.unwrap();
    }

    #[test]
    fn fit_report_sheds_block_summaries_then_history_gaps_oldest_first_to_stay_within_limit() {
        let canonical: AgentReport = serde_json::from_slice(include_bytes!(
            "../../platpulse-core/tests/fixtures/report_v1_canonical.json"
        ))
        .unwrap();
        let template_block = canonical.block_summaries[0].clone();
        let node_id = canonical.inventory.nodes[0].node_id;

        let mut base = canonical.clone();
        base.block_summaries.clear();
        base.history_gaps.clear();
        base.agent_capabilities.clear();
        let base_len = encode_validated_report(&mut base, false).unwrap().len();

        let make_block = |height: u64| {
            let mut b = template_block.clone();
            b.block_number = height;
            b.block_hash = format!("0x{height:064x}").parse().unwrap();
            b.parent_hash = format!("0x{:064x}", height - 1).parse().unwrap();
            b
        };
        let generated_at = base.generated_at;
        let make_gap = |from: u64| platpulse_core::gap::HistoryGap {
            node_id,
            kind: platpulse_core::gap::GapKind::UnrecoverableBackfill,
            from_height: from,
            to_height: from + 1,
            reason: "backfill exceeded bounds".to_owned(),
            recorded_at: generated_at,
        };

        // Case 1: sheds tail block_summaries while keeping oldest prefix and BlockSummary cap.
        let mut with_blocks = base.clone();
        with_blocks.block_summaries = (10..=15).map(make_block).collect();
        with_blocks.history_gaps = vec![make_gap(100), make_gap(200)];
        let two_blocks_len = {
            let mut probe = base.clone();
            probe.block_summaries = (10..=11).map(make_block).collect();
            probe.history_gaps = vec![make_gap(100), make_gap(200)];
            encode_validated_report(&mut probe, false).unwrap().len()
        };
        let body = fit_report_body_within_limit(&mut with_blocks, false, two_blocks_len).unwrap();
        assert!(body.len() <= two_blocks_len);
        assert_eq!(
            with_blocks
                .block_summaries
                .iter()
                .map(|b| b.block_number)
                .collect::<Vec<_>>(),
            vec![10, 11]
        );
        assert_eq!(with_blocks.history_gaps.len(), 2);
        assert!(
            with_blocks
                .agent_capabilities
                .contains(&AgentCapability::BlockSummary)
        );

        // Case 2: drops all block_summaries (and BlockSummary cap), then sheds tail history_gaps.
        let one_gap_len = {
            let mut probe = base.clone();
            probe.history_gaps = vec![make_gap(100)];
            encode_validated_report(&mut probe, false).unwrap().len()
        };
        let mut shed_to_gaps = base.clone();
        shed_to_gaps.block_summaries = (10..=13).map(make_block).collect();
        shed_to_gaps.history_gaps = vec![make_gap(100), make_gap(200), make_gap(300)];
        let body = fit_report_body_within_limit(&mut shed_to_gaps, false, one_gap_len).unwrap();
        assert!(body.len() <= one_gap_len);
        assert!(shed_to_gaps.block_summaries.is_empty());
        assert!(
            !shed_to_gaps
                .agent_capabilities
                .contains(&AgentCapability::BlockSummary)
        );
        assert_eq!(
            shed_to_gaps
                .history_gaps
                .iter()
                .map(|g| g.from_height)
                .collect::<Vec<_>>(),
            vec![100]
        );

        // Case 3: sample-free report exceeds limit -> ReportTooLarge.
        let mut too_big = base;
        too_big.block_summaries = vec![make_block(10)];
        too_big.history_gaps = vec![make_gap(100)];
        let err = fit_report_body_within_limit(&mut too_big, false, base_len - 1).unwrap_err();
        assert!(matches!(
            err,
            CollectionError::Report(crate::reporting::ReportStoreError::ReportTooLarge)
        ));
    }

    #[test]
    fn oversized_multibyte_probe_error_message_is_bounded_for_report_validation() {
        let dir = tempdir().unwrap();
        let config = AgentConfig {
            config_path: dir.path().join("agent.toml"),
            server_url: "https://example.com".into(),
            credential_file: dir.path().join("credential"),
            state_db: dir.path().join("agent.db"),
            collection_interval_seconds: 5,
            backfill: crate::config::BackfillConfig::default(),
            spool: crate::config::SpoolConfig::default(),
        };
        let inventory: NodeInventory = serde_json::from_str(
            r#"{"revision":1,"nodes":[{"node_id":"0195f2a1-0014-4014-8014-000000000014","network_key":"platon-mainnet","rpc_endpoint":"ws://127.0.0.1:6790"}]}"#,
        )
        .unwrap();
        let mut snap = snapshot();
        snap.sync = ProbeValue::Error("错".repeat(500)); // 1500 UTF-8 bytes > 1024
        let report = collect_report(
            &config,
            "0195f2a1-0011-4011-8011-000000000011".parse().unwrap(),
            1,
            "0195f2a1-0012-4012-8012-000000000012".parse().unwrap(),
            1,
            inventory,
            &ScriptedRpcAdapter::new(snap),
        )
        .unwrap();
        let sync_error = report.nodes[0].chain.sync.error.as_ref().unwrap();
        assert!(sync_error.message.len() <= platpulse_core::protocol::MAX_ERROR_MESSAGE_BYTES);
        assert_eq!(report.validate(), Ok(()));
    }

    #[cfg(unix)]
    mod block_worker_ipc_tests {
        use super::*;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        fn test_node_id() -> NodeId {
            "0195f2a1-0014-4014-8014-000000000014".parse().unwrap()
        }

        fn block_json(height: u64, override_number: Option<u64>) -> serde_json::Value {
            let number = override_number.unwrap_or(height);
            serde_json::json!({
                "number": format!("0x{number:x}"),
                "hash": format!("0x{height:064x}"),
                "parentHash": format!("0x{:064x}", height.saturating_sub(1)),
                "timestamp": format!("0x{:x}", 1_700_000_000_000_u64 + height * 1000),
                "miner": format!("0x{}", "a".repeat(40)),
                "transactions": []
            })
        }

        fn head_notification(height: u64) -> serde_json::Value {
            let block = block_json(height, None);
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "eth_subscription",
                "params": {
                    "subscription": "0x1",
                    "result": {
                        "number": block["number"],
                        "hash": block["hash"],
                        "parentHash": block["parentHash"],
                        "timestamp": block["timestamp"],
                        "miner": block["miner"]
                    }
                }
            })
        }

        async fn setup_worker_store(
            dir: &std::path::Path,
            sock_path: &std::path::Path,
            initial_last_head: Option<u64>,
            max_block_count: u64,
        ) -> (AgentConfig, InventoryNode, AgentStoreWritePermit) {
            let mut report: AgentReport = serde_json::from_slice(include_bytes!(
                "../../platpulse-core/tests/fixtures/report_v1_minimal.json"
            ))
            .unwrap();
            let endpoint: RpcEndpoint = format!("ipc://{}", sock_path.display()).parse().unwrap();
            report.inventory.nodes[0].rpc_endpoint = endpoint.clone();
            let node = report.inventory.nodes[0].clone();
            let db_path = dir.join("agent.db");
            let permit = AgentStoreWritePermit::new();
            let mut store = AgentStore::open_with_write_permit(
                AgentDatabaseConfig::new(&db_path),
                permit.clone(),
            )
            .await
            .unwrap();
            sqlx::query("INSERT INTO agent_state (singleton, agent_id, agent_epoch, boot_id, report_sequence, inventory_revision, last_report_body, updated_at) VALUES (1, ?, ?, ?, 1, 1, ?, ?)")
                .bind(report.agent_id.to_string())
                .bind(report.agent_epoch as i64)
                .bind(report.boot_id.to_string())
                .bind(serde_json::to_vec(&report).unwrap())
                .bind(report.generated_at.to_string())
                .execute(store.connection())
                .await
                .unwrap();
            if let Some(last_head) = initial_last_head {
                sqlx::query("INSERT INTO node_recovery_state (node_id, boot_id, last_head, updated_at) VALUES (?, ?, ?, ?)")
                    .bind(node.node_id.to_string())
                    .bind(report.boot_id.to_string())
                    .bind(last_head as i64)
                    .bind(report.generated_at.to_string())
                    .execute(store.connection())
                    .await
                    .unwrap();
            }
            store.close().await.unwrap();

            let backfill = crate::config::BackfillConfig {
                max_block_count,
                ..Default::default()
            };
            let config = AgentConfig {
                config_path: dir.join("agent.toml"),
                server_url: "https://example.com".into(),
                credential_file: dir.join("credential"),
                state_db: db_path,
                collection_interval_seconds: 5,
                backfill,
                spool: crate::config::SpoolConfig::default(),
            };
            (config, node, permit)
        }

        async fn wait_for_block_height(db_path: &std::path::Path, node_id: NodeId, height: u64) {
            let mut store = AgentStore::open(AgentDatabaseConfig::new(db_path))
                .await
                .unwrap();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
            loop {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM block_summaries WHERE node_id = ? AND block_number = ?",
                )
                .bind(node_id.to_string())
                .bind(height as i64)
                .fetch_one(store.connection())
                .await
                .unwrap();
                if count > 0 {
                    store.close().await.unwrap();
                    return;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for block {height} to persist"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }

        fn spawn_ipc_server<F>(
            listener: UnixListener,
            accept_count: Arc<AtomicUsize>,
            block_by_number_calls: Arc<AtomicUsize>,
            handler: F,
        ) -> tokio::task::JoinHandle<()>
        where
            F: Fn(usize, &str, &serde_json::Value) -> Vec<serde_json::Value>
                + Send
                + Sync
                + 'static,
        {
            let handler = Arc::new(handler);
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let conn_idx = accept_count.fetch_add(1, Ordering::SeqCst) + 1;
                    let block_by_number_calls = Arc::clone(&block_by_number_calls);
                    let handler = Arc::clone(&handler);
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        while let Ok(n) = stream.read(&mut chunk).await {
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                            let mut offset = 0;
                            let mut de = serde_json::Deserializer::from_slice(&buf)
                                .into_iter::<serde_json::Value>();
                            let mut out = Vec::new();
                            while let Some(item) = de.next() {
                                match item {
                                    Ok(req) => {
                                        offset = de.byte_offset();
                                        let method = req
                                            .get("method")
                                            .and_then(serde_json::Value::as_str)
                                            .unwrap_or("");
                                        if method == "eth_getBlockByNumber" {
                                            block_by_number_calls.fetch_add(1, Ordering::SeqCst);
                                        }
                                        out.extend(handler(conn_idx, method, &req));
                                    }
                                    Err(err) if err.is_eof() => break,
                                    Err(_) => return,
                                }
                            }
                            if offset > 0 {
                                buf.drain(..offset);
                            }
                            for msg in out {
                                let mut line = serde_json::to_vec(&msg).unwrap();
                                line.push(b'\n');
                                if stream.write_all(&line).await.is_err() {
                                    return;
                                }
                            }
                            let _ = stream.flush().await;
                        }
                    });
                }
            })
        }

        #[tokio::test]
        async fn block_worker_drops_poison_pill_head_after_retry_limit_and_records_history_gap() {
            let dir = tempdir().unwrap();
            let sock_path = dir.path().join("poison.ipc");
            let listener = UnixListener::bind(&sock_path).unwrap();
            let accept_count = Arc::new(AtomicUsize::new(0));
            let by_number_calls = Arc::new(AtomicUsize::new(0));
            let poison_hash = format!("0x{:064x}", 101_u64);

            let server = spawn_ipc_server(
                listener,
                Arc::clone(&accept_count),
                Arc::clone(&by_number_calls),
                move |conn_idx, method, req| {
                    let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    match method {
                        "eth_subscribe" => {
                            let mut msgs = vec![serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": "0x1"
                            })];
                            if conn_idx == 1 {
                                msgs.push(head_notification(101));
                                msgs.push(head_notification(102));
                            }
                            msgs
                        }
                        "eth_blockNumber" => vec![serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": "0x64"
                        })],
                        "eth_getBlockByHash" => {
                            let hash = req
                                .get("params")
                                .and_then(serde_json::Value::as_array)
                                .and_then(|params| params.first())
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("");
                            if hash == poison_hash {
                                vec![serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32000, "message": "poison block missing" }
                                })]
                            } else {
                                vec![serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": block_json(102, None)
                                })]
                            }
                        }
                        _ => vec![],
                    }
                },
            );

            let (config, node, permit) =
                setup_worker_store(dir.path(), &sock_path, Some(100), 128).await;
            let db_path = config.state_db.clone();
            let cancel = CancellationToken::new();
            let cancel_worker = cancel.clone();
            let transport = WebSocketBlockTransport {
                receive_timeout: std::time::Duration::from_millis(250),
                ..WebSocketBlockTransport::default()
            };
            let worker = tokio::spawn(async move {
                run_node_block_worker_with_reconnect_delay(
                    config,
                    node,
                    transport,
                    cancel_worker,
                    permit,
                    std::time::Duration::from_millis(20),
                )
                .await
            });

            wait_for_block_height(&db_path, test_node_id(), 102).await;
            cancel.cancel();
            let exit = worker.await.unwrap();
            server.abort();
            assert!(exit.error.is_none());

            let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
                .await
                .unwrap();
            let gaps = crate::block::load_history_gaps(&mut store, &[test_node_id()])
                .await
                .unwrap();
            assert_eq!(gaps.len(), 1);
            assert_eq!((gaps[0].from_height, gaps[0].to_height), (101, 101));
            assert_eq!(
                gaps[0].kind,
                platpulse_core::gap::GapKind::UnrecoverableBackfill
            );
            let count_101: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM block_summaries WHERE node_id = ? AND block_number = 101",
            )
            .bind(test_node_id().to_string())
            .fetch_one(store.connection())
            .await
            .unwrap();
            assert_eq!(count_101, 0);
            assert_eq!(accept_count.load(Ordering::SeqCst), 3);
            store.close().await.unwrap();
        }

        #[tokio::test]
        async fn block_worker_drops_identity_mismatch_head_immediately_without_reconnect() {
            let dir = tempdir().unwrap();
            let sock_path = dir.path().join("mismatch.ipc");
            let listener = UnixListener::bind(&sock_path).unwrap();
            let accept_count = Arc::new(AtomicUsize::new(0));
            let by_number_calls = Arc::new(AtomicUsize::new(0));
            let bad_hash = format!("0x{:064x}", 101_u64);

            let server = spawn_ipc_server(
                listener,
                Arc::clone(&accept_count),
                Arc::clone(&by_number_calls),
                move |conn_idx, method, req| {
                    let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    match method {
                        "eth_subscribe" => {
                            let mut msgs = vec![serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": "0x1"
                            })];
                            if conn_idx == 1 {
                                msgs.push(head_notification(101));
                                msgs.push(head_notification(102));
                            }
                            msgs
                        }
                        "eth_blockNumber" => vec![serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": "0x64"
                        })],
                        "eth_getBlockByHash" => {
                            let hash = req
                                .get("params")
                                .and_then(serde_json::Value::as_array)
                                .and_then(|params| params.first())
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("");
                            if hash == bad_hash {
                                // Wrong block number -> ResolveError::IdentityMismatch
                                vec![serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": block_json(101, Some(999))
                                })]
                            } else {
                                vec![serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": block_json(102, None)
                                })]
                            }
                        }
                        _ => vec![],
                    }
                },
            );

            let (config, node, permit) =
                setup_worker_store(dir.path(), &sock_path, Some(100), 128).await;
            let db_path = config.state_db.clone();
            let cancel = CancellationToken::new();
            let cancel_worker = cancel.clone();
            let transport = WebSocketBlockTransport {
                receive_timeout: std::time::Duration::from_millis(250),
                ..WebSocketBlockTransport::default()
            };
            let worker = tokio::spawn(async move {
                run_node_block_worker_with_reconnect_delay(
                    config,
                    node,
                    transport,
                    cancel_worker,
                    permit,
                    std::time::Duration::from_millis(20),
                )
                .await
            });

            wait_for_block_height(&db_path, test_node_id(), 102).await;
            cancel.cancel();
            let exit = worker.await.unwrap();
            server.abort();
            assert!(exit.error.is_none());

            let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
                .await
                .unwrap();
            let gaps = crate::block::load_history_gaps(&mut store, &[test_node_id()])
                .await
                .unwrap();
            assert_eq!(gaps.len(), 1);
            assert_eq!((gaps[0].from_height, gaps[0].to_height), (101, 101));
            assert_eq!(accept_count.load(Ordering::SeqCst), 1);
            store.close().await.unwrap();
        }

        #[tokio::test]
        async fn block_worker_backfills_live_new_heads_height_jump_within_bounds() {
            let dir = tempdir().unwrap();
            let sock_path = dir.path().join("jump_ok.ipc");
            let listener = UnixListener::bind(&sock_path).unwrap();
            let accept_count = Arc::new(AtomicUsize::new(0));
            let by_number_calls = Arc::new(AtomicUsize::new(0));

            let server = spawn_ipc_server(
                listener,
                Arc::clone(&accept_count),
                Arc::clone(&by_number_calls),
                move |conn_idx, method, req| {
                    let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    match method {
                        "eth_subscribe" => {
                            let mut msgs = vec![serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": "0x1"
                            })];
                            if conn_idx == 1 {
                                msgs.push(head_notification(104));
                            }
                            msgs
                        }
                        "eth_blockNumber" => vec![serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": "0x64"
                        })],
                        "eth_getBlockByHash" => vec![serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": block_json(104, None)
                        })],
                        "eth_getBlockByNumber" => {
                            let hex = req
                                .get("params")
                                .and_then(serde_json::Value::as_array)
                                .and_then(|params| params.first())
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("0x0");
                            let height =
                                u64::from_str_radix(hex.trim_start_matches("0x"), 16).unwrap();
                            vec![serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": block_json(height, None)
                            })]
                        }
                        _ => vec![],
                    }
                },
            );

            let (config, node, permit) =
                setup_worker_store(dir.path(), &sock_path, Some(100), 128).await;
            let db_path = config.state_db.clone();
            let cancel = CancellationToken::new();
            let cancel_worker = cancel.clone();
            let transport = WebSocketBlockTransport {
                receive_timeout: std::time::Duration::from_millis(250),
                ..WebSocketBlockTransport::default()
            };
            let worker = tokio::spawn(async move {
                run_node_block_worker_with_reconnect_delay(
                    config,
                    node,
                    transport,
                    cancel_worker,
                    permit,
                    std::time::Duration::from_millis(20),
                )
                .await
            });

            wait_for_block_height(&db_path, test_node_id(), 104).await;
            cancel.cancel();
            let exit = worker.await.unwrap();
            server.abort();
            assert!(exit.error.is_none());

            let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
                .await
                .unwrap();
            let summaries = load_block_summaries(&mut store, &[test_node_id()])
                .await
                .unwrap();
            let heights: Vec<u64> = summaries.iter().map(|s| s.block_number).collect();
            assert_eq!(heights, vec![101, 102, 103, 104]);
            assert_eq!(
                summaries[0].source,
                platpulse_core::block::BlockSource::GapBackfill
            );
            assert_eq!(
                summaries[3].source,
                platpulse_core::block::BlockSource::Subscription
            );
            assert!(
                crate::block::load_history_gaps(&mut store, &[test_node_id()])
                    .await
                    .unwrap()
                    .is_empty()
            );
            let last_head: Option<i64> =
                sqlx::query_scalar("SELECT last_head FROM node_recovery_state WHERE node_id = ?")
                    .bind(test_node_id().to_string())
                    .fetch_one(store.connection())
                    .await
                    .unwrap();
            assert_eq!(last_head, Some(104));
            assert_eq!(accept_count.load(Ordering::SeqCst), 1);
            assert_eq!(by_number_calls.load(Ordering::SeqCst), 3);
            store.close().await.unwrap();
        }

        #[tokio::test]
        async fn block_worker_records_history_gap_and_backlog_when_live_height_jump_exceeds_bounds()
        {
            let dir = tempdir().unwrap();
            let sock_path = dir.path().join("jump_bounded.ipc");
            let listener = UnixListener::bind(&sock_path).unwrap();
            let accept_count = Arc::new(AtomicUsize::new(0));
            let by_number_calls = Arc::new(AtomicUsize::new(0));

            let server = spawn_ipc_server(
                listener,
                Arc::clone(&accept_count),
                Arc::clone(&by_number_calls),
                move |conn_idx, method, req| {
                    let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    match method {
                        "eth_subscribe" => {
                            let mut msgs = vec![serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": "0x1"
                            })];
                            if conn_idx == 1 {
                                msgs.push(head_notification(105));
                            }
                            msgs
                        }
                        "eth_blockNumber" => vec![serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": "0x64"
                        })],
                        "eth_getBlockByHash" => vec![serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": block_json(105, None)
                        })],
                        "eth_getBlockByNumber" => {
                            let hex = req
                                .get("params")
                                .and_then(serde_json::Value::as_array)
                                .and_then(|params| params.first())
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("0x0");
                            let height =
                                u64::from_str_radix(hex.trim_start_matches("0x"), 16).unwrap();
                            vec![serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": block_json(height, None)
                            })]
                        }
                        _ => vec![],
                    }
                },
            );

            let (config, node, permit) =
                setup_worker_store(dir.path(), &sock_path, Some(100), 1).await;
            let db_path = config.state_db.clone();
            let cancel = CancellationToken::new();
            let cancel_worker = cancel.clone();
            let transport = WebSocketBlockTransport {
                receive_timeout: std::time::Duration::from_millis(250),
                ..WebSocketBlockTransport::default()
            };
            let worker = tokio::spawn(async move {
                run_node_block_worker_with_reconnect_delay(
                    config,
                    node,
                    transport,
                    cancel_worker,
                    permit,
                    std::time::Duration::from_millis(20),
                )
                .await
            });

            wait_for_block_height(&db_path, test_node_id(), 105).await;
            cancel.cancel();
            let exit = worker.await.unwrap();
            server.abort();
            assert!(exit.error.is_none());

            let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
                .await
                .unwrap();
            let summaries = load_block_summaries(&mut store, &[test_node_id()])
                .await
                .unwrap();
            let heights: Vec<u64> = summaries.iter().map(|s| s.block_number).collect();
            assert_eq!(heights, vec![101, 105]);
            let gaps = crate::block::load_history_gaps(&mut store, &[test_node_id()])
                .await
                .unwrap();
            assert_eq!(gaps.len(), 1);
            assert_eq!((gaps[0].from_height, gaps[0].to_height), (102, 104));
            assert!(
                gaps[0]
                    .reason
                    .contains("head height jump exceeded configured backfill bounds"),
                "unexpected gap reason: {}",
                gaps[0].reason
            );
            assert_eq!(
                crate::block::next_backfill_backlog(store.connection(), test_node_id())
                    .await
                    .unwrap(),
                Some(crate::block::BacklogRange::declared((102, 104)))
            );
            assert_eq!(accept_count.load(Ordering::SeqCst), 1);
            store.close().await.unwrap();
        }

        #[tokio::test]
        async fn block_worker_does_not_poll_for_adjacent_live_heads() {
            let dir = tempdir().unwrap();
            let sock_path = dir.path().join("adjacent.ipc");
            let listener = UnixListener::bind(&sock_path).unwrap();
            let accept_count = Arc::new(AtomicUsize::new(0));
            let by_number_calls = Arc::new(AtomicUsize::new(0));

            let server = spawn_ipc_server(
                listener,
                Arc::clone(&accept_count),
                Arc::clone(&by_number_calls),
                move |conn_idx, method, req| {
                    let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    match method {
                        "eth_subscribe" => {
                            let mut msgs = vec![serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": "0x1"
                            })];
                            if conn_idx == 1 {
                                msgs.push(head_notification(101));
                            }
                            msgs
                        }
                        "eth_blockNumber" => vec![serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": "0x64"
                        })],
                        "eth_getBlockByHash" => vec![serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": block_json(101, None)
                        })],
                        _ => vec![],
                    }
                },
            );

            let (config, node, permit) =
                setup_worker_store(dir.path(), &sock_path, Some(100), 128).await;
            let db_path = config.state_db.clone();
            let cancel = CancellationToken::new();
            let cancel_worker = cancel.clone();
            let transport = WebSocketBlockTransport {
                receive_timeout: std::time::Duration::from_millis(250),
                ..WebSocketBlockTransport::default()
            };
            let worker = tokio::spawn(async move {
                run_node_block_worker_with_reconnect_delay(
                    config,
                    node,
                    transport,
                    cancel_worker,
                    permit,
                    std::time::Duration::from_millis(20),
                )
                .await
            });

            wait_for_block_height(&db_path, test_node_id(), 101).await;
            cancel.cancel();
            let exit = worker.await.unwrap();
            server.abort();
            assert!(exit.error.is_none());

            let mut store = AgentStore::open(AgentDatabaseConfig::new(&db_path))
                .await
                .unwrap();
            let summaries = load_block_summaries(&mut store, &[test_node_id()])
                .await
                .unwrap();
            assert_eq!(summaries.len(), 1);
            assert_eq!(summaries[0].block_number, 101);
            assert_eq!(by_number_calls.load(Ordering::SeqCst), 0);
            assert_eq!(accept_count.load(Ordering::SeqCst), 1);
            store.close().await.unwrap();
        }
    }

    #[test]
    fn sanitize_host_cpu_and_load_reject_non_finite_and_negative() {
        assert_eq!(sanitize_host_cpu_percent(f32::NAN), None);
        assert_eq!(sanitize_host_cpu_percent(f32::INFINITY), None);
        assert_eq!(sanitize_host_cpu_percent(f32::NEG_INFINITY), None);
        assert_eq!(sanitize_host_cpu_percent(-5.0), Some(0.0));
        assert_eq!(sanitize_host_cpu_percent(142.0), Some(100.0));
        assert_eq!(sanitize_host_cpu_percent(37.5), Some(37.5));

        assert!(sanitize_host_load(f64::NAN, 0.1, 0.1).is_none());
        assert!(sanitize_host_load(0.1, -0.1, 0.1).is_none());
        assert!(sanitize_host_load(0.1, 0.2, f64::INFINITY).is_none());
        assert!(sanitize_host_load(0.1, 0.2, 0.3).is_some());
    }

    #[test]
    fn host_process_sampler_reuses_persistent_state_without_repeating_100ms_sleep() {
        let mut sampler = HostProcessSampler::new();
        let at = "2026-08-12T10:00:00Z".parse().unwrap();
        let skew = clock_skew_error(at, "no skew");
        let first = sampler.sample_host(at, skew.clone());
        assert_eq!(first.cpu_percent.status, ComponentStatus::Ok);
        assert_eq!(first.network_throughput.status, ComponentStatus::Ok);
        assert!(sampler.last_sample_slept);

        // Wait >100ms once so the next sample simulates a normal periodic tick;
        // sample_host must NOT sleep again.
        std::thread::sleep(std::time::Duration::from_millis(110));
        let second = sampler.sample_host(at, skew);
        assert_eq!(second.cpu_percent.status, ComponentStatus::Ok);
        assert_eq!(second.network_throughput.status, ComponentStatus::Ok);
        assert!(
            !sampler.last_sample_slept,
            "subsequent periodic sample should not sleep 100ms"
        );
    }
}
