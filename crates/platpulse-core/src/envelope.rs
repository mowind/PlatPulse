//! The immutable AgentReport v1 envelope.
//!
//! A report contains the Agent's complete current observation view together
//! with newly collected bounded samples. Reports are persisted before
//! sending and retried with identical bytes/`report_id`; the Server returns
//! one exact Report Receipt per `report_id`.

use std::collections::HashSet;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::block::BlockSummary;
use crate::component::validate_component;
use crate::error::WireError;
use crate::gap::HistoryGap;
use crate::identity::{AgentId, BootId, NodeId, ReportId};
use crate::inventory::{NodeInventory, ReportInventory};
use crate::observation::{HostObservation, NodeChainObservation, NodeObservation, PeerSnapshot};
use crate::protocol::{MAX_DIAGNOSTIC_TEXT_BYTES, check_block_height, check_i64_range, check_len};
use crate::time::{Rfc3339, check_timestamp};

/// Envelope field name of the Block Summary chain timestamp; the single
/// source of truth for both the wire error and every persistence guard that
/// must refuse the same value (issue #243).
pub const BLOCK_TIMESTAMP_FIELD: &str = "block.block_timestamp_ms";

/// Latest Block Summary chain timestamp the v1 contract accepts, in Unix
/// milliseconds.
pub const MAX_BLOCK_TIMESTAMP_MS: u64 = crate::protocol::MAX_TIMESTAMP_UNIX_SECONDS as u64 * 1000;

/// Rejects a Block Summary chain timestamp outside the v1 contract range.
///
/// Persistence paths call this before writing a Block Summary (issue #243):
/// a value the envelope would reject must never reach the Agent Store,
/// because a stored out-of-contract row is a permanent poison pill — report
/// assembly fails identically on every collection tick.
pub const fn check_block_chain_time_ms(block_timestamp_ms: u64) -> Result<(), WireError> {
    if block_timestamp_ms > MAX_BLOCK_TIMESTAMP_MS {
        return Err(WireError::ValueOutOfRange {
            field: BLOCK_TIMESTAMP_FIELD,
        });
    }
    Ok(())
}

/// How this report relates to the Agent's boot lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BootTransition {
    /// A normal report of the current boot.
    Continuing,
    /// The final report of the current boot (graceful shutdown); after its
    /// receipt is applied the Server marks the boot closed.
    Closing,
    /// First report of a new boot after a recovery-drain finished the
    /// previous boot; must carry `previous_boot_id`.
    DrainedPrevious,
    /// Reserved for a future explicit Server-approved recovery flow; not
    /// valid in v1.
    RecoveredAfterStale,
}

/// Agent-declared capabilities. The Server may use them for diagnostics and
/// compatibility hints; they never grant Server-side authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCapability {
    /// Runtime RPC namespace and method capability probing.
    RpcCapabilityProbe,
    /// Bounded synchronization status collection.
    SyncStatus,
    /// Per-Node Block Summaries with Block Production Attribution.
    BlockSummary,
    /// History Gap reporting.
    HistoryGap,
    /// Process observation through an explicit systemd unit selector.
    ProcessSystemd,
    /// Process observation through an explicit PID file selector.
    ProcessPidFile,
    /// Process observation through an explicit supervisord program selector.
    ProcessSupervisor,
    /// Bounded `debug_consensusStatus` collection.
    ConsensusStatus,
    /// Bounded `admin_peers` Peer Snapshot collection.
    PeerSnapshot,
}

/// The immutable AgentReport envelope.
///
/// The default type parameter is the frozen v1 Inventory shape; v2 reports use
/// `AgentReport<InventoryDeclaration>`, which carries no Agent-assigned
/// revision. Both shapes share one envelope so validation, boot fences, and
/// projections cannot drift between protocol majors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentReport<I = NodeInventory> {
    /// Wire protocol major; must equal `PROTOCOL_VERSION` (1).
    pub protocol_version: u64,
    /// Agent identity, issued by the Server at Enrollment.
    pub agent_id: AgentId,
    /// Server-controlled generation of the Agent identity; Enrollment,
    /// Recovery, or Reset advances it.
    pub agent_epoch: u64,
    /// Identity of the boot that produced this report.
    pub boot_id: BootId,
    /// Previous boot this report drains from; required exactly for
    /// `drained_previous`/`recovered_after_stale` transitions.
    #[serde(
        default = "crate::component::default_none",
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::component::strict_optional"
    )]
    pub previous_boot_id: Option<BootId>,
    /// Boot lifecycle transition this report represents.
    pub boot_transition: BootTransition,
    /// Per-boot monotonic sequence, starting at 1. Gaps are allowed, but the
    /// sequence never regresses within a boot.
    pub report_sequence: u64,
    /// Immutable identity of this report; retries reuse it with identical
    /// body bytes.
    pub report_id: ReportId,
    /// UTC time the report was generated.
    pub generated_at: Rfc3339,
    /// Agent software version (contract limit: 128 chars).
    pub agent_version: String,
    /// Agent-declared capabilities (may be `[]`).
    pub agent_capabilities: Vec<AgentCapability>,
    /// The complete Node Inventory (v1 revision-inclusive, or v2 declaration).
    pub inventory: I,
    /// Host-level observation, collected once per Agent.
    pub host: HostObservation,
    /// Per-Node current component observations.
    pub nodes: Vec<NodeObservation>,
    /// Newly collected per-Node Block Summaries (may be `[]`).
    pub block_summaries: Vec<BlockSummary>,
    /// Newly declared History Gaps (may be `[]`).
    pub history_gaps: Vec<HistoryGap>,
}

impl<I> AgentReport<I> {
    /// Carry the last-good values of `previous`, an earlier Report of the same
    /// Agent, through every failed attempt in this Report: the Host once, and
    /// each Node only from the earlier observation of the same `node_id`. A
    /// Node new to this Report has no earlier value and keeps its own state.
    pub fn keep_last_good<J>(&mut self, previous: &AgentReport<J>) {
        self.host.keep_last_good(&previous.host);
        for node in &mut self.nodes {
            if let Some(earlier) = previous
                .nodes
                .iter()
                .find(|earlier| earlier.node_id == node.node_id)
            {
                node.keep_last_good(earlier);
            }
        }
    }
}

