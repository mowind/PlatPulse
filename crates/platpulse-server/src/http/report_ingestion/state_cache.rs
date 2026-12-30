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
use std::sync::RwLock;

use super::peers::StoredPeerState;

const MAX_CACHED_NODES: usize = 4096;

#[derive(Debug, Clone)]
pub(super) struct CachedNodePeers {
    pub(super) stored: StoredPeerState,
    pub(super) open_presence: HashSet<String>,
}

#[derive(Debug, Clone)]
pub(super) struct CachedNodeRpc {
    pub(super) namespaces: BTreeSet<String>,
    pub(super) methods: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct CachedNodeEntry {
    peers: Option<CachedNodePeers>,
    rpc: Option<CachedNodeRpc>,
}

#[derive(Debug, Default)]
pub(super) struct PendingIngestionCacheUpdate {
    pub(super) peers: Vec<(String, CachedNodePeers)>,
    pub(super) rpc: Vec<(String, CachedNodeRpc)>,
}

impl PendingIngestionCacheUpdate {
    pub(super) fn is_empty(&self) -> bool {
        self.peers.is_empty() && self.rpc.is_empty()
    }
}

#[derive(Default)]
pub(crate) struct IngestionStateCache {
    entries: RwLock<HashMap<String, CachedNodeEntry>>,
}

impl IngestionStateCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(super) fn get_peers(&self, node_id: &str) -> Option<CachedNodePeers> {
        let entries = self
            .entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.get(node_id).and_then(|e| e.peers.clone())
    }

    pub(super) fn get_rpc(&self, node_id: &str) -> Option<CachedNodeRpc> {
        let entries = self
            .entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.get(node_id).and_then(|e| e.rpc.clone())
    }

    pub(super) fn apply(&self, update: PendingIngestionCacheUpdate) {
        if update.is_empty() {
            return;
        }
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if entries.len() >= MAX_CACHED_NODES {
            entries.clear();
        }
        for (node_id, peers) in update.peers {
            entries.entry(node_id).or_default().peers = Some(peers);
        }
        for (node_id, rpc) in update.rpc {
            entries.entry(node_id).or_default().rpc = Some(rpc);
        }
    }

    pub(crate) fn invalidate_node(&self, node_id: &str) {
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.remove(node_id);
    }

    pub(crate) fn clear(&self) {
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.clear();
    }
}
