//! The Report admission fence: the whole-Report verdict a Report receives
//! before it writes anything, and [`Admission::apply`], the Inventory writes
//! an admitted Report makes once the verdict is final.
//!
//! The order is the contract. An exact replay answers first. Then come the
//! frozen v1 route, the live Agent and its Epoch, the Report Sequence slot,
//! the Boot fences, and the stale-sequence fence. After those come the
//! revision a v1 Agent declares and Network admission of every Node. The
//! revision the Server allocates for a v2 declaration comes last, because
//! ADR 0007 allows allocation only after whole-Inventory validation and every
//! fence. A Report that breaks several rules gets the earliest verdict.
//!
//! A taken sequence comes before the Boot fences: a different body in a slot
//! another Report holds is a competing body whatever its Boot, and the
//! security event it records must not be hidden behind a stale-Boot refusal.

use axum::response::Response;
use sqlx::{Any, FromRow, Transaction};

use crate::block_history::NodeAdmission;
use crate::cutover::InventoryCutover;
use crate::http::AppState;
use platpulse_core::protocol::PROTOCOL_VERSION_V2;
use platpulse_core::{AgentReport, BootTransition, RejectionCode, ReportInventory, Sha256Hex};

use super::*;

/// The Agent row every fence reads, taken with the live predicate.
#[derive(FromRow)]
pub(super) struct AgentRow {
    pub(super) agent_epoch: i64,
    pub(super) active_boot_id: Option<String>,
    pub(super) active_boot_status: String,
    pub(super) last_report_sequence: Option<i64>,
    pub(super) last_received_at: Option<String>,
    pub(super) last_inventory_revision: i64,
    /// NULL until the Agent has an accepted Inventory.
    pub(super) inventory_sha256: Option<String>,
}

pub(super) enum ReportVerdict {
    /// This identity already holds a Receipt.
    Replay(Replay),
    /// Answered without a Receipt.
    Refused(ReportRefusal),
    /// Answered with a rejection Receipt.
    Rejected(ReportRejection),
    Admitted(Box<Admission>),
}

pub(super) enum ReportRefusal {
    /// An unseen v1 Report after the Inventory cutover (design 15.10.5).
    NotReplayable,
    /// The Agent was removed (design §15.2, #171); a late Report fails like
    /// an invalid credential.
    AgentRemoved,
    /// Another Report holds this (Epoch, Boot, sequence) slot.
    SequenceTaken,
}

pub(super) struct ReportRejection {
    pub(super) code: RejectionCode,
    pub(super) reason: &'static str,
    /// A competing Boot is a contradiction the Agent's security event counts.
    pub(super) security_event: bool,
}

impl ReportRejection {
    fn plain(code: RejectionCode, reason: &'static str) -> ReportVerdict {
        ReportVerdict::Rejected(Self {
            code,
            reason,
            security_event: false,
        })
    }

    fn competing_boot(reason: &'static str) -> ReportVerdict {
        ReportVerdict::Rejected(Self {
            code: RejectionCode::ConflictingBoot,
            reason,
            security_event: true,
        })
    }
}

/// What an admitted Report may write.
pub(super) struct Admission {
    pub(super) agent: AgentRow,
    /// The revision a frozen v1 Agent declares; v2 declares content only.
    pub(super) declared_revision: Option<u64>,
    pub(super) inventory_hash: Sha256Hex,
    /// The declaration equals the accepted Inventory.
    pub(super) inventory_unchanged: bool,
    /// The declared (v1) or allocated (v2) revision the Inventory is accepted at.
    pub(super) inventory_revision: u64,
    /// Purged Nodes are refused per Node; ownership is decided later.
    pub(super) nodes: NodeAdmission,
    /// Network identity tuples already loaded during Network admission.
    pub(super) registered_networks:
        std::collections::HashMap<String, crate::block_history::RegisteredNetworkIdentity>,
    /// Existing node owners already loaded during `admit_nodes`.
    pub(super) preloaded_owners: std::collections::HashMap<String, String>,
    /// Nodes already confirmed active and owned by this Agent in the current tx.
    pub(super) preloaded_active_nodes: std::collections::HashSet<String>,
    /// Networks loaded from DB during this admission (positive hits only).
    pub(super) newly_loaded_networks:
        Vec<(String, crate::block_history::RegisteredNetworkIdentity)>,
}