impl<I: ReportInventory> AgentReport<I> {
    /// Validates the structural wire invariants of this report.
    ///
    /// The Server revalidates every field after deserialization (it is the
    /// trust boundary); this is the shared contract check used by both
    /// sides.
    pub fn validate(&self) -> Result<(), WireError> {
        if self.protocol_version != I::protocol_version() {
            return Err(WireError::UnsupportedProtocolVersion {
                got: self.protocol_version,
                supported: I::protocol_version(),
            });
        }
        if self.report_sequence == 0 {
            return Err(WireError::ReportSequenceZero);
        }
        check_i64_range("agent_epoch", self.agent_epoch)?;
        check_i64_range("report_sequence", self.report_sequence)?;
        match self.boot_transition {
            BootTransition::DrainedPrevious | BootTransition::RecoveredAfterStale => {
                if self.previous_boot_id.is_none() {
                    return Err(WireError::MissingPreviousBootId {
                        transition: self.boot_transition,
                    });
                }
            }
            BootTransition::Continuing | BootTransition::Closing => {
                if self.previous_boot_id.is_some() {
                    return Err(WireError::UnexpectedPreviousBootId {
                        transition: self.boot_transition,
                    });
                }
            }
        }
        if self.boot_transition == BootTransition::RecoveredAfterStale {
            return Err(WireError::ReservedBootTransitionInV1 {
                transition: self.boot_transition,
            });
        }
        check_timestamp("generated_at", self.generated_at)?;
        self.validate_inventory()?;
        self.validate_observations()?;
        self.validate_blocks()?;
        self.validate_gaps()?;
        Ok(())
    }

