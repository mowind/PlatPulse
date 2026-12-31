//! Bounded, transactional write-through cache for per-Node Peer and RPC
//! projections used on the Report Ingestion hot path.
//!
//! Because a single Server process owns the database exclusively, keeping the
//! last-committed Peer set, open presence IDs, and RPC namespace/method sets in
//! memory avoids re-reading unchanged rows on every Report. Updates are buffered
//! inside [`PendingIngestionCacheUpdate`] and applied only after the enclosing
//! database transaction commits; rollbacks and failed commits leave the cache
//! untouched.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, RwLock};

use crate::alerts::{CachedAlertOverrides, RawRuleRow, RuleState};
use crate::block_history::CachedNodeBlockState;
use crate::metric_history::CachedMetricOwner;
use crate::node_currency::CurrencyEvidence;
use crate::state_history::{RetainedState, StateLedger};

use super::peers::StoredPeerState;

const MAX_CACHED_NODES: usize = 4096;

pub(super) type CachedStateHistory = HashMap<String, (StateLedger, RetainedState)>;
pub(super) type CachedAlertStates = HashMap<String, RuleState>;
pub(super) type CachedAlertRules = (HashMap<String, RawRuleRow>, i64);

#[derive(Debug, Clone)]
pub(super) struct CachedNetworkNodeHead {
    pub(super) current_block: i64,
    pub(super) resync_state: Option<String>,
    pub(super) currency: CurrencyEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CachedNetworkRefHead {
    pub(super) block_number: Option<i64>,
    pub(super) observed_at: String,
    pub(super) confidence: &'static str,
    pub(super) eligible_source_count: i64,
    pub(super) contributing_node_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct CachedNetworkHeads {
    pub(super) nodes: HashMap<String, Arc<CachedNetworkNodeHead>>,
    pub(super) last_ref_head: Option<CachedNetworkRefHead>,
}

#[derive(Debug, Clone)]
pub(super) struct CachedNodePeers {
    pub(super) stored: StoredPeerState,
    pub(super) open_presence: Arc<HashSet<String>>,
    pub(super) had_previous_successful_snapshot: bool,
}

#[derive(Debug, Clone)]
pub(super) struct CachedNodeRpc {
    pub(super) namespaces: BTreeSet<String>,
    pub(super) methods: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct CachedNodeEntry {
    peers: Option<Arc<CachedNodePeers>>,
    rpc: Option<Arc<CachedNodeRpc>>,
    node_metrics: Option<Arc<CachedMetricOwner>>,
    state_history: Option<Arc<CachedStateHistory>>,
    active_relation: Option<(String, String)>,
    block_state: Option<Arc<CachedNodeBlockState>>,
}

#[derive(Debug, Default)]
pub(super) struct PendingIngestionCacheUpdate {
    pub(super) peers: Vec<(String, CachedNodePeers)>,
    pub(super) rpc: Vec<(String, CachedNodeRpc)>,
    pub(super) host_metrics: Vec<(String, CachedMetricOwner)>,
    pub(super) evict_host_metrics: Vec<String>,
    pub(super) host_mount_paths: Vec<(String, BTreeSet<String>)>,
    pub(super) evict_host_mount_paths: Vec<String>,
    pub(super) node_metrics: Vec<(String, CachedMetricOwner)>,
    pub(super) evict_node_metrics: Vec<String>,
    pub(super) state_history: Vec<(String, CachedStateHistory)>,
    pub(super) evict_state_history: Vec<String>,
    pub(super) relations: Vec<(String, String, String)>,
    pub(super) evict_relations: Vec<String>,
    pub(super) evict_agent_relations_except: Vec<(String, HashSet<String>)>,
    pub(super) networks: Vec<(String, crate::block_history::RegisteredNetworkIdentity)>,
    pub(super) block_states: Vec<(String, CachedNodeBlockState)>,
    pub(super) evict_block_states: Vec<String>,
    pub(super) alert_states: Vec<(String, CachedAlertStates)>,
    pub(super) clear_network_heads: bool,
    pub(super) network_heads: Vec<(String, Arc<CachedNetworkHeads>)>,
    pub(super) alert_rules: Option<Arc<CachedAlertRules>>,
    pub(super) alert_overrides: Option<Arc<CachedAlertOverrides>>,
}

impl PendingIngestionCacheUpdate {
    pub(super) fn is_empty(&self) -> bool {
        self.peers.is_empty()
            && self.rpc.is_empty()
            && self.host_metrics.is_empty()
            && self.evict_host_metrics.is_empty()
            && self.host_mount_paths.is_empty()
            && self.evict_host_mount_paths.is_empty()
            && self.node_metrics.is_empty()
            && self.evict_node_metrics.is_empty()
            && self.state_history.is_empty()
            && self.evict_state_history.is_empty()
            && self.relations.is_empty()
            && self.evict_relations.is_empty()
            && self.evict_agent_relations_except.is_empty()
            && self.networks.is_empty()
            && self.block_states.is_empty()
            && self.evict_block_states.is_empty()
            && self.alert_states.is_empty()
            && !self.clear_network_heads
            && self.network_heads.is_empty()
            && self.alert_rules.is_none()
            && self.alert_overrides.is_none()
    }
}

#[derive(Default)]
struct CacheInner {
    nodes: HashMap<String, CachedNodeEntry>,
    host_metrics: HashMap<String, Arc<CachedMetricOwner>>,
    host_mount_paths: HashMap<String, Arc<BTreeSet<String>>>,
    alert_states: HashMap<String, Arc<CachedAlertStates>>,
    network_heads: HashMap<String, Arc<CachedNetworkHeads>>,
    alert_rules: Option<Arc<CachedAlertRules>>,
    alert_overrides: Option<Arc<CachedAlertOverrides>>,
    networks: HashMap<String, crate::block_history::RegisteredNetworkIdentity>,
}

#[derive(Default)]
pub(crate) struct IngestionStateCache {
    inner: RwLock<CacheInner>,
}

impl IngestionStateCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(super) fn get_peers(&self, node_id: &str) -> Option<Arc<CachedNodePeers>> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.nodes.get(node_id).and_then(|e| e.peers.clone())
    }

    pub(super) fn get_rpc(&self, node_id: &str) -> Option<Arc<CachedNodeRpc>> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.nodes.get(node_id).and_then(|e| e.rpc.clone())
    }