/// A storage statement failed while a Report was ingested.
pub(super) struct IngestFailure {
    pub(super) operation: &'static str,
    pub(super) error: sqlx::Error,
}

impl IngestFailure {
    pub(super) fn of(operation: &'static str) -> impl FnOnce(sqlx::Error) -> Self {
        move |error| Self { operation, error }
    }

    pub(super) fn into_response(self, state: &AppState, request_id: &str) -> Response {
        storage_failure(state, request_id, self.operation, &self.error)
    }
}

/// What applying an admitted Inventory leaves for the rest of the Report.
pub(super) enum InventoryApplied {
    /// The Inventory is projected. `ownership_contradiction` is set when the
    /// Report declared another Agent's Node without a valid pending transfer
    /// (or with a rejected or contradicting one): the source Agent's later
    /// Reports after a completed transfer land here too, and the Report
    /// records one security event for them (design §4.6).
    Applied {
        ownership_contradiction: bool,
        owned_report_node_ids: Vec<String>,
    },
    /// A Node's owner changed between admission and projection. The Report
    /// is refused whole so nothing of this decision commits, and the Agent's
    /// retry is judged against the owner it can now see (issue #280).
    OwnerChanged,
}

impl Admission {
    /// Write the Inventory side of an admitted Report: the sequence gap it
    /// opens, the transfers its declarations complete, the Nodes it retires
    /// and the Nodes it projects with their relations. Ownership refusals are
    /// recorded in [`Admission::nodes`] for the rest of the Report.
    ///
    /// Every statement must succeed: a backend that aborts the transaction on
    /// a failed statement (ADR 0013) would otherwise fail the commit later
    /// with no clue why.
    pub(super) async fn apply<I: ReportInventory>(
        &mut self,
        tx: &mut Transaction<'_, Any>,
        agent_id: &str,
        report: &AgentReport<I>,
        now_text: &str,
        cache: &IngestionStateCache,
        cache_update: &mut PendingIngestionCacheUpdate,
    ) -> Result<InventoryApplied, IngestFailure> {
        if let Some(last) = self.agent.last_report_sequence
            && report.boot_id.to_string()
                == self.agent.active_boot_id.as_deref().unwrap_or_default()
            && report.report_sequence > (last as u64).saturating_add(1)
        {
            sqlx::query("INSERT INTO report_sequence_gaps (agent_id, boot_id, from_sequence, to_sequence, created_at) VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING")
                .bind(agent_id)
                .bind(report.boot_id.to_string())
                .bind(last.saturating_add(1))
                .bind(report.report_sequence.saturating_sub(1) as i64)
                .bind(now_text)
                .execute(&mut **tx)
                .await
                .map_err(IngestFailure::of("record report sequence gap"))?;
        }
        let (ownership_contradiction, owned_report_node_ids, transferred_nodes) = self
            .resolve_ownership(tx, agent_id, report, now_text)
            .await?;
        for nid in transferred_nodes {
            cache_update.evict_relations.push(nid);
        }
        // Inventory is accepted as a complete set: ownership-refused and
        // purged Nodes reject only their own current and samples and never
        // retire valid siblings. Equal content is unchanged, so a replayed
        // declaration neither retires siblings nor rewrites ownership.
        if !self.inventory_unchanged {
            self.retire_undeclared(tx, agent_id, report, now_text)
                .await?;
        }
        let admitted_nodes: Vec<_> = report
            .inventory
            .nodes()
            .iter()
            .filter(|node| self.nodes.admits(node.node_id))
            .map(|node| (node, node.node_id.to_string()))
            .collect();
        if !self.inventory_unchanged {
            let keep: std::collections::HashSet<String> =
                admitted_nodes.iter().map(|(_, nid)| nid.clone()).collect();
            cache_update
                .evict_agent_relations_except
                .push((agent_id.to_owned(), keep));
        }
        let skip_node_upsert = self.inventory_unchanged
            && admitted_nodes
                .iter()
                .all(|(_, node_id)| self.preloaded_active_nodes.contains(node_id.as_str()));
        if !skip_node_upsert {
            for chunk in admitted_nodes.chunks(100) {
                let values =
                    std::iter::repeat_n("(?,?,?,?,?,'active','private',?,?,?)", chunk.len())
                        .collect::<Vec<_>>()
                        .join(",");
                let sql = crate::database::bind_placeholders_owned(
                    tx,
                    format!(
                        "INSERT INTO nodes (node_id, agent_id, network_key, display_name, rpc_endpoint, lifecycle, visibility, inventory_revision, first_seen_at, updated_at) \
                 VALUES {values} \
                 ON CONFLICT(node_id) DO UPDATE SET \
                 network_key=excluded.network_key, \
                 display_name=COALESCE(nodes.display_name, excluded.display_name), \
                 rpc_endpoint=excluded.rpc_endpoint, \
                 lifecycle='active', \
                 inventory_revision=excluded.inventory_revision, \
                 updated_at=excluded.updated_at \
                 WHERE nodes.agent_id=excluded.agent_id \
                 RETURNING node_id"
                    ),
                );
                let mut query = sqlx::query_scalar::<_, String>(&sql);
                for (node, node_id) in chunk {
                    query = query
                        .bind(node_id.as_str())
                        .bind(agent_id)
                        .bind(node.network_key.as_str())
                        .bind(&node.display_name)
                        .bind(node.rpc_endpoint.as_str())
                        .bind(self.inventory_revision as i64)
                        .bind(now_text)
                        .bind(now_text);
                }
                let returned = query
                    .fetch_all(&mut **tx)
                    .await
                    .map_err(IngestFailure::of("project inventory node"))?;
                // The projection only ever follows its owner: a row another Agent
                // owns is never overwritten here, even if a writer got past the
                // ownership check above.
                if returned.len() != chunk.len() {
                    tracing::warn!(
                        agent_id = %agent_id,
                        "node owner changed between admission and projection (expected {}, projected {}); report refused for retry",
                        chunk.len(),
                        returned.len()
                    );
                    return Ok(InventoryApplied::OwnerChanged);
                }
            }
        }
        let relation_items: Vec<(&str, &str, &str)> = admitted_nodes
            .iter()
            .filter(|(node, node_id)| {
                cache
                    .get_relation(node_id.as_str())
                    .is_none_or(|(cached_agent, cached_net)| {
                        cached_agent != agent_id || cached_net != node.network_key.as_str()
                    })
            })
            .map(|(node, node_id)| (node_id.as_str(), agent_id, node.network_key.as_str()))
            .collect();
        if !relation_items.is_empty() {
            crate::relationships::record_relations_batch(tx, &relation_items, now_text)
                .await
                .map_err(IngestFailure::of("record node relations"))?;
            for &(nid, aid, nk) in &relation_items {
                cache_update
                    .relations
                    .push((nid.to_owned(), aid.to_owned(), nk.to_owned()));
            }
        }
        Ok(InventoryApplied::Applied {
            ownership_contradiction,
            owned_report_node_ids,
        })
    }