    fn validate_inventory(&self) -> Result<(), WireError> {
        self.inventory.validate_shape()?;
        if self.inventory.nodes().len() > crate::protocol::MAX_INVENTORY_NODES {
            return Err(WireError::TooManyEntries {
                field: "inventory.nodes",
                len: self.inventory.nodes().len(),
                max: crate::protocol::MAX_INVENTORY_NODES,
            });
        }
        if self.agent_capabilities.len() > crate::protocol::MAX_AGENT_CAPABILITIES {
            return Err(WireError::TooManyEntries {
                field: "agent_capabilities",
                len: self.agent_capabilities.len(),
                max: crate::protocol::MAX_AGENT_CAPABILITIES,
            });
        }
        let mut seen = HashSet::with_capacity(self.inventory.nodes().len());
        for node in self.inventory.nodes() {
            if !seen.insert(node.node_id) {
                return Err(WireError::DuplicateInventoryNode {
                    node_id: node.node_id,
                });
            }
            if let Some(name) = &node.display_name {
                check_len("display_name", name, 128)?;
            }
            if let Some(selector) = &node.process {
                match selector {
                    crate::inventory::ProcessSelector::SystemdUnit { unit } => {
                        check_len("process.unit", unit, 512)?;
                    }
                    crate::inventory::ProcessSelector::PidFile { path } => {
                        check_len("process.path", path, 512)?;
                    }
                    crate::inventory::ProcessSelector::Supervisor { program } => {
                        check_len("process.program", program, 512)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_observations(&self) -> Result<(), WireError> {
        check_len("agent_version", &self.agent_version, 128)?;
        for capability in &self.agent_capabilities {
            let capability = match capability {
                AgentCapability::RpcCapabilityProbe => "rpc_capability_probe",
                AgentCapability::SyncStatus => "sync_status",
                AgentCapability::BlockSummary => "block_summary",
                AgentCapability::HistoryGap => "history_gap",
                AgentCapability::ProcessSystemd => "process_systemd",
                AgentCapability::ProcessPidFile => "process_pid_file",
                AgentCapability::ProcessSupervisor => "process_supervisor",
                AgentCapability::ConsensusStatus => "consensus_status",
                AgentCapability::PeerSnapshot => "peer_snapshot",
            };
            check_len("agent_capabilities[]", capability, 128)?;
        }
        let known: HashSet<NodeId> = self
            .inventory
            .nodes()
            .iter()
            .map(|node| node.node_id)
            .collect();

        if self.nodes.len() > crate::protocol::MAX_NODE_OBSERVATIONS {
            return Err(WireError::TooManyEntries {
                field: "nodes",
                len: self.nodes.len(),
                max: crate::protocol::MAX_NODE_OBSERVATIONS,
            });
        }
        if self.block_summaries.len() > crate::protocol::MAX_BLOCK_SUMMARIES {
            return Err(WireError::TooManyEntries {
                field: "block_summaries",
                len: self.block_summaries.len(),
                max: crate::protocol::MAX_BLOCK_SUMMARIES,
            });
        }
        if self.history_gaps.len() > crate::protocol::MAX_HISTORY_GAPS {
            return Err(WireError::TooManyEntries {
                field: "history_gaps",
                len: self.history_gaps.len(),
                max: crate::protocol::MAX_HISTORY_GAPS,
            });
        }
        // The report is the complete current observation view: exactly one
        // entry per Inventory Node, and no entry outside the Inventory.
        let mut observed: HashSet<NodeId> = HashSet::with_capacity(self.nodes.len());
        for obs in &self.nodes {
            if !known.contains(&obs.node_id) {
                return Err(WireError::ObservationForUnknownNode {
                    node_id: obs.node_id,
                });
            }
            if !observed.insert(obs.node_id) {
                return Err(WireError::DuplicateNodeObservation {
                    node_id: obs.node_id,
                });
            }
        }
        for node in self.inventory.nodes() {
            if !observed.contains(&node.node_id) {
                return Err(WireError::MissingNodeObservation {
                    node_id: node.node_id,
                });
            }
        }

        validate_host_components(&self.host)?;

        for obs in &self.nodes {
            validate_component("process", &obs.process)?;
            if let Some(data_directory) = &obs.data_directory_size_bytes {
                validate_component("data_directory_size_bytes", data_directory)?;
                if data_directory
                    .latest
                    .is_some_and(|value| value > i64::MAX as u64)
                {
                    return Err(WireError::ValueOutOfRange {
                        field: "data_directory_size_bytes",
                    });
                }
            }
            if let Some(data_directory_capacity) = &obs.data_directory_capacity_bytes {
                validate_component("data_directory_capacity_bytes", data_directory_capacity)?;
                if data_directory_capacity
                    .latest
                    .is_some_and(|value| value > i64::MAX as u64)
                {
                    return Err(WireError::ValueOutOfRange {
                        field: "data_directory_capacity_bytes",
                    });
                }
            }
            if let Some(process) = &obs.process.latest {
                check_timestamp("process.started_at", process.started_at)?;
                check_i64_range("process.pid", process.pid)?;
                check_i64_range("process.memory_bytes", process.memory_bytes)?;
                check_i64_range("process.uptime_ms", process.uptime_ms)?;
                if !process.cpu_percent.is_finite() || process.cpu_percent < 0.0 {
                    return Err(WireError::ValueNotFinite {
                        field: "process.cpu_percent",
                    });
                }
            }
            validate_chain_components(&obs.chain)?;
            if let Some(peers) = &obs.chain.peers {
                validate_peer_snapshot(obs.node_id, peers)?;
            }
            if let Some(sync) = &obs.chain.sync.latest {
                check_block_height("sync.current_block", sync.current_block)?;
                check_block_height("sync.highest_block", sync.highest_block)?;
                check_i64_range("sync.pulled_states", sync.pulled_states)?;
                check_i64_range("sync.known_states", sync.known_states)?;
                if sync.current_block > sync.highest_block {
                    return Err(WireError::ValueOutOfRange {
                        field: "sync.current_block",
                    });
                }
            }
            if let Some(consensus) = &obs.chain.consensus.latest {
                check_i64_range("consensus.epoch", consensus.epoch)?;
                check_i64_range("consensus.view_number", consensus.view_number)?;
                check_block_height("consensus.highest_qc_block", consensus.highest_qc_block)?;
                check_block_height("consensus.highest_lock_block", consensus.highest_lock_block)?;
                check_block_height(
                    "consensus.highest_commit_block",
                    consensus.highest_commit_block,
                )?;
            }
            if let Some(rpc) = &obs.chain.rpc.latest {
                check_len("rpc.client_version", &rpc.client_version, 256)?;
                check_entries("rpc.namespaces", rpc.namespaces.len(), 64)?;
                for namespace in &rpc.namespaces {
                    check_len("rpc.namespaces[]", namespace, 64)?;
                }
                check_unique("rpc.namespaces", rpc.namespaces.iter().map(String::as_str))?;
                check_entries("rpc.methods", rpc.methods.len(), 512)?;
                for method in &rpc.methods {
                    check_len("rpc.methods[]", method, 128)?;
                }
                check_unique("rpc.methods", rpc.methods.iter().map(String::as_str))?;
            }
            if let Some(metadata) = &obs.chain.static_metadata.latest {
                if let Some(enode) = &metadata.enode {
                    check_len("static_metadata.enode", enode, 512)?;
                }
            }
            if let Some(identity) = &obs.chain.network_identity.latest {
                check_i64_range("network_identity.chain_id", identity.chain_id)?;
                check_i64_range("network_identity.p2p_network_id", identity.p2p_network_id)?;
                if let Some(hrp) = &identity.address_hrp {
                    check_len("network_identity.address_hrp", hrp, 16)?;
                }
            }
        }
        Ok(())
    }

    fn validate_blocks(&self) -> Result<(), WireError> {
        let known: HashSet<NodeId> = self
            .inventory
            .nodes()
            .iter()
            .map(|node| node.node_id)
            .collect();
        let mut seen_samples = HashSet::with_capacity(self.block_summaries.len());
        for block in &self.block_summaries {
            if !seen_samples.insert((block.node_id, block.block_number)) {
                return Err(WireError::DuplicateBlockSample {
                    node_id: block.node_id,
                    height: block.block_number,
                });
            }
            if !known.contains(&block.node_id) {
                return Err(WireError::BlockSampleForUnknownNode {
                    node_id: block.node_id,
                });
            }
            check_block_height("block.block_number", block.block_number)?;
            check_i64_range(
                "block.network_identity.chain_id",
                block.network_identity.chain_id,
            )?;
            check_i64_range(
                "block.network_identity.p2p_network_id",
                block.network_identity.p2p_network_id,
            )?;
            if block.transaction_count > i64::MAX as u64 {
                return Err(WireError::ValueOutOfRange {
                    field: "block.transaction_count",
                });
            }
            if block
                .block_interval_ms
                .is_some_and(|value| value > i64::MAX as u64)
            {
                return Err(WireError::ValueOutOfRange {
                    field: "block.block_interval_ms",
                });
            }
            check_timestamp("block.observed_at", block.observed_at)?;
            check_block_chain_time_ms(block.block_timestamp_ms)?;
            if let Some(key) = &block.attribution.node_key {
                if let Some(valid_from) = key.valid_from {
                    check_timestamp("block.attribution.node_key.valid_from", valid_from)?;
                }
                if let Some(valid_until) = key.valid_until {
                    check_timestamp("block.attribution.node_key.valid_until", valid_until)?;
                }
                if let (Some(valid_from), Some(valid_until)) = (key.valid_from, key.valid_until)
                    && valid_from > valid_until
                {
                    return Err(WireError::ValueOutOfRange {
                        field: "block_summaries.attribution.node_key.valid_until",
                    });
                }
            }
            if let Some(rule) = &block.attribution.seal_recovery_rule {
                check_len(
                    "block_summaries.attribution.seal_recovery_rule",
                    rule,
                    MAX_DIAGNOSTIC_TEXT_BYTES,
                )?;
            }
            if let Some(evidence) = &block.attribution.seal_evidence {
                check_len(
                    "block_summaries.attribution.seal_evidence",
                    evidence,
                    MAX_DIAGNOSTIC_TEXT_BYTES,
                )?;
            }
            if let Some(hrp) = &block.network_identity.address_hrp {
                check_len("block.network_identity.address_hrp", hrp, 16)?;
            }
            check_len(
                "block.attribution.attribution_reason",
                &block.attribution.attribution_reason,
                256,
            )?;
            if let crate::block::ProtocolProposer::Verified { identity } =
                &block.attribution.protocol_proposer
            {
                check_len(
                    "block.attribution.protocol_proposer.identity",
                    identity,
                    128,
                )?;
            }
        }
        Ok(())
    }

    fn validate_gaps(&self) -> Result<(), WireError> {
        let known: HashSet<NodeId> = self
            .inventory
            .nodes()
            .iter()
            .map(|node| node.node_id)
            .collect();
        let mut seen_gaps = HashSet::with_capacity(self.history_gaps.len());
        for gap in &self.history_gaps {
            if !seen_gaps.insert((gap.node_id, gap.from_height, gap.to_height)) {
                return Err(WireError::DuplicateHistoryGap {
                    node_id: gap.node_id,
                    from_height: gap.from_height,
                    to_height: gap.to_height,
                });
            }
            if !known.contains(&gap.node_id) {
                return Err(WireError::HistoryGapForUnknownNode {
                    node_id: gap.node_id,
                });
            }
            if gap.from_height > gap.to_height {
                return Err(WireError::ReversedGapRange {
                    node_id: gap.node_id,
                    from_height: gap.from_height,
                    to_height: gap.to_height,
                });
            }
            check_block_height("history_gap.height", gap.from_height)?;
            check_block_height("history_gap.height", gap.to_height)?;
            if gap
                .to_height
                .saturating_sub(gap.from_height)
                .saturating_add(1)
                > crate::protocol::MAX_HISTORY_GAP_HEIGHT_SPAN
            {
                return Err(WireError::ValueOutOfRange {
                    field: "history_gap.height_span",
                });
            }
            check_timestamp("history_gap.recorded_at", gap.recorded_at)?;
            check_len("history_gap.reason", &gap.reason, 512)?;
        }
        Ok(())
    }
}

fn validate_host_components(host: &HostObservation) -> Result<(), WireError> {
    validate_component("cpu_percent", &host.cpu_percent)?;
    validate_component("memory", &host.memory)?;
    validate_component("load", &host.load)?;
    validate_component("disk", &host.disk)?;
    validate_component("network_throughput", &host.network_throughput)?;
    validate_component("clock_skew", &host.clock_skew)?;
    validate_component("spool", &host.spool)?;
    if let Some(cpu) = host.cpu_percent.latest {
        if !cpu.is_finite() {
            return Err(WireError::ValueNotFinite {
                field: "host.cpu_percent",
            });
        }
        if !(0.0..=100.0).contains(&cpu) {
            return Err(WireError::ValueOutOfRange {
                field: "host.cpu_percent",
            });
        }
    }
    if let Some(load) = &host.load.latest {
        for value in [load.load1, load.load5, load.load15] {
            if !value.is_finite() {
                return Err(WireError::ValueNotFinite { field: "host.load" });
            }
            if value < 0.0 {
                return Err(WireError::ValueOutOfRange { field: "host.load" });
            }
        }
    }
    if let Some(memory) = &host.memory.latest {
        check_i64_range("host.memory.total_bytes", memory.total_bytes)?;
        check_i64_range("host.memory.used_bytes", memory.used_bytes)?;
        if memory.used_bytes > memory.total_bytes {
            return Err(WireError::UsedExceedsTotal {
                field: "host.memory.used_bytes",
            });
        }
    }
    if let Some(network) = &host.network_throughput.latest {
        check_i64_range(
            "host.network_throughput.rx_bytes_per_sec",
            network.rx_bytes_per_sec,
        )?;
        check_i64_range(
            "host.network_throughput.tx_bytes_per_sec",
            network.tx_bytes_per_sec,
        )?;
    }
    if let Some(disk) = &host.disk.latest {
        check_entries("disk.mounts", disk.mounts.len(), 128)?;
        check_unique(
            "disk.mounts[].mount_path",
            disk.mounts.iter().map(|mount| mount.mount_path.as_str()),
        )?;
        for mount in &disk.mounts {
            check_len("disk.mounts[].mount_path", &mount.mount_path, 4096)?;
            check_i64_range("disk.mounts[].total_bytes", mount.total_bytes)?;
            check_i64_range("disk.mounts[].used_bytes", mount.used_bytes)?;
            if mount.used_bytes > mount.total_bytes {
                return Err(WireError::UsedExceedsTotal {
                    field: "disk.mounts[].used_bytes",
                });
            }
        }
    }
    if let Some(spool) = &host.spool.latest {
        check_i64_range("host.spool.queued_bytes", spool.queued_bytes)?;
        check_i64_range("host.spool.queued_reports", spool.queued_reports)?;
        check_i64_range(
            "host.spool.oldest_queued_age_ms",
            spool.oldest_queued_age_ms,
        )?;
        check_i64_range("host.spool.dropped_reports", spool.dropped_reports)?;
        check_i64_range("host.spool.dropped_samples", spool.dropped_samples)?;
        if let Some(capacity_bytes) = spool.capacity_bytes {
            check_i64_range("host.spool.capacity_bytes", capacity_bytes)?;
        }
        if let Some(max_age_seconds) = spool.max_age_seconds {
            check_i64_range("host.spool.max_age_seconds", max_age_seconds)?;
        }
        if let Some(pending) = spool.pending_history_gaps {
            check_i64_range("host.spool.pending_history_gaps", pending)?;
        }
        if let Some(at) = spool.last_delivery_at {
            check_timestamp("host.spool.last_delivery_at", at)?;
        }
        if let Some((from, to)) = spool.dropped_sequence_range {
            check_i64_pair("host.spool.dropped_sequence_range", from, to)?;
        }
        if let Some((from, to)) = spool.dropped_time_range {
            check_timestamp("host.spool.dropped_time_range", from)?;
            check_timestamp("host.spool.dropped_time_range", to)?;
            if from > to {
                return Err(WireError::ValueOutOfRange {
                    field: "host.spool.dropped_time_range",
                });
            }
        }
        if let Some((from, to)) = spool.dropped_height_range {
            check_block_height("host.spool.dropped_height_range", from)?;
            check_block_height("host.spool.dropped_height_range", to)?;
            if from > to {
                return Err(WireError::ValueOutOfRange {
                    field: "host.spool.dropped_height_range",
                });
            }
        }
        if let Some(state) = &spool.shutdown_state {
            if !crate::protocol::VALID_SHUTDOWN_STATES.contains(&state.as_str()) {
                return Err(WireError::ValueOutOfRange {
                    field: "host.spool.shutdown_state",
                });
            }
        }
        if let Some(at) = spool.shutdown_started_at {
            check_timestamp("host.spool.shutdown_started_at", at)?;
        }
        if let Some(at) = spool.shutdown_deadline_at {
            check_timestamp("host.spool.shutdown_deadline_at", at)?;
        }
        if let Some(at) = spool.shutdown_finished_at {
            check_timestamp("host.spool.shutdown_finished_at", at)?;
        }
        if let Some((from, to)) = spool.shutdown_unresolved_range {
            check_i64_pair("host.spool.shutdown_unresolved_range", from, to)?;
        }
        if let Some(error) = &spool.last_delivery_error {
            check_len(
                "host.spool.last_delivery_error",
                error,
                MAX_DIAGNOSTIC_TEXT_BYTES,
            )?;
        }
        if let Some(error) = &spool.store_error {
            check_len("host.spool.store_error", error, MAX_DIAGNOSTIC_TEXT_BYTES)?;
        }
        if let Some(error) = &spool.shutdown_last_error {
            check_len(
                "host.spool.shutdown_last_error",
                error,
                MAX_DIAGNOSTIC_TEXT_BYTES,
            )?;
        }
    }
    Ok(())
}

fn validate_chain_components(chain: &NodeChainObservation) -> Result<(), WireError> {
    validate_component("rpc", &chain.rpc)?;
    validate_component("sync", &chain.sync)?;
    validate_component("consensus", &chain.consensus)?;
    validate_component("network_identity", &chain.network_identity)?;
    validate_component("static_metadata", &chain.static_metadata)?;
    if let Some(peers) = &chain.peers {
        validate_component("peers", peers)?;
    }
    Ok(())
}

fn validate_peer_snapshot(
    node_id: NodeId,
    component: &crate::component::ComponentObservation<PeerSnapshot>,
) -> Result<(), WireError> {
    let Some(snapshot) = component.latest.as_ref() else {
        return Ok(());
    };
    if snapshot.peers.len() > crate::protocol::MAX_PEERS {
        return Err(WireError::TooManyEntries {
            field: "peers",
            len: snapshot.peers.len(),
            max: crate::protocol::MAX_PEERS,
        });
    }
    let mut peer_ids = HashSet::with_capacity(snapshot.peers.len());
    for peer in &snapshot.peers {
        if peer.peer_id.is_empty() {
            return Err(WireError::ValueOutOfRange {
                field: "peers[].peer_id",
            });
        }
        check_len(
            "peers[].peer_id",
            &peer.peer_id,
            crate::protocol::MAX_PEER_ID_BYTES,
        )?;
        if !peer_ids.insert(peer.peer_id.as_str()) {
            return Err(WireError::DuplicatePeerId {
                node_id,
                peer_id: peer.peer_id.clone(),
            });
        }
        if let Some(remote_ip) = &peer.remote_ip {
            check_len(
                "peers[].remote_ip",
                remote_ip,
                crate::protocol::MAX_PEER_REMOTE_IP_BYTES,
            )?;
            if remote_ip.parse::<IpAddr>().is_err() {
                return Err(WireError::ValueOutOfRange {
                    field: "peers[].remote_ip",
                });
            }
        }
        if let Some(client_name) = &peer.client_name {
            if client_name.is_empty() {
                return Err(WireError::ValueOutOfRange {
                    field: "peers[].client_name",
                });
            }
            check_len(
                "peers[].client_name",
                client_name,
                crate::protocol::MAX_PEER_CLIENT_NAME_BYTES,
            )?;
        }
        check_entries(
            "peers[].caps",
            peer.caps.len(),
            crate::protocol::MAX_PEER_CAPABILITIES,
        )?;
        let mut capabilities = HashSet::with_capacity(peer.caps.len());
        for cap in &peer.caps {
            if cap.is_empty() {
                return Err(WireError::ValueOutOfRange {
                    field: "peers[].caps[]",
                });
            }
            if !capabilities.insert(cap.as_str()) {
                return Err(WireError::ValueOutOfRange {
                    field: "peers[].caps",
                });
            }
            check_len(
                "peers[].caps[]",
                cap,
                crate::protocol::MAX_PEER_CAPABILITY_BYTES,
            )?;
        }
        if peer
            .cbft_protocol_version
            .is_some_and(|version| version > crate::protocol::MAX_PEER_CBFT_PROTOCOL_VERSION)
        {
            return Err(WireError::ValueOutOfRange {
                field: "peers[].cbft_protocol_version",
            });
        }
        for (field, value) in [
            ("peers[].cbft_highest_qc_block", peer.cbft_highest_qc_block),
            ("peers[].cbft_locked_block", peer.cbft_locked_block),
            ("peers[].cbft_commit_block", peer.cbft_commit_block),
        ] {
            if value.is_some_and(|value| value > crate::protocol::MAX_PEER_CBFT_BLOCK) {
                return Err(WireError::ValueOutOfRange { field });
            }
        }
    }
    Ok(())
}

fn check_unique<'a>(
    field: &'static str,
    values: impl IntoIterator<Item = &'a str>,
) -> Result<(), WireError> {
    let mut seen = HashSet::new();
    for value in values {
        if !seen.insert(value) {
            return Err(WireError::ValueOutOfRange { field });
        }
    }
    Ok(())
}

fn check_i64_pair(field: &'static str, from: u64, to: u64) -> Result<(), WireError> {
    check_i64_range(field, from)?;
    check_i64_range(field, to)?;
    if from > to {
        return Err(WireError::ValueOutOfRange { field });
    }
    Ok(())
}

fn check_entries(field: &'static str, len: usize, max: usize) -> Result<(), WireError> {
    if len > max {
        return Err(WireError::TooManyEntries { field, len, max });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentStatus;

    /// A minimal structurally valid report used to exercise invariants.
    pub(crate) fn minimal_report() -> AgentReport {
        let fixture = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/report_v1_minimal.json"
        ));
        serde_json::from_str(fixture).unwrap()
    }

    #[test]
    fn minimal_report_is_valid() {
        let report = minimal_report();
        assert_eq!(report.validate(), Ok(()));
    }

    fn fail<T>(component: &mut crate::component::ComponentObservation<T>) {
        component.status = ComponentStatus::Error;
        component.latest = None;
        component.latest_observed_at = None;
        component.error = Some(crate::component::BoundedError {
            code: "unavailable".into(),
            message: "attempt failed".into(),
        });
    }

    #[test]
    fn a_report_keeps_host_and_same_node_last_good_values() {
        let previous = minimal_report();
        let mut current = minimal_report();
        fail(&mut current.host.clock_skew);
        fail(&mut current.nodes[0].chain.rpc);

        current.keep_last_good(&previous);

        assert_eq!(current.host.clock_skew.status, ComponentStatus::Error);
        assert_eq!(
            current.host.clock_skew.latest,
            previous.host.clock_skew.latest
        );
        assert_eq!(current.nodes[0].chain.rpc.status, ComponentStatus::Error);
        assert_eq!(
            current.nodes[0].chain.rpc.latest,
            previous.nodes[0].chain.rpc.latest
        );
        assert_eq!(current.validate(), Ok(()));
    }

    #[test]
    fn a_node_never_takes_another_nodes_last_good_values() {
        let mut previous = minimal_report();
        previous.nodes[0].node_id = "0195f2a1-0099-4099-8099-000000000099".parse().unwrap();
        let mut current = minimal_report();
        fail(&mut current.nodes[0].chain.rpc);

        current.keep_last_good(&previous);

        assert_eq!(current.nodes[0].chain.rpc.latest, None);
    }

    /// Issue #243: the Agent write guard, the Store loader and the wire
    /// contract must share one bound, so it is pinned here.
    #[test]
    fn block_chain_time_contract_bounds_are_exact() {
        assert_eq!(BLOCK_TIMESTAMP_FIELD, "block.block_timestamp_ms");
        assert_eq!(MAX_BLOCK_TIMESTAMP_MS, 4_102_444_800_000);
        assert_eq!(check_block_chain_time_ms(0), Ok(()));
        assert_eq!(check_block_chain_time_ms(MAX_BLOCK_TIMESTAMP_MS), Ok(()));
        assert_eq!(
            check_block_chain_time_ms(MAX_BLOCK_TIMESTAMP_MS + 1),
            Err(WireError::ValueOutOfRange {
                field: BLOCK_TIMESTAMP_FIELD
            })
        );
    }

    /// A millisecond timestamp read as seconds (a Node without
    /// --http.ethcompatible) must be the only thing the envelope complains
    /// about, under the shared field name and wording operators quote.
    #[test]
    fn a_millisecond_block_timestamp_is_refused_under_the_shared_field_name() {
        let mut report = minimal_report();
        report.block_summaries.push(millisecond_summary());
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: BLOCK_TIMESTAMP_FIELD
            })
        );
        assert_eq!(
            report.validate().unwrap_err().to_string(),
            "field block.block_timestamp_ms is outside its contract range"
        );

        report.block_summaries[0].block_timestamp_ms = MAX_BLOCK_TIMESTAMP_MS;
        assert_eq!(report.validate(), Ok(()));
    }