    pub(super) fn get_host_metrics(&self, agent_id: &str) -> Option<Arc<CachedMetricOwner>> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.host_metrics.get(agent_id).cloned()
    }

    pub(super) fn get_host_mount_paths(&self, agent_id: &str) -> Option<Arc<BTreeSet<String>>> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.host_mount_paths.get(agent_id).cloned()
    }

    pub(super) fn get_node_metrics(&self, node_id: &str) -> Option<Arc<CachedMetricOwner>> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner
            .nodes
            .get(node_id)
            .and_then(|e| e.node_metrics.clone())
    }

    pub(super) fn get_state_history(&self, node_id: &str) -> Option<Arc<CachedStateHistory>> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner
            .nodes
            .get(node_id)
            .and_then(|e| e.state_history.clone())
    }

    pub(super) fn get_relation(&self, node_id: &str) -> Option<(String, String)> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner
            .nodes
            .get(node_id)
            .and_then(|e| e.active_relation.clone())
    }

    pub(super) fn get_block_state(&self, node_id: &str) -> Option<Arc<CachedNodeBlockState>> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.nodes.get(node_id).and_then(|e| e.block_state.clone())
    }

    pub(super) fn get_alert_states(&self, subject_key: &str) -> Option<Arc<CachedAlertStates>> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.alert_states.get(subject_key).cloned()
    }

    pub(super) fn get_network_heads(&self, network_key: &str) -> Option<Arc<CachedNetworkHeads>> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.network_heads.get(network_key).cloned()
    }

    pub(super) fn get_alert_rules(&self) -> Option<Arc<CachedAlertRules>> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.alert_rules.clone()
    }

    pub(super) fn get_alert_overrides(&self) -> Option<Arc<CachedAlertOverrides>> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.alert_overrides.clone()
    }

    pub(super) fn get_network(
        &self,
        network_key: &str,
    ) -> Option<crate::block_history::RegisteredNetworkIdentity> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.networks.get(network_key).cloned()
    }

    pub(super) fn apply(&self, update: PendingIngestionCacheUpdate) {
        if update.is_empty() {
            return;
        }
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.nodes.len() >= MAX_CACHED_NODES {
            inner.nodes.clear();
        }
        if inner.host_metrics.len() >= MAX_CACHED_NODES {
            inner.host_metrics.clear();
        }
        if inner.host_mount_paths.len() >= MAX_CACHED_NODES {
            inner.host_mount_paths.clear();
        }
        if inner.alert_states.len() >= MAX_CACHED_NODES {
            inner.alert_states.clear();
        }
        for (node_id, peers) in update.peers {
            inner.nodes.entry(node_id).or_default().peers = Some(Arc::new(peers));
        }
        for (node_id, rpc) in update.rpc {
            inner.nodes.entry(node_id).or_default().rpc = Some(Arc::new(rpc));
        }
        for agent_id in update.evict_host_metrics {
            inner.host_metrics.remove(&agent_id);
        }
        for (agent_id, metrics) in update.host_metrics {
            inner.host_metrics.insert(agent_id, Arc::new(metrics));
        }
        for agent_id in update.evict_host_mount_paths {
            inner.host_mount_paths.remove(&agent_id);
        }
        for (agent_id, paths) in update.host_mount_paths {
            inner.host_mount_paths.insert(agent_id, Arc::new(paths));
        }
        for node_id in update.evict_node_metrics {
            if let Some(entry) = inner.nodes.get_mut(&node_id) {
                entry.node_metrics = None;
            }
        }
        for (node_id, metrics) in update.node_metrics {
            inner.nodes.entry(node_id).or_default().node_metrics = Some(Arc::new(metrics));
        }
        for node_id in update.evict_state_history {
            if let Some(entry) = inner.nodes.get_mut(&node_id) {
                entry.state_history = None;
            }
        }
        for (node_id, states) in update.state_history {
            inner.nodes.entry(node_id).or_default().state_history = Some(Arc::new(states));
        }
        for node_id in update.evict_relations {
            if let Some(entry) = inner.nodes.get_mut(&node_id) {
                entry.active_relation = None;
            }
        }
        for (agent_id, keep_nodes) in update.evict_agent_relations_except {
            for (nid, entry) in inner.nodes.iter_mut() {
                if entry
                    .active_relation
                    .as_ref()
                    .is_some_and(|(aid, _)| aid == &agent_id)
                    && !keep_nodes.contains(nid)
                {
                    entry.active_relation = None;
                }
            }
        }
        for (node_id, agent_id, network_key) in update.relations {
            inner.nodes.entry(node_id).or_default().active_relation = Some((agent_id, network_key));
        }
        if inner.networks.len() >= MAX_CACHED_NODES {
            inner.networks.clear();
        }
        for (network_key, identity) in update.networks {
            inner.networks.insert(network_key, identity);
        }
        for node_id in update.evict_block_states {
            if let Some(entry) = inner.nodes.get_mut(&node_id) {
                entry.block_state = None;
            }
        }
        for (node_id, block_state) in update.block_states {
            inner.nodes.entry(node_id).or_default().block_state = Some(Arc::new(block_state));
        }
        for (subject_key, states) in update.alert_states {
            inner.alert_states.insert(subject_key, Arc::new(states));
        }
        if update.clear_network_heads {
            inner.network_heads.clear();
        }
        if inner.network_heads.len() >= MAX_CACHED_NODES {
            inner.network_heads.clear();
        }
        for (network_key, heads) in update.network_heads {
            inner.network_heads.insert(network_key, heads);
        }
        if let Some(rules) = update.alert_rules {
            inner.alert_rules = Some(rules);
        }
        if let Some(overrides) = update.alert_overrides {
            inner.alert_overrides = Some(overrides);
        }
    }

    pub(crate) fn clear_block_states(&self) {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for entry in inner.nodes.values_mut() {
            entry.block_state = None;
        }
    }

    pub(crate) fn clear_alert_states(&self) {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.alert_states.clear();
        inner.alert_rules = None;
        inner.alert_overrides = None;
    }

    pub(crate) fn invalidate_node(&self, node_id: &str) {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.nodes.remove(node_id);
        inner.alert_states.remove(node_id);
        inner.network_heads.clear();
    }

    pub(crate) fn clear_networks(&self) {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.networks.clear();
    }

    pub(crate) fn clear(&self) {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.nodes.clear();
        inner.host_metrics.clear();
        inner.host_mount_paths.clear();
        inner.alert_states.clear();
        inner.network_heads.clear();
        inner.alert_rules = None;
        inner.alert_overrides = None;
        inner.networks.clear();
    }
}