    /// Decide every declared Node another Agent owns. Only a pending transfer
    /// targeting this Agent with a validated Network Identity switches
    /// ownership (design §4.6); every other outcome keeps the source
    /// authoritative and refuses the Node for this Report. Returns whether a
    /// refusal is a contradiction worth a security event, the subset of
    /// `report.nodes` owned by `agent_id`, and any transferred Node IDs.
    async fn resolve_ownership<I: ReportInventory>(
        &mut self,
        tx: &mut Transaction<'_, Any>,
        agent_id: &str,
        report: &AgentReport<I>,
        now_text: &str,
    ) -> Result<(bool, Vec<String>, Vec<String>), IngestFailure> {
        let mut owners = std::mem::take(&mut self.preloaded_owners);
        let mut contradiction = false;
        let mut transferred_nodes: Vec<String> = Vec::new();
        for node in report.inventory.nodes() {
            if !self.nodes.admits(node.node_id) {
                // Purged in Network admission.
                continue;
            }
            let node_id_str = node.node_id.to_string();
            let owner = owners.get(&node_id_str);
            if owner.is_none_or(|owner| owner == agent_id) {
                continue;
            }
            match resolve_node_transfer(tx, report, node, agent_id, now_text)
                .await
                .map_err(IngestFailure::of("resolve node transfer"))?
            {
                // Ownership switched atomically; the Node's current and
                // samples join this Report.
                TransferResolution::Completed => {
                    owners.insert(node_id_str.clone(), agent_id.to_owned());
                    transferred_nodes.push(node_id_str);
                }
                // A legitimate in-flight declaration without an identity
                // probe yet: the transfer stays pending.
                TransferResolution::Unverified => self.nodes.refuse_ownership(node.node_id),
                TransferResolution::NoTransfer
                | TransferResolution::NetworkKeyMismatch
                | TransferResolution::IdentityMismatch => {
                    self.nodes.refuse_ownership(node.node_id);
                    contradiction = true;
                }
            }
        }
        let owned_report_node_ids: Vec<String> = report
            .nodes
            .iter()
            .filter_map(|node| {
                let id = node.node_id.to_string();
                if self.nodes.admits(node.node_id)
                    || owners.get(&id).is_some_and(|owner| owner == agent_id)
                {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        Ok((contradiction, owned_report_node_ids, transferred_nodes))
    }

    /// Retire the Agent's Nodes the declaration no longer lists. An empty
    /// Inventory retires them all; a declaration whose every Node was refused
    /// retires nothing.
    async fn retire_undeclared<I: ReportInventory>(
        &self,
        tx: &mut Transaction<'_, Any>,
        agent_id: &str,
        report: &AgentReport<I>,
        now_text: &str,
    ) -> Result<(), IngestFailure> {
        let retire = IngestFailure::of("retire undeclared nodes");
        if report.inventory.nodes().is_empty() {
            sqlx::query("UPDATE nodes SET lifecycle='retired', updated_at=$1 WHERE agent_id=$2")
                .bind(now_text)
                .bind(agent_id)
                .execute(&mut **tx)
                .await
                .map_err(retire)?;
            return Ok(());
        }
        let accepted = report
            .inventory
            .nodes()
            .iter()
            .filter(|node| self.nodes.admits(node.node_id))
            .map(|node| node.node_id.to_string())
            .collect::<Vec<_>>();
        if accepted.is_empty() {
            return Ok(());
        }
        let placeholders = std::iter::repeat_n("?", accepted.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "UPDATE nodes SET lifecycle='retired', updated_at=? WHERE agent_id=? AND node_id NOT IN ({placeholders})"
            ),
        );
        let mut query = sqlx::query(&sql).bind(now_text).bind(agent_id);
        for node_id in &accepted {
            query = query.bind(node_id);
        }
        query.execute(&mut **tx).await.map_err(retire)?;
        Ok(())
    }
}

pub(super) async fn admit_report<I: ReportInventory>(
    tx: &mut Transaction<'_, Any>,
    agent_id: &str,
    report: &AgentReport<I>,
    prepared: &PreparedReportMeta,
    cutover: InventoryCutover,
    cache: &IngestionStateCache,
    batch_ctx: &mut BatchTxContext,
) -> Result<ReportVerdict, IngestFailure> {
    let (replay, sequence_taken) =
        find_replay_or_sequence_taken::<I>(tx, agent_id, report, prepared)
            .await
            .map_err(IngestFailure::of("read stored receipt"))?;
    if let Some(replay) = replay {
        return Ok(ReportVerdict::Replay(replay));
    }
    // After the coordinated cutover the frozen v1 route is replay-only. An
    // unseen v1 Report is explicitly unsupported: it creates no acceptance
    // Receipt, advances no Boot, allocates no revision and changes no
    // projection. It is not mixed-version ingestion, an automatic downgrade or
    // an old-backlog submission path (design 15.10.5).
    if cutover.v1_replay_only() && I::protocol_version() != PROTOCOL_VERSION_V2 {
        return Ok(ReportVerdict::Refused(ReportRefusal::NotReplayable));
    }
    // Reading the row inside the receipt transaction with the live predicate
    // means no later Inventory, retry, or restart can reconstruct a removed
    // Agent's Nodes.
    let Some(agent) = sqlx::query_as::<_, AgentRow>(
        "SELECT agent_epoch, active_boot_id, active_boot_status, last_report_sequence, last_received_at, last_inventory_revision, inventory_sha256 FROM agents WHERE agent_id = $1 AND deleted_at IS NULL",
    )
    .bind(agent_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(IngestFailure::of("read agent"))?
    else {
        return Ok(ReportVerdict::Refused(ReportRefusal::AgentRemoved));
    };
    if report.agent_epoch != agent.agent_epoch as u64 {
        return Ok(ReportRejection::plain(
            RejectionCode::StaleBoot,
            "Agent epoch is stale",
        ));
    }
    // A sequence is unique within one boot. This early check spares a doomed
    // Report its projection work; store_receipt is the barrier that holds
    // under concurrency.
    if sequence_taken {
        return Ok(ReportVerdict::Refused(ReportRefusal::SequenceTaken));
    }
    if let Some(verdict) = boot_fence(tx, agent_id, report, &agent).await? {
        return Ok(verdict);
    }

    let declared_revision = report.inventory.declared_revision();
    let inventory_hash = prepared.inventory_hash.clone();
    let inventory_unchanged = agent.inventory_sha256.as_deref() == Some(inventory_hash.as_str());
    // Frozen v1: the Agent declares its own monotonically increasing revision.
    if let Some(declared) = declared_revision {
        let accepted = agent.last_inventory_revision as u64;
        if declared < accepted {
            return Ok(ReportRejection::plain(
                RejectionCode::InventoryRevisionConflict,
                "Inventory revision is older than the accepted revision",
            ));
        }
        if declared == accepted && agent.inventory_sha256.is_some() && !inventory_unchanged {
            return Ok(ReportRejection::plain(
                RejectionCode::InventoryRevisionConflict,
                "Inventory content conflicts at the accepted revision",
            ));
        }
    }

    // Network admission is a whole-report verdict, so it is decided for every
    // Node before the report writes anything: a sequence gap or a completed
    // Transfer written ahead of it would be committed together with the
    // rejection receipt.
    let mut nodes = NodeAdmission::default();
    let inv_node_ids: Vec<String> = report
        .inventory
        .nodes()
        .iter()
        .map(|node| node.node_id.to_string())
        .collect();
    let mut all_node_ids_set: std::collections::BTreeSet<String> =
        inv_node_ids.iter().cloned().collect();
    for node in &report.nodes {
        all_node_ids_set.insert(node.node_id.to_string());
    }
    let all_node_ids: Vec<String> = all_node_ids_set.into_iter().collect();
    let mut purged_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut preloaded_owners: std::collections::HashMap<String, String> =
        std::collections::HashMap::with_capacity(all_node_ids.len());
    let mut preloaded_active_nodes: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(all_node_ids.len());
    let active_nodes_cached = if tx.backend_name() == "SQLite" && inventory_unchanged {
        let mut all_hit = true;
        for nid in &all_node_ids {
            match cache.get_relation(nid) {
                Some((cached_agent, cached_net)) if cached_agent == agent_id => {
                    if let Some(inv_node) = report
                        .inventory
                        .nodes()
                        .iter()
                        .find(|n| n.node_id.to_string() == *nid)
                        && cached_net != inv_node.network_key.as_str()
                    {
                        all_hit = false;
                        break;
                    }
                    preloaded_owners.insert(nid.clone(), cached_agent);
                    preloaded_active_nodes.insert(nid.clone());
                }
                _ => {
                    all_hit = false;
                    break;
                }
            }
        }
        if !all_hit {
            preloaded_owners.clear();
            preloaded_active_nodes.clear();
        }
        all_hit
    } else {
        false
    };
    if !active_nodes_cached {
        for chunk in all_node_ids.chunks(250) {
            let ph = crate::database::placeholder_list(chunk.len());
            let sql = crate::database::bind_placeholders_owned(
                tx,
                format!(
                    "SELECT node_id, agent_id, lifecycle, 0 AS is_deleted FROM nodes WHERE node_id IN ({ph}) \
                     UNION ALL \
                     SELECT node_id, '', '', 1 AS is_deleted FROM deleted_nodes WHERE node_id IN ({ph})"
                ),
            );
            let mut query = sqlx::query_as::<_, (String, String, String, i64)>(&sql);
            for nid in chunk {
                query = query.bind(nid);
            }
            for nid in chunk {
                query = query.bind(nid);
            }
            for (nid, owner, lifecycle, is_deleted) in query
                .fetch_all(&mut **tx)
                .await
                .map_err(IngestFailure::of("read node purge and owner"))?
            {
                if is_deleted != 0 {
                    purged_ids.insert(nid);
                } else {
                    if owner == agent_id && lifecycle == "active" {
                        preloaded_active_nodes.insert(nid.clone());
                    }
                    preloaded_owners.insert(nid, owner);
                }
            }
        }
    }
    let mut network_keys_to_check: std::collections::BTreeSet<&str> =
        std::collections::BTreeSet::new();
    for (node, node_id) in report.inventory.nodes().iter().zip(&inv_node_ids) {
        if purged_ids.contains(node_id.as_str()) {
            nodes.refuse_purged(node.node_id);
        } else {
            network_keys_to_check.insert(node.network_key.as_str());
        }
    }
    let mut registered_networks: std::collections::HashMap<
        String,
        crate::block_history::RegisteredNetworkIdentity,
    > = std::collections::HashMap::new();
    let mut newly_loaded_networks: Vec<(String, crate::block_history::RegisteredNetworkIdentity)> =
        Vec::new();
    if !network_keys_to_check.is_empty() {
        let mut missing_keys: Vec<&str> = Vec::new();
        for key in network_keys_to_check {
            if batch_ctx.enabled
                && let Some(cached) = batch_ctx.networks.get(key)
            {
                match cached {
                    Some(identity) => {
                        registered_networks.insert(key.to_owned(), identity.clone());
                    }
                    None => {
                        return Ok(ReportRejection::plain(
                            RejectionCode::NetworkKeyUnknown,
                            "Network key is not registered",
                        ));
                    }
                }
            } else if let Some(identity) = cache.get_network(key) {
                if batch_ctx.enabled {
                    batch_ctx
                        .networks
                        .insert(key.to_owned(), Some(identity.clone()));
                }
                registered_networks.insert(key.to_owned(), identity);
            } else {
                missing_keys.push(key);
            }
        }
        for chunk in missing_keys.chunks(500) {
            let ph = crate::database::placeholder_list(chunk.len());
            let sql = crate::database::bind_placeholders_owned(
                tx,
                format!(
                    "SELECT network_key, genesis_hash, chain_id, p2p_network_id, address_hrp FROM networks WHERE network_key IN ({ph})"
                ),
            );
            let mut query = sqlx::query_as::<_, (String, String, i64, i64, String)>(&sql);
            for key in chunk {
                query = query.bind(*key);
            }
            for (key, genesis_hash, chain_id, p2p_network_id, address_hrp) in query
                .fetch_all(&mut **tx)
                .await
                .map_err(IngestFailure::of("read network"))?
            {
                let identity = crate::block_history::RegisteredNetworkIdentity::new(
                    genesis_hash,
                    chain_id,
                    p2p_network_id,
                    address_hrp,
                );
                if batch_ctx.enabled {
                    batch_ctx
                        .networks
                        .insert(key.clone(), Some(identity.clone()));
                }
                newly_loaded_networks.push((key.clone(), identity.clone()));
                registered_networks.insert(key, identity);
            }
        }
        if missing_keys
            .iter()
            .any(|k| !registered_networks.contains_key(*k))
        {
            if batch_ctx.enabled {
                for k in &missing_keys {
                    if !registered_networks.contains_key(*k) {
                        batch_ctx.networks.insert((*k).to_owned(), None);
                    }
                }
            }
            return Ok(ReportRejection::plain(
                RejectionCode::NetworkKeyUnknown,
                "Network key is not registered",
            ));
        }
    }

    // v2 declares content only: the Server allocates the accepted revision inside
    // this authoritative transaction. Identical content keeps the accepted
    // revision; any content change (including A -> B -> A) advances it. The
    // comparison and allocation commit with the receipt, so concurrent reports
    // can never allocate the same revision twice.
    let inventory_revision = match declared_revision {
        Some(declared) => declared,
        None if inventory_unchanged => agent.last_inventory_revision.max(0) as u64,
        None => {
            // The column is a positive signed 64-bit integer, so the ceiling is
            // i64::MAX even though the arithmetic runs in u64. The checked add
            // plus the signed-range filter keep exhaustion an explicit refusal
            // instead of a cast that would wrap negative.
            let last = agent.last_inventory_revision.max(0) as u64;
            let Some(next) = last.checked_add(1).filter(|next| *next <= i64::MAX as u64) else {
                return Ok(ReportRejection::plain(
                    RejectionCode::InventoryRevisionConflict,
                    "Inventory revision range is exhausted",
                ));
            };
            next
        }
    };
    Ok(ReportVerdict::Admitted(Box::new(Admission {
        agent,
        declared_revision,
        inventory_hash,
        inventory_unchanged,
        inventory_revision,
        nodes,
        registered_networks,
        preloaded_owners,
        preloaded_active_nodes,
        newly_loaded_networks,
    })))
}

/// The Boot fences: a Report either continues the active Boot with a newer
/// sequence, or opens its successor through an exact drained-previous
/// transition after the active Boot closed.
async fn boot_fence<I: ReportInventory>(
    tx: &mut Transaction<'_, Any>,
    agent_id: &str,
    report: &AgentReport<I>,
    agent: &AgentRow,
) -> Result<Option<ReportVerdict>, IngestFailure> {
    let Some(active) = agent.active_boot_id.as_deref() else {
        return Ok(None);
    };
    if active == report.boot_id.to_string() {
        let stale = agent.active_boot_status == "closing"
            || agent.active_boot_status == "closed"
            || agent
                .last_report_sequence
                .is_some_and(|last| report.report_sequence <= last as u64);
        return Ok(stale.then(|| {
            ReportRejection::plain(
                RejectionCode::StaleReport,
                "Report sequence is not newer than the accepted report",
            )
        }));
    }
    if report.boot_transition != BootTransition::DrainedPrevious {
        // A failed read must not pass for "this boot was never seen": that
        // would turn the closed-boot refusal into a competing boot.
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM agent_boots WHERE agent_id=$1 AND agent_epoch=$2 AND boot_id=$3",
        )
        .bind(agent_id)
        .bind(report.agent_epoch as i64)
        .bind(report.boot_id.to_string())
        .fetch_optional(&mut **tx)
        .await
        .map_err(IngestFailure::of("read boot status"))?;
        if status.as_deref() == Some("closed") {
            return Ok(Some(ReportRejection::plain(
                RejectionCode::StaleBoot,
                "Report belongs to a closed boot; only exact replay is accepted",
            )));
        }
        return Ok(Some(ReportRejection::competing_boot(
            "Report belongs to a competing boot",
        )));
    }
    if report
        .previous_boot_id
        .map(|previous| previous.to_string())
        .as_deref()
        != Some(active)
    {
        return Ok(Some(ReportRejection::competing_boot(
            "Report belongs to a competing boot",
        )));
    }
    if agent.active_boot_status != "closed" {
        return Ok(Some(ReportRejection::competing_boot(
            "Previous boot has not completed its closing receipt",
        )));
    }
    Ok(None)
}