    fn millisecond_summary() -> crate::block::BlockSummary {
        let node_id = minimal_report().nodes[0].node_id;
        crate::block::BlockSummary {
            node_id,
            network_identity: crate::network::NetworkIdentity {
                genesis_hash: format!("0x{}", "a".repeat(64)).parse().unwrap(),
                chain_id: 210425,
                p2p_network_id: 210425,
                address_hrp: None,
            },
            block_number: 161_253_346,
            block_hash: format!("0x{}", "c".repeat(64)).parse().unwrap(),
            parent_hash: format!("0x{}", "d".repeat(64)).parse().unwrap(),
            block_timestamp_ms: 1_792_034_712_000_000,
            observed_at: "2026-10-15T03:24:42Z".parse().unwrap(),
            transaction_count: 0,
            block_interval_ms: None,
            source: crate::block::BlockSource::Subscription,
            attribution: crate::block::BlockProductionAttribution::unknown_attribution(
                format!("0x{}", "a".repeat(40)).parse().unwrap(),
                "issue 243 regression",
            ),
        }
    }

    #[test]
    fn unsupported_protocol_major_is_rejected() {
        let mut report = minimal_report();
        report.protocol_version = 2;
        assert_eq!(
            report.validate(),
            Err(WireError::UnsupportedProtocolVersion {
                got: 2,
                supported: 1
            })
        );
        report.protocol_version = 0;
        assert!(report.validate().is_err());
    }

    #[test]
    fn sequence_must_start_at_one() {
        let mut report = minimal_report();
        report.report_sequence = 0;
        assert_eq!(report.validate(), Err(WireError::ReportSequenceZero));
    }

    #[test]
    fn drained_requires_previous_boot_id() {
        let mut report = minimal_report();
        report.boot_transition = BootTransition::DrainedPrevious;
        assert_eq!(
            report.validate(),
            Err(WireError::MissingPreviousBootId {
                transition: BootTransition::DrainedPrevious
            })
        );
        report.previous_boot_id = Some(report.boot_id);
        assert_eq!(report.validate(), Ok(()));
    }

    #[test]
    fn continuing_rejects_previous_boot_id() {
        let mut report = minimal_report();
        report.previous_boot_id = Some(report.boot_id);
        assert_eq!(
            report.validate(),
            Err(WireError::UnexpectedPreviousBootId {
                transition: BootTransition::Continuing
            })
        );
    }

    #[test]
    fn recovered_after_stale_is_reserved() {
        let mut report = minimal_report();
        report.boot_transition = BootTransition::RecoveredAfterStale;
        report.previous_boot_id = Some(report.boot_id);
        assert_eq!(
            report.validate(),
            Err(WireError::ReservedBootTransitionInV1 {
                transition: BootTransition::RecoveredAfterStale
            })
        );
    }

    #[test]
    fn inventory_revision_must_be_positive() {
        let mut report = minimal_report();
        report.inventory.revision = 0;
        assert_eq!(report.validate(), Err(WireError::InventoryRevisionZero));
    }

    #[test]
    fn duplicate_inventory_node_is_rejected() {
        let mut report = minimal_report();
        let node = report.inventory.nodes[0].clone();
        report.inventory.nodes.push(node);
        assert_eq!(
            report.validate(),
            Err(WireError::DuplicateInventoryNode {
                node_id: report.inventory.nodes[0].node_id
            })
        );
    }

    #[test]
    fn observations_must_reference_inventory_nodes() {
        let mut report = minimal_report();
        report.nodes[0].node_id = "99999999-9999-4999-8999-999999999999".parse().unwrap();
        assert!(matches!(
            report.validate(),
            Err(WireError::ObservationForUnknownNode { .. })
        ));
    }

    #[test]
    fn observations_must_cover_every_inventory_node_exactly_once() {
        let mut report = minimal_report();
        report.nodes.clear();
        assert!(matches!(
            report.validate(),
            Err(WireError::MissingNodeObservation { node_id }) if node_id == report.inventory.nodes[0].node_id
        ));

        let mut report = minimal_report();
        report.nodes.push(report.nodes[0].clone());
        assert!(matches!(
            report.validate(),
            Err(WireError::DuplicateNodeObservation { node_id }) if node_id == report.inventory.nodes[0].node_id
        ));
    }

    #[test]
    fn reversed_gap_range_is_rejected() {
        let mut report = minimal_report();
        let mut gap = crate::gap::HistoryGap {
            node_id: report.inventory.nodes[0].node_id,
            kind: crate::gap::GapKind::SpoolOverflow,
            from_height: 20,
            to_height: 10,
            reason: "capacity cleanup".into(),
            recorded_at: report.generated_at,
        };
        report.history_gaps.push(gap.clone());
        assert_eq!(
            report.validate(),
            Err(WireError::ReversedGapRange {
                node_id: gap.node_id,
                from_height: 20,
                to_height: 10
            })
        );
        gap.from_height = 10;
        gap.to_height = 20;
        report.history_gaps.pop();
        report.history_gaps.push(gap);
        assert_eq!(report.validate(), Ok(()));
    }

    #[test]
    fn duplicate_block_sample_is_rejected() {
        let mut report: AgentReport = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/report_v1_canonical.json"
        )))
        .unwrap();
        let sample = report.block_summaries[0].clone();
        report.block_summaries.push(sample.clone());
        assert_eq!(
            report.validate(),
            Err(WireError::DuplicateBlockSample {
                node_id: sample.node_id,
                height: sample.block_number,
            })
        );
    }

    #[test]
    fn block_quantities_fit_the_sqlite_projection() {
        let mut report: AgentReport = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/report_v1_canonical.json"
        )))
        .unwrap();
        report.block_summaries[0].transaction_count = i64::MAX as u64 + 1;
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "block.transaction_count"
            })
        );
    }

    #[test]
    fn duplicate_history_gap_is_rejected() {
        let mut report = minimal_report();
        let gap = crate::gap::HistoryGap {
            node_id: report.inventory.nodes[0].node_id,
            kind: crate::gap::GapKind::SpoolOverflow,
            from_height: 10,
            to_height: 20,
            reason: "capacity cleanup".into(),
            recorded_at: report.generated_at,
        };
        report.history_gaps.push(gap.clone());
        report.history_gaps.push(gap.clone());
        assert_eq!(
            report.validate(),
            Err(WireError::DuplicateHistoryGap {
                node_id: gap.node_id,
                from_height: gap.from_height,
                to_height: gap.to_height,
            })
        );
    }

    #[test]
    fn history_gap_span_is_bounded() {
        let mut report = minimal_report();
        report.history_gaps.push(crate::gap::HistoryGap {
            node_id: report.inventory.nodes[0].node_id,
            kind: crate::gap::GapKind::SpoolOverflow,
            from_height: 1,
            to_height: crate::protocol::MAX_HISTORY_GAP_HEIGHT_SPAN + 1,
            reason: "too broad".into(),
            recorded_at: report.generated_at,
        });
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "history_gap.height_span"
            })
        );
    }

    #[test]
    fn history_gap_heights_fit_the_sqlite_projection() {
        let mut report = minimal_report();
        report.history_gaps.push(crate::gap::HistoryGap {
            node_id: report.inventory.nodes[0].node_id,
            kind: crate::gap::GapKind::SpoolOverflow,
            from_height: i64::MAX as u64 + 1,
            to_height: i64::MAX as u64 + 1,
            reason: "outside sqlite range".into(),
            recorded_at: report.generated_at,
        });
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "history_gap.height"
            })
        );
    }

    #[test]
    fn generated_timestamp_outside_contract_is_rejected() {
        let mut report = minimal_report();
        report.generated_at = "2200-01-01T00:00:00Z".parse().unwrap();
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "generated_at"
            })
        );
    }
    #[test]
    fn component_invariant_violations_are_reported() {
        let mut report = minimal_report();
        let mut component = report.host.cpu_percent.clone();
        component.status = ComponentStatus::Ok;
        component.latest = Some(42.0);
        component.latest_observed_at = None;
        report.host.cpu_percent = component;
        assert!(matches!(
            report.validate(),
            Err(WireError::ComponentLatestWithoutObservedAt {
                component: "cpu_percent"
            })
        ));
    }

    #[test]
    fn bounded_error_too_long_is_rejected() {
        let mut report = minimal_report();
        let mut component = report.host.cpu_percent.clone();
        component.status = ComponentStatus::Error;
        component.error = Some(crate::component::BoundedError {
            code: "boom".into(),
            message: "x".repeat(1025),
        });
        report.host.cpu_percent = component;
        assert!(matches!(
            report.validate(),
            Err(WireError::FieldTooLong {
                field: "error.message",
                ..
            })
        ));
    }

    #[test]
    fn agent_version_too_long_is_rejected() {
        let mut report = minimal_report();
        report.agent_version = "v".repeat(129);
        assert!(matches!(
            report.validate(),
            Err(WireError::FieldTooLong {
                field: "agent_version",
                ..
            })
        ));
    }

    #[test]
    fn empty_inventory_and_empty_samples_are_authoritative() {
        let mut report = minimal_report();
        report.inventory.nodes.clear();
        report.nodes.clear();
        assert_eq!(report.validate(), Ok(()));
    }

    #[test]
    fn boot_transition_wire_forms() {
        assert_eq!(
            serde_json::to_string(&BootTransition::DrainedPrevious).unwrap(),
            "\"drained_previous\""
        );
        assert_eq!(
            serde_json::to_string(&BootTransition::RecoveredAfterStale).unwrap(),
            "\"recovered_after_stale\""
        );
        assert!(serde_json::from_str::<BootTransition>("\"jumping\"").is_err());
    }

    #[test]
    fn block_and_gap_heights_reject_i64_max() {
        let mut block_report: AgentReport = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/report_v1_canonical.json"
        )))
        .unwrap();
        block_report.block_summaries[0].block_number = i64::MAX as u64;
        assert_eq!(
            block_report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "block.block_number"
            })
        );

        let mut gap_report = minimal_report();
        gap_report.history_gaps.push(crate::gap::HistoryGap {
            node_id: gap_report.inventory.nodes[0].node_id,
            kind: crate::gap::GapKind::UnrecoverableBackfill,
            from_height: (i64::MAX - 1) as u64,
            to_height: i64::MAX as u64,
            reason: "edge".into(),
            recorded_at: gap_report.generated_at,
        });
        assert_eq!(
            gap_report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "history_gap.height"
            })
        );
    }

    #[test]
    fn rejects_invalid_shutdown_state_and_duplicate_mounts_namespaces_methods() {
        let mut report = minimal_report();
        report.host.spool.latest = Some(crate::observation::SpoolDiagnostics {
            queued_bytes: 0,
            queued_reports: 0,
            oldest_queued_age_ms: 0,
            dropped_reports: 0,
            dropped_samples: 0,
            in_flight: None,
            last_delivery_error: None,
            last_delivery_at: None,
            capacity_bytes: None,
            max_age_seconds: None,
            dropped_sequence_range: None,
            dropped_time_range: None,
            dropped_height_range: None,
            pending_history_gaps: None,
            report_too_large: None,
            store_fatal: None,
            store_error: None,
            shutdown_state: Some("bogus_state".into()),
            shutdown_started_at: None,
            shutdown_deadline_at: None,
            shutdown_finished_at: None,
            shutdown_unresolved_range: None,
            shutdown_last_error: None,
            shutdown_forced: None,
            shutdown_report_id: None,
        });
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "host.spool.shutdown_state"
            })
        );

        let mut report = minimal_report();
        let mount = crate::observation::MountUsage {
            mount_path: "/".into(),
            total_bytes: 100,
            used_bytes: 10,
        };
        report.host.disk.latest.as_mut().unwrap().mounts = vec![mount.clone(), mount];
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "disk.mounts[].mount_path"
            })
        );

        let mut report = minimal_report();
        let ns = report.nodes[0]
            .chain
            .rpc
            .latest
            .as_ref()
            .unwrap()
            .namespaces[0]
            .clone();
        report.nodes[0]
            .chain
            .rpc
            .latest
            .as_mut()
            .unwrap()
            .namespaces
            .push(ns);
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "rpc.namespaces"
            })
        );

        let mut report = minimal_report();
        let method = report.nodes[0].chain.rpc.latest.as_ref().unwrap().methods[0].clone();
        report.nodes[0]
            .chain
            .rpc
            .latest
            .as_mut()
            .unwrap()
            .methods
            .push(method);
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "rpc.methods"
            })
        );
    }

    #[test]
    fn rejects_u64_above_i64_max_and_out_of_contract_component_timestamps() {
        let over_i64 = i64::MAX as u64 + 1;

        let mut report = minimal_report();
        report.agent_epoch = over_i64;
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "agent_epoch"
            })
        );

        let mut report = minimal_report();
        report.report_sequence = over_i64;
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "report_sequence"
            })
        );

        let mut report = minimal_report();
        report.inventory.revision = over_i64;
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "inventory.revision"
            })
        );

        let mut report = minimal_report();
        report.host.cpu_percent.state_revision = over_i64;
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "component.state_revision"
            })
        );

        let mut report = minimal_report();
        report.host.memory.latest.as_mut().unwrap().total_bytes = over_i64;
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "host.memory.total_bytes"
            })
        );

        let mut report = minimal_report();
        report.nodes[0]
            .chain
            .sync
            .latest
            .as_mut()
            .unwrap()
            .highest_block = i64::MAX as u64;
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "sync.highest_block"
            })
        );

        let mut report = minimal_report();
        let extreme: Rfc3339 = "9999-12-31T23:59:59Z".parse().unwrap();
        report.host.cpu_percent.attempted_at = Some(extreme);
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "component.attempted_at"
            })
        );

        let mut report = minimal_report();
        report.host.cpu_percent.latest_observed_at = Some(extreme);
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "component.latest_observed_at"
            })
        );

        let mut report = minimal_report();
        report.history_gaps.push(crate::gap::HistoryGap {
            node_id: report.inventory.nodes[0].node_id,
            kind: crate::gap::GapKind::SpoolOverflow,
            from_height: 1,
            to_height: 2,
            reason: "out of range stamp".into(),
            recorded_at: extreme,
        });
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "history_gap.recorded_at"
            })
        );
    }

    #[test]
    fn enforces_max_diagnostic_text_bytes_and_node_key_window() {
        use crate::protocol::MAX_DIAGNOSTIC_TEXT_BYTES;

        let canonical: AgentReport = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/report_v1_canonical.json"
        )))
        .unwrap();

        let at_limit = "x".repeat(MAX_DIAGNOSTIC_TEXT_BYTES);
        let over_limit = "x".repeat(MAX_DIAGNOSTIC_TEXT_BYTES + 1);

        let mut ok_report = canonical.clone();
        ok_report.block_summaries[0].attribution.seal_recovery_rule = Some(at_limit.clone());
        ok_report.block_summaries[0].attribution.seal_evidence = Some(at_limit.clone());
        let ok_spool = ok_report.host.spool.latest.as_mut().unwrap();
        ok_spool.last_delivery_error = Some(at_limit.clone());
        ok_spool.store_error = Some(at_limit.clone());
        ok_spool.shutdown_last_error = Some(at_limit);
        assert_eq!(ok_report.validate(), Ok(()));

        let mut report = canonical.clone();
        report.block_summaries[0].attribution.seal_recovery_rule = Some(over_limit.clone());
        assert_eq!(
            report.validate(),
            Err(WireError::FieldTooLong {
                field: "block_summaries.attribution.seal_recovery_rule",
                len: MAX_DIAGNOSTIC_TEXT_BYTES + 1,
                max: MAX_DIAGNOSTIC_TEXT_BYTES,
            })
        );

        let mut report = canonical.clone();
        report.block_summaries[0].attribution.seal_evidence = Some(over_limit.clone());
        assert_eq!(
            report.validate(),
            Err(WireError::FieldTooLong {
                field: "block_summaries.attribution.seal_evidence",
                len: MAX_DIAGNOSTIC_TEXT_BYTES + 1,
                max: MAX_DIAGNOSTIC_TEXT_BYTES,
            })
        );

        let mut report = canonical.clone();
        report
            .host
            .spool
            .latest
            .as_mut()
            .unwrap()
            .last_delivery_error = Some(over_limit.clone());
        assert_eq!(
            report.validate(),
            Err(WireError::FieldTooLong {
                field: "host.spool.last_delivery_error",
                len: MAX_DIAGNOSTIC_TEXT_BYTES + 1,
                max: MAX_DIAGNOSTIC_TEXT_BYTES,
            })
        );

        let mut report = canonical.clone();
        report.host.spool.latest.as_mut().unwrap().store_error = Some(over_limit.clone());
        assert_eq!(
            report.validate(),
            Err(WireError::FieldTooLong {
                field: "host.spool.store_error",
                len: MAX_DIAGNOSTIC_TEXT_BYTES + 1,
                max: MAX_DIAGNOSTIC_TEXT_BYTES,
            })
        );

        let mut report = canonical.clone();
        report
            .host
            .spool
            .latest
            .as_mut()
            .unwrap()
            .shutdown_last_error = Some(over_limit);
        assert_eq!(
            report.validate(),
            Err(WireError::FieldTooLong {
                field: "host.spool.shutdown_last_error",
                len: MAX_DIAGNOSTIC_TEXT_BYTES + 1,
                max: MAX_DIAGNOSTIC_TEXT_BYTES,
            })
        );

        let mut report = canonical;
        let key = report.block_summaries[0]
            .attribution
            .node_key
            .get_or_insert_with(|| crate::block::NodeKeyEvidence {
                fingerprint: "0x0000000000000000000000000000000000000000"
                    .parse()
                    .unwrap(),
                valid_from: None,
                valid_until: None,
                history_complete: true,
            });
        key.valid_from = Some("2026-08-12T10:10:00Z".parse().unwrap());
        key.valid_until = Some("2026-08-12T10:00:00Z".parse().unwrap());
        assert_eq!(
            report.validate(),
            Err(WireError::ValueOutOfRange {
                field: "block_summaries.attribution.node_key.valid_until"
            })
        );
    }
}
