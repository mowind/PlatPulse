//! Block Summary admission: every sample of a Report is judged once, in Report
//! order, and written the moment it is admitted, so the Receipt and the stored
//! history are the same decision.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use sqlx::{Any, Transaction};

use platpulse_core::block::{BlockSource, BlockSummary, SealSignerMatch};
use platpulse_core::gap::GapKind;
use platpulse_core::identity::NodeId;
use platpulse_core::{AgentReport, Rejection, RejectionCode, ReportInventory, Rfc3339};

use super::identity::{
    BlockIdentityRejection, IdentityObservation, MAX_WINDOW_HEIGHTS, RegisteredNetworkIdentity,
    insert_block_identity_batch, load_block_identity_batch, load_identity_window_stats_batch,
    nodes_needing_identity_trim, observe_block_identity_sample, prune_expired_block_identity,
    prune_expired_block_identity_batch, trim_block_identity_window,
};
use super::{
    CachedNodeBlockState, GapSettlement, PendingHeadState, TouchedRange, backfill_admitted,
    close_coverage_height, mark_covered_range, mark_covered_ranges_batch_with_cache,
    open_gaps_for_nodes_batch, open_gaps_overlapping, open_uncovered_gap,
    settle_touched_history_gaps,
};

/// Why the Server refused a sample, or every sample of a Node, outright.
///
/// The Receipt rejection and the reason of the History Gap the Server records
/// for a refused height are both read from this one value, so they cannot
/// disagree (ADR 0011 decision 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The Node ID carries the durable purge boundary (design §15.3).
    Purged,
    /// The Node belongs to another Agent.
    OwnershipMismatch,
    /// The sample's Block Identity Stamp contradicts the Registry tuple.
    IdentityMismatch(BlockIdentityRejection),
}

impl Refusal {
    fn code(&self) -> RejectionCode {
        match self {
            Self::Purged => RejectionCode::NodePurged,
            Self::OwnershipMismatch => RejectionCode::NodeOwnershipMismatch,
            Self::IdentityMismatch(_) => RejectionCode::NetworkIdentityMismatch,
        }
    }

    /// The operator-facing reason, already redacted.
    pub(crate) fn reason(&self) -> String {
        let reason = match self {
            Self::Purged => "Node was permanently purged by the Owner".to_owned(),
            Self::OwnershipMismatch => "Node belongs to another Agent".to_owned(),
            Self::IdentityMismatch(evidence) => evidence.reason(),
        };
        redacted(&reason)
    }

    /// The Receipt rejection for this refusal.
    pub(crate) fn rejection(&self) -> Rejection {
        let code = self.code();
        Rejection {
            code,
            retryable: code.is_retryable(),
            reason: self.reason(),
        }
    }

    /// A purge erased the Node's history, so the Server records no History
    /// Gap for it; every other refusal leaves the Server's own gap behind.
    fn records_gap(&self) -> bool {
        !matches!(self, Self::Purged)
    }
}

fn redacted(reason: &str) -> String {
    crate::redaction::redact_sensitive(reason)
}

fn rejection(code: RejectionCode, reason: &str) -> Rejection {
    Rejection {
        code,
        retryable: code.is_retryable(),
        reason: redacted(reason),
    }
}

/// The Report fence's verdict on each declared Node: a Node with no refusal is
/// admitted, and its samples are judged one by one.
#[derive(Debug, Default)]
pub(crate) struct NodeAdmission {
    refused: HashMap<NodeId, Refusal>,
}

impl NodeAdmission {
    pub(crate) fn refuse_purged(&mut self, node_id: NodeId) {
        self.refused.insert(node_id, Refusal::Purged);
    }

    pub(crate) fn refuse_ownership(&mut self, node_id: NodeId) {
        self.refused
            .entry(node_id)
            .or_insert(Refusal::OwnershipMismatch);
    }

    pub(crate) fn refusal(&self, node_id: NodeId) -> Option<&Refusal> {
        self.refused.get(&node_id)
    }

    pub(crate) fn admits(&self, node_id: NodeId) -> bool {
        !self.refused.contains_key(&node_id)
    }
}

/// What admission did with one Block Summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BlockOutcome {
    /// Written: the summary, its coverage, the high-water mark, the cumulative
    /// counters and the block tiers, plus the Observed Network Head for a live
    /// subscription sample.
    Accepted,
    /// The height is already recorded; nothing was written or counted again.
    AlreadyRecorded,
    Refused(Refusal),
    /// A plain resync replay at or below the historical high-water mark.
    ResyncReplay,
    /// A GapBackfill sample for a height that is not a recoverable hole.
    OutsideOpenGap,
    /// The block hash contradicts the identity evidence retained for the
    /// height. It is kept as a Chain Divergence Observation and never replaces
    /// the recorded summary.
    ChainDivergence,
}

impl BlockOutcome {
    /// The Receipt rejection, or `None` for a sample whose height is recorded.
    pub(crate) fn rejection(&self) -> Option<Rejection> {
        match self {
            Self::Accepted | Self::AlreadyRecorded => None,
            Self::Refused(refusal) => Some(refusal.rejection()),
            Self::ResyncReplay => Some(rejection(
                RejectionCode::ResyncReplay,
                "Normal resync replay at or below the historical high-water mark",
            )),
            Self::OutsideOpenGap => Some(rejection(
                RejectionCode::GapBackfillOutsideOpenGap,
                "GapBackfill sample is not a recoverable hole: the height is already covered, confirmed missing, Server-rejected, or below the Node's first covered height",
            )),
            Self::ChainDivergence => Some(rejection(
                RejectionCode::ChainDivergence,
                "Block hash diverges from retained Node identity evidence",
            )),
        }
    }
}

/// What admission did with one Agent-declared History Gap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GapOutcome {
    Accepted,
    Refused(Refusal),
}

impl GapOutcome {
    pub(crate) fn rejection(&self) -> Option<Rejection> {
        match self {
            Self::Accepted => None,
            Self::Refused(refusal) => Some(refusal.rejection()),
        }
    }
}

/// The result of admitting one Report's block history.
#[derive(Debug)]
pub(crate) struct BlockAdmission {
    /// One outcome per `report.block_summaries` entry, in the same order.
    pub(crate) samples: Vec<BlockOutcome>,
    /// One outcome per `report.history_gaps` entry, in the same order.
    pub(crate) gaps: Vec<GapOutcome>,
    /// A stamp contradicted the Registry: a security event for the Agent.
    pub(crate) identity_contradicted: bool,
    /// The History Gap settlement pass and how long it took, or `None` when
    /// the Report touched no gap.
    pub(crate) settlement: Option<(GapSettlement, std::time::Duration)>,
    pub(crate) block_state_updates: Vec<(String, CachedNodeBlockState)>,
    pub(crate) evict_block_states: Vec<String>,
    #[cfg(test)]
    pub(crate) identity_window_deletes: usize,
}

/// What admission keeps about one Node for the rest of the Report. Ingestion
/// holds the fence of every Node the Report names for the whole transaction,
/// on either Storage Backend, and retention never reads or writes the
/// high-water mark, so the value read once stays true as long as admission
/// advances it with every summary it writes. Coverage intervals are not kept:
/// compaction merges them in transactions of its own.
struct NodeHistory {
    registered: RegisteredNetworkIdentity,
    high_watermark: Option<i64>,
    identity_pruned: bool,
    identity_inserted: bool,
    latest_subscription_head: Option<(i64, String, String)>,
    added_blocks: i64,
    added_txs: i64,
    added_self_seals: i64,
    max_accepted_height: Option<i64>,
    accepted_heights: Vec<u64>,
}

impl NodeHistory {
    async fn flush_accepted_heights(
        &mut self,
        tx: &mut Transaction<'_, Any>,
        node_id: &str,
        received_at: &str,
        touched: &mut Vec<TouchedRange>,
    ) -> Result<(), sqlx::Error> {
        if self.accepted_heights.is_empty() {
            return Ok(());
        }
        let mut heights = std::mem::take(&mut self.accepted_heights);
        heights.sort_unstable();
        heights.dedup();
        let min_h = heights[0];
        let max_h = heights[heights.len() - 1];
        let open_gaps = open_gaps_overlapping(tx, node_id, min_h, max_h).await?;
        if !open_gaps.is_empty() {
            for height in &heights {
                let matching: Vec<i64> = open_gaps
                    .iter()
                    .filter(|(_, first, last)| *height >= *first && *height <= *last)
                    .map(|(id, _, _)| *id)
                    .collect();
                if !matching.is_empty() {
                    let live_gaps = if heights.len() > 1 {
                        open_gaps_overlapping(tx, node_id, *height, *height)
                            .await?
                            .into_iter()
                            .map(|(id, _, _)| id)
                            .collect()
                    } else {
                        matching
                    };
                    for coverage_id in live_gaps {
                        close_coverage_height(tx, coverage_id, *height, received_at).await?;
                    }
                    touched.push(TouchedRange {
                        node_id: node_id.to_owned(),
                        from_height: *height,
                        to_height: *height,
                    });
                }
            }
        }
        // Merge sorted heights into contiguous [start..=end] runs.
        let mut run_start = heights[0];
        let mut run_end = heights[0];
        for height in heights.into_iter().skip(1) {
            if height == run_end.saturating_add(1) {
                run_end = height;
            } else {
                mark_covered_range(tx, node_id, run_start, run_end, received_at).await?;
                run_start = height;
                run_end = height;
            }
        }
        mark_covered_range(tx, node_id, run_start, run_end, received_at).await?;
        Ok(())
    }

    async fn load<I: ReportInventory>(
        tx: &mut Transaction<'_, Any>,
        report: &AgentReport<I>,
        node_id: NodeId,
    ) -> Result<Self, sqlx::Error> {
        // Report validation guarantees every sample's Node is declared, and the
        // fence refuses a Report whose Network key is not registered, so both
        // rows exist for an admitted Node.
        let network_key = report
            .inventory
            .nodes()
            .iter()
            .find(|node| node.node_id == node_id)
            .map(|node| node.network_key.as_str())
            .ok_or(sqlx::Error::RowNotFound)?;
        let registered = RegisteredNetworkIdentity::load(tx, network_key).await?;
        let high_watermark = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT historical_high_watermark FROM block_history_state WHERE node_id=$1",
        )
        .bind(node_id.to_string())
        .fetch_optional(&mut **tx)
        .await?
        .flatten();
        Ok(Self {
            registered,
            high_watermark,
            identity_pruned: false,
            identity_inserted: false,
            latest_subscription_head: None,
            added_blocks: 0,
            added_txs: 0,
            added_self_seals: 0,
            max_accepted_height: None,
            accepted_heights: Vec::new(),
        })
    }
}

/// Admit the block history one Report carries.
///
/// Samples are judged in Report order and each admitted one is written before
/// the next is judged, so a later sample sees what an earlier one recorded.
/// When a Report contains only Subscription samples with distinct
/// `(node_id, height)` pairs, identity checks, summary inserts, coverage
/// merging, and trim checks are batched in a handful of round trips.
///
/// `received_at` is the Report's receipt instant; `history_at` places a
/// sample's Agent-clock observation instant on the Server clock (ADR 0014).
#[cfg(test)]
pub(crate) async fn admit<I: ReportInventory>(
    tx: &mut Transaction<'_, Any>,
    report: &AgentReport<I>,
    nodes: &NodeAdmission,
    received_at: &str,
    history_at: impl Fn(Rfc3339) -> Rfc3339,
) -> Result<BlockAdmission, sqlx::Error> {
    let empty_nets = HashMap::new();
    let empty_hwms = HashMap::new();
    let empty_blocks = HashMap::new();
    let empty_heads = HashMap::new();
    admit_with_preload(
        tx,
        report,
        nodes,
        received_at,
        &empty_nets,
        &empty_hwms,
        &empty_blocks,
        &empty_heads,
        history_at,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn admit_with_preload<I: ReportInventory>(
    tx: &mut Transaction<'_, Any>,
    report: &AgentReport<I>,
    nodes: &NodeAdmission,
    received_at: &str,
    preloaded_identities: &HashMap<String, RegisteredNetworkIdentity>,
    preloaded_hwms: &HashMap<String, Option<i64>>,
    cached_block_states: &HashMap<String, std::sync::Arc<CachedNodeBlockState>>,
    pending_head_states: &HashMap<String, PendingHeadState>,
    history_at: impl Fn(Rfc3339) -> Rfc3339,
) -> Result<BlockAdmission, sqlx::Error> {
    let mut histories: HashMap<NodeId, NodeHistory> = HashMap::new();
    let mut touched = Vec::new();
    let mut admitted_blocks: Vec<crate::block_aggregates::AcceptedBlockOwned> = Vec::new();
    let mut samples = Vec::with_capacity(report.block_summaries.len());
    let mut identity_contradicted = false;
    #[cfg(test)]
    let mut identity_window_deletes = 0usize;

    // Preload registered network identities and high-water marks once for all
    // non-purged Nodes referenced by this Report's block summaries, skipping
    // anything already provided by the caller's intra-transaction preload.
    if !report.block_summaries.is_empty() {
        let mut needed_nodes: Vec<NodeId> = Vec::new();
        let mut seen_nodes: std::collections::HashSet<NodeId> = std::collections::HashSet::new();
        let mut needed_nets: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        let mut node_net: HashMap<NodeId, &str> = HashMap::new();
        for sample in &report.block_summaries {
            if matches!(nodes.refusal(sample.node_id), Some(Refusal::Purged)) {
                continue;
            }
            if seen_nodes.insert(sample.node_id) {
                let network_key = report
                    .inventory
                    .nodes()
                    .iter()
                    .find(|node| node.node_id == sample.node_id)
                    .map(|node| node.network_key.as_str())
                    .ok_or(sqlx::Error::RowNotFound)?;
                needed_nodes.push(sample.node_id);
                needed_nets.insert(network_key);
                node_net.insert(sample.node_id, network_key);
            }
        }
        if !needed_nodes.is_empty() {
            let missing_net_keys: Vec<&str> = needed_nets
                .into_iter()
                .filter(|key| !preloaded_identities.contains_key(*key))
                .collect();
            let loaded_identities = if missing_net_keys.is_empty() {
                HashMap::new()
            } else {
                RegisteredNetworkIdentity::load_batch(tx, &missing_net_keys).await?
            };
            let node_id_strs: Vec<String> = needed_nodes.iter().map(ToString::to_string).collect();
            let missing_hwm_nids: Vec<&str> = node_id_strs
                .iter()
                .map(String::as_str)
                .filter(|nid| !preloaded_hwms.contains_key(*nid))
                .collect();
            let mut loaded_hwms: HashMap<String, Option<i64>> = HashMap::new();
            for chunk in missing_hwm_nids.chunks(500) {
                let ph = crate::database::placeholder_list(chunk.len());
                let sql = crate::database::bind_placeholders_owned(
                    tx,
                    format!(
                        "SELECT node_id, historical_high_watermark FROM block_history_state WHERE node_id IN ({ph})"
                    ),
                );
                let mut query = sqlx::query_as::<_, (String, Option<i64>)>(&sql);
                for nid in chunk {
                    query = query.bind(*nid);
                }
                for (nid, hwm) in query.fetch_all(&mut **tx).await? {
                    loaded_hwms.insert(nid, hwm);
                }
            }
            for (node_id, node_id_str) in needed_nodes.into_iter().zip(node_id_strs) {
                let net_key = node_net[&node_id];
                let registered = preloaded_identities
                    .get(net_key)
                    .or_else(|| loaded_identities.get(net_key))
                    .cloned()
                    .ok_or(sqlx::Error::RowNotFound)?;
                let high_watermark = preloaded_hwms
                    .get(&node_id_str)
                    .or_else(|| loaded_hwms.get(&node_id_str))
                    .copied()
                    .flatten();
                histories.insert(
                    node_id,
                    NodeHistory {
                        registered,
                        high_watermark,
                        identity_pruned: false,
                        identity_inserted: false,
                        latest_subscription_head: None,
                        added_blocks: 0,
                        added_txs: 0,
                        added_self_seals: 0,
                        max_accepted_height: None,
                        accepted_heights: Vec::new(),
                    },
                );
            }
        }
    }

    let mut fast_identity_stats: HashMap<String, (Option<String>, usize)> = HashMap::new();
    let mut fast_identity_inserted: HashMap<String, usize> = HashMap::new();
    let mut fast_identity_retention: Option<String> = None;
    let has_backfill = report
        .block_summaries
        .iter()
        .any(|sample| sample.source == BlockSource::GapBackfill);
    let strictly_increasing_per_node = if !has_backfill && !report.block_summaries.is_empty() {
        let mut last_height: HashMap<NodeId, u64> = HashMap::new();
        let mut ok = true;
        for sample in &report.block_summaries {
            if let Some(prev) = last_height.insert(sample.node_id, sample.block_number)
                && sample.block_number <= prev
            {
                ok = false;
                break;
            }
        }
        ok
    } else {
        false
    };

    if !has_backfill && strictly_increasing_per_node && !report.block_summaries.is_empty() {
        let mut candidate_indices: Vec<usize> = Vec::new();
        let mut candidate_node_ids: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut observed_times: Vec<Option<Rfc3339>> =
            Vec::with_capacity(report.block_summaries.len());
        for (idx, sample) in report.block_summaries.iter().enumerate() {
            let refusal = nodes.refusal(sample.node_id);
            if matches!(refusal, Some(Refusal::Purged)) {
                samples.push(BlockOutcome::Refused(Refusal::Purged));
                observed_times.push(None);
                continue;
            }
            let history = histories
                .get(&sample.node_id)
                .ok_or(sqlx::Error::RowNotFound)?;
            let contradiction = history.registered.contradiction(report, sample);
            identity_contradicted |= contradiction.is_some();
            match (refusal, contradiction) {
                (Some(refusal), _) => {
                    samples.push(BlockOutcome::Refused(refusal.clone()));
                    observed_times.push(None);
                }
                (None, Some(evidence)) => {
                    samples.push(BlockOutcome::Refused(Refusal::IdentityMismatch(evidence)));
                    observed_times.push(None);
                }
                (None, None) => {
                    let height = sample.block_number as i64;
                    if history.high_watermark.is_some_and(|mark| height <= mark) {
                        samples.push(BlockOutcome::ResyncReplay);
                        observed_times.push(None);
                    } else {
                        samples.push(BlockOutcome::AlreadyRecorded);
                        observed_times.push(Some(history_at(sample.observed_at)));
                        candidate_indices.push(idx);
                        candidate_node_ids.insert(sample.node_id.to_string());
                    }
                }
            }
        }
        let mut updated_identity_stats: HashMap<String, (Option<String>, usize)> = HashMap::new();
        let mut identity_inserted_counts: HashMap<String, usize> = HashMap::new();
        if !candidate_indices.is_empty() {
            let prune_nids: Vec<&str> = candidate_node_ids
                .iter()
                .filter(|nid| {
                    !cached_block_states
                        .get(*nid)
                        .and_then(|c| c.identity_min_retained_until.as_deref())
                        .is_some_and(|min_ru| min_ru >= received_at)
                })
                .map(String::as_str)
                .collect();
            if !prune_nids.is_empty() {
                prune_expired_block_identity_batch(tx, &prune_nids, received_at).await?;
                let loaded_stats = load_identity_window_stats_batch(tx, &prune_nids).await?;
                for &nid in &prune_nids {
                    let (min_ru, count) = loaded_stats.get(nid).cloned().unwrap_or((None, 0));
                    updated_identity_stats.insert(
                        nid.to_owned(),
                        (
                            Some(min_ru.unwrap_or_else(|| "9999-12-31T23:59:59Z".to_owned())),
                            count,
                        ),
                    );
                }
                #[cfg(test)]
                {
                    identity_window_deletes += 1;
                }
            }
            for nid in &candidate_node_ids {
                if let Ok(parsed) = nid.parse::<NodeId>()
                    && let Some(h) = histories.get_mut(&parsed)
                {
                    h.identity_pruned = true;
                }
            }

            let candidate_nids: Vec<String> = candidate_indices
                .iter()
                .map(|&idx| report.block_summaries[idx].node_id.to_string())
                .collect();
            let retention_until = crate::auth::parse_rfc3339(received_at)
                .and_then(|value| value.checked_add(time::Duration::days(180)))
                .map(crate::auth::format_rfc3339);

            let candidate_hashes: Vec<String> = candidate_indices
                .iter()
                .map(|&idx| report.block_summaries[idx].block_hash.to_string())
                .collect();
            let candidate_obs_strs: Vec<String> = candidate_indices
                .iter()
                .map(|&idx| {
                    observed_times[idx]
                        .map(|v| v.to_string())
                        .unwrap_or_default()
                })
                .collect();
            let insert_rows: Vec<(&str, i64, &str, Option<&str>, &str)> = candidate_indices
                .iter()
                .enumerate()
                .map(|(pos, &idx)| {
                    (
                        candidate_nids[pos].as_str(),
                        report.block_summaries[idx].block_number as i64,
                        candidate_hashes[pos].as_str(),
                        retention_until.as_deref(),
                        candidate_obs_strs[pos].as_str(),
                    )
                })
                .collect();
            let newly_inserted = insert_block_identity_batch(tx, &insert_rows).await?;

            let mut colliding_keys: Vec<(&str, i64)> = Vec::new();
            for (pos, &idx) in candidate_indices.iter().enumerate() {
                let height = report.block_summaries[idx].block_number as i64;
                if newly_inserted.contains(&(candidate_nids[pos].clone(), height)) {
                    let node_id = report.block_summaries[idx].node_id;
                    if let Some(h) = histories.get_mut(&node_id) {
                        h.identity_inserted = true;
                    }
                    *identity_inserted_counts
                        .entry(candidate_nids[pos].clone())
                        .or_insert(0) += 1;
                } else {
                    colliding_keys.push((candidate_nids[pos].as_str(), height));
                }
            }
            let existing_hashes = if colliding_keys.is_empty() {
                HashMap::new()
            } else {
                load_block_identity_batch(tx, &colliding_keys).await?
            };

            let mut summary_candidates: Vec<(usize, String, Rfc3339)> = Vec::new();
            for (pos, &idx) in candidate_indices.iter().enumerate() {
                let nid = &candidate_nids[pos];
                let sample = &report.block_summaries[idx];
                let observed_at = observed_times[idx].ok_or(sqlx::Error::RowNotFound)?;
                let height = sample.block_number as i64;
                if !newly_inserted.contains(&(nid.clone(), height)) {
                    let observed_hash = &candidate_hashes[pos];
                    let obs_str = &candidate_obs_strs[pos];
                    if let Some(retained_hash) = existing_hashes.get(&(nid.clone(), height)) {
                        if retained_hash != observed_hash {
                            sqlx::query("INSERT INTO chain_divergence_observations (node_id, height, retained_block_hash, observed_block_hash, observed_at, reason, retained_observed_at) SELECT $1, $2, block_hash, $3, $4, 'chain_divergence', observed_at FROM block_identity_window WHERE node_id=$5 AND height=$6 ON CONFLICT DO NOTHING")
                                .bind(nid)
                                .bind(height)
                                .bind(observed_hash)
                                .bind(obs_str)
                                .bind(nid)
                                .bind(height)
                                .execute(&mut **tx)
                                .await?;
                            samples[idx] = BlockOutcome::ChainDivergence;
                            continue;
                        }
                        sqlx::query("UPDATE block_identity_window SET observed_at=$1, retained_until=$2 WHERE node_id=$3 AND height=$4")
                            .bind(obs_str)
                            .bind(&retention_until)
                            .bind(nid)
                            .bind(height)
                            .execute(&mut **tx)
                            .await?;
                    }
                }
                summary_candidates.push((idx, nid.clone(), observed_at));
            }
            fast_identity_stats = updated_identity_stats;
            fast_identity_inserted = identity_inserted_counts;
            fast_identity_retention = retention_until;

            let mut inserted_keys: std::collections::HashSet<(String, i64)> =
                std::collections::HashSet::with_capacity(summary_candidates.len());
            for chunk in summary_candidates.chunks(30) {
                let values = crate::database::row_placeholders(26, chunk.len());
                let sql = crate::database::bind_placeholders_owned(
                    tx,
                    format!(
                        "INSERT INTO block_summaries (node_id, block_number, block_hash, parent_hash, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp, block_timestamp_ms, observed_at, transaction_count, block_interval_ms, source, coinbase, seal_signer_key_fingerprint, seal_signer_match, node_key_fingerprint, node_key_valid_from, node_key_valid_until, node_key_history_complete, seal_recovery_rule, seal_evidence, protocol_proposer_kind, protocol_proposer_identity, attribution_reason, accepted_at) VALUES {values} ON CONFLICT DO NOTHING RETURNING node_id, block_number"
                    ),
                );
                let mut query = sqlx::query_as::<_, (String, i64)>(&sql);
                for (idx, nid, observed_at) in chunk {
                    let sample = &report.block_summaries[*idx];
                    let proposer = match &sample.attribution.protocol_proposer {
                        platpulse_core::block::ProtocolProposer::Verified { identity } => {
                            ("verified", Some(identity.as_str()))
                        }
                        platpulse_core::block::ProtocolProposer::Unknown {} => ("unknown", None),
                    };
                    let signer = match sample.attribution.seal_signer_match {
                        SealSignerMatch::SignerSelf => "self",
                        SealSignerMatch::Other => "other",
                        SealSignerMatch::Unknown => "unknown",
                    };
                    query = query
                        .bind(nid.as_str())
                        .bind(sample.block_number as i64)
                        .bind(sample.block_hash.to_string())
                        .bind(sample.parent_hash.to_string())
                        .bind(sample.network_identity.genesis_hash.to_string())
                        .bind(sample.network_identity.chain_id as i64)
                        .bind(sample.network_identity.p2p_network_id as i64)
                        .bind(sample.network_identity.address_hrp.as_deref().unwrap_or(""))
                        .bind(sample.block_timestamp_ms as i64)
                        .bind(observed_at.to_string())
                        .bind(sample.transaction_count as i64)
                        .bind(sample.block_interval_ms.map(|v| v as i64))
                        .bind("subscription")
                        .bind(sample.attribution.coinbase.to_string())
                        .bind(
                            sample
                                .attribution
                                .seal_signer_key_fingerprint
                                .as_ref()
                                .map(ToString::to_string),
                        )
                        .bind(signer)
                        .bind(
                            sample
                                .attribution
                                .node_key
                                .as_ref()
                                .map(|key| key.fingerprint.to_string()),
                        )
                        .bind(
                            sample
                                .attribution
                                .node_key
                                .as_ref()
                                .and_then(|key| key.valid_from.map(|value| value.to_string())),
                        )
                        .bind(
                            sample
                                .attribution
                                .node_key
                                .as_ref()
                                .and_then(|key| key.valid_until.map(|value| value.to_string())),
                        )
                        .bind(
                            sample
                                .attribution
                                .node_key
                                .as_ref()
                                .is_some_and(|key| key.history_complete)
                                as i64,
                        )
                        .bind(sample.attribution.seal_recovery_rule.as_deref())
                        .bind(sample.attribution.seal_evidence.as_deref())
                        .bind(proposer.0)
                        .bind(proposer.1)
                        .bind(&sample.attribution.attribution_reason)
                        .bind(received_at);
                }
                for (nid, bn) in query.fetch_all(&mut **tx).await? {
                    inserted_keys.insert((nid, bn));
                }
            }

            for (idx, nid, observed_at) in summary_candidates {
                let sample = &report.block_summaries[idx];
                let height = sample.block_number as i64;
                if !inserted_keys.contains(&(nid.clone(), height)) {
                    samples[idx] = BlockOutcome::AlreadyRecorded;
                    continue;
                }
                samples[idx] = BlockOutcome::Accepted;
                let history = histories
                    .get_mut(&sample.node_id)
                    .ok_or(sqlx::Error::RowNotFound)?;
                history.accepted_heights.push(sample.block_number);
                let observed_at_str = observed_at.to_string();
                history.latest_subscription_head = Some((
                    height,
                    sample.block_hash.to_string(),
                    observed_at_str.clone(),
                ));
                history.added_blocks += 1;
                history.added_txs += sample.transaction_count as i64;
                history.added_self_seals +=
                    i64::from(sample.attribution.seal_signer_match == SealSignerMatch::SignerSelf);
                history.max_accepted_height = Some(
                    history
                        .max_accepted_height
                        .map_or(height, |mark| mark.max(height)),
                );
                history.high_watermark = Some(
                    history
                        .high_watermark
                        .map_or(height, |mark| mark.max(height)),
                );
                admitted_blocks.push(crate::block_aggregates::AcceptedBlockOwned {
                    node_id: nid,
                    block_number: height,
                    block_timestamp_ms: sample.block_timestamp_ms as i64,
                    observed_at: observed_at_str,
                    transaction_count: sample.transaction_count as i64,
                });
            }
        }
    } else {
        for sample in &report.block_summaries {
            let refusal = nodes.refusal(sample.node_id);
            if matches!(refusal, Some(Refusal::Purged)) {
                samples.push(BlockOutcome::Refused(Refusal::Purged));
                continue;
            }
            let history = match histories.entry(sample.node_id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    entry.insert(NodeHistory::load(tx, report, sample.node_id).await?)
                }
            };
            let contradiction = history.registered.contradiction(report, sample);
            identity_contradicted |= contradiction.is_some();
            let outcome = match (refusal, contradiction) {
                (Some(refusal), _) => BlockOutcome::Refused(refusal.clone()),
                (None, Some(evidence)) => {
                    BlockOutcome::Refused(Refusal::IdentityMismatch(evidence))
                }
                (None, None) => {
                    admit_sample(
                        tx,
                        sample,
                        history,
                        received_at,
                        history_at(sample.observed_at),
                        &mut touched,
                        &mut admitted_blocks,
                        #[cfg(test)]
                        &mut identity_window_deletes,
                    )
                    .await?
                }
            };
            samples.push(outcome);
        }
    }

    // Batch-flush accepted height coverage across all Nodes, plus
    // observed_network_heads, block_history_state, and block_aggregates.
    let mut head_rows: Vec<(String, i64, String, String)> = Vec::new();
    let mut state_rows: Vec<(String, i64, i64, i64, i64)> = Vec::new();
    let mut pending_coverage: Vec<(String, Vec<u64>)> = Vec::new();
    let mut global_min_h: Option<u64> = None;
    let mut global_max_h: Option<u64> = None;
    for (node_id, history) in &mut histories {
        let node_id_str = node_id.to_string();
        if !history.accepted_heights.is_empty() {
            let mut heights = std::mem::take(&mut history.accepted_heights);
            heights.sort_unstable();
            heights.dedup();
            let min_h = heights[0];
            let max_h = heights[heights.len() - 1];
            global_min_h = Some(global_min_h.map_or(min_h, |v| v.min(min_h)));
            global_max_h = Some(global_max_h.map_or(max_h, |v| v.max(max_h)));
            pending_coverage.push((node_id_str.clone(), heights));
        }
        if let Some((height, block_hash, observed_at)) = &history.latest_subscription_head {
            head_rows.push((
                node_id_str.clone(),
                *height,
                block_hash.clone(),
                observed_at.clone(),
            ));
        }
        if history.added_blocks > 0
            && let Some(max_height) = history.max_accepted_height
        {
            state_rows.push((
                node_id_str,
                max_height,
                history.added_blocks,
                history.added_txs,
                history.added_self_seals,
            ));
        }
    }
    let strictly_above_hwm_fast_path =
        !has_backfill && strictly_increasing_per_node && !report.block_summaries.is_empty();
    let mut updated_has_open_gaps: HashMap<String, bool> = HashMap::new();
    let mut updated_covered: HashMap<String, (i64, u64, u64)> = HashMap::new();
    if !pending_coverage.is_empty() {
        pending_coverage.sort_by(|a, b| a.0.cmp(&b.0));
        let gap_query_nids: Vec<&str> = pending_coverage
            .iter()
            .filter(|(nid, _)| {
                !(strictly_above_hwm_fast_path
                    && report.history_gaps.is_empty()
                    && cached_block_states.get(nid).and_then(|c| c.has_open_gaps) == Some(false))
            })
            .map(|(nid, _)| nid.as_str())
            .collect();
        let open_gaps_map = if gap_query_nids.is_empty() {
            HashMap::new()
        } else {
            let loaded = open_gaps_for_nodes_batch(tx, &gap_query_nids).await?;
            for &nid in &gap_query_nids {
                updated_has_open_gaps.insert(nid.to_owned(), loaded.contains_key(nid));
            }
            loaded
        };
        let mut ranges_to_mark: Vec<(&str, u64, u64)> = Vec::new();
        for (node_id_str, heights) in &pending_coverage {
            if let Some(open_gaps) = open_gaps_map.get(node_id_str.as_str()) {
                for height in heights {
                    let matching: Vec<i64> = open_gaps
                        .iter()
                        .filter(|(_, first, last)| *height >= *first && *height <= *last)
                        .map(|(id, _, _)| *id)
                        .collect();
                    if !matching.is_empty() {
                        let live_gaps = if heights.len() > 1 {
                            open_gaps_overlapping(tx, node_id_str, *height, *height)
                                .await?
                                .into_iter()
                                .map(|(id, _, _)| id)
                                .collect()
                        } else {
                            matching
                        };
                        for coverage_id in live_gaps {
                            close_coverage_height(tx, coverage_id, *height, received_at).await?;
                        }
                        touched.push(TouchedRange {
                            node_id: node_id_str.clone(),
                            from_height: *height,
                            to_height: *height,
                        });
                    }
                }
            }
            let mut run_start = heights[0];
            let mut run_end = heights[0];
            for &height in heights.iter().skip(1) {
                if height == run_end.saturating_add(1) {
                    run_end = height;
                } else {
                    ranges_to_mark.push((node_id_str.as_str(), run_start, run_end));
                    run_start = height;
                    run_end = height;
                }
            }
            ranges_to_mark.push((node_id_str.as_str(), run_start, run_end));
        }
        let cached_cov_map: HashMap<&str, (i64, u64, u64)> = cached_block_states
            .iter()
            .filter_map(|(nid, st)| st.latest_covered.map(|cov| (nid.as_str(), cov)))
            .collect();
        updated_covered =
            mark_covered_ranges_batch_with_cache(tx, &ranges_to_mark, &cached_cov_map, received_at)
                .await?;
    }
    head_rows.sort_by(|a, b| a.0.cmp(&b.0));
    for chunk in head_rows.chunks(100) {
        let values = std::iter::repeat_n("(?,?,?,?,'unknown','[\"subscription\"]')", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "INSERT INTO observed_network_heads (node_id, block_number, block_hash, observed_at, confidence, eligible_sources) VALUES {values} ON CONFLICT(node_id) DO UPDATE SET block_number=excluded.block_number, block_hash=excluded.block_hash, observed_at=excluded.observed_at, confidence=excluded.confidence, eligible_sources=excluded.eligible_sources"
            ),
        );
        let mut query = sqlx::query(&sql);
        for (node_id, height, block_hash, observed_at) in chunk {
            query = query
                .bind(node_id)
                .bind(*height)
                .bind(block_hash)
                .bind(observed_at);
        }
        query.execute(&mut **tx).await?;
    }
    let mut state_by_node: HashMap<String, (Option<i64>, i64, i64, i64)> = state_rows
        .into_iter()
        .map(|(nid, max_h, b, t, s)| (nid, (Some(max_h), b, t, s)))
        .collect();
    let mut all_state_nids: std::collections::BTreeSet<String> =
        state_by_node.keys().cloned().collect();
    all_state_nids.extend(pending_head_states.keys().cloned());
    let ordered_state_nids: Vec<String> = all_state_nids.into_iter().collect();
    for chunk in ordered_state_nids.chunks(60) {
        let values = crate::database::row_placeholders(12, chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "INSERT INTO block_history_state (node_id, current_head, historical_high_watermark, cumulative_block_count, cumulative_transaction_count, cumulative_self_seal_count, resync_state, resync_started_at, resync_last_progress_at, last_accepted_summary_at, updated_at, observation_at) \
                 VALUES {values} \
                 ON CONFLICT(node_id) DO UPDATE SET \
                 current_head=COALESCE(excluded.current_head, block_history_state.current_head), \
                 historical_high_watermark=CASE WHEN excluded.historical_high_watermark IS NULL THEN block_history_state.historical_high_watermark WHEN block_history_state.historical_high_watermark IS NULL OR excluded.historical_high_watermark > block_history_state.historical_high_watermark THEN excluded.historical_high_watermark ELSE block_history_state.historical_high_watermark END, \
                 cumulative_block_count=block_history_state.cumulative_block_count + excluded.cumulative_block_count, \
                 cumulative_transaction_count=block_history_state.cumulative_transaction_count + excluded.cumulative_transaction_count, \
                 cumulative_self_seal_count=block_history_state.cumulative_self_seal_count + excluded.cumulative_self_seal_count, \
                 resync_state=CASE WHEN excluded.current_head IS NULL THEN block_history_state.resync_state ELSE excluded.resync_state END, \
                 resync_started_at=CASE WHEN excluded.current_head IS NULL THEN block_history_state.resync_started_at ELSE excluded.resync_started_at END, \
                 resync_last_progress_at=COALESCE(excluded.resync_last_progress_at, block_history_state.resync_last_progress_at), \
                 last_accepted_summary_at=COALESCE(excluded.last_accepted_summary_at, block_history_state.last_accepted_summary_at), \
                 updated_at=excluded.updated_at, \
                 observation_at=COALESCE(excluded.observation_at, block_history_state.observation_at)"
            ),
        );
        let mut query = sqlx::query(&sql);
        for nid in chunk {
            let head = pending_head_states.get(nid);
            let counters = state_by_node.remove(nid);
            let (max_h, added_b, added_t, added_s, last_summary_at) = match counters {
                Some((Some(mh), b, t, s)) => (mh, b, t, s, Some(received_at)),
                _ => (0, 0, 0, 0, None),
            };
            query = query
                .bind(nid)
                .bind(head.map(|h| h.current_head))
                .bind(max_h)
                .bind(added_b)
                .bind(added_t)
                .bind(added_s)
                .bind(head.map_or("normal", |h| h.resync_state.as_str()))
                .bind(head.and_then(|h| h.resync_started_at.as_deref()))
                .bind(head.map(|h| h.resync_last_progress_at.as_str()))
                .bind(last_summary_at)
                .bind(received_at)
                .bind(head.map(|h| h.observation_at.as_str()));
        }
        query.execute(&mut **tx).await?;
    }
    let cached_last_accepted: HashMap<String, (i64, i64, String)> = cached_block_states
        .iter()
        .filter_map(|(nid, st)| {
            st.last_accepted_block
                .as_ref()
                .map(|b| (nid.clone(), b.clone()))
        })
        .collect();
    let cached_agg_buckets: HashMap<String, crate::block_aggregates::BlockAggBucketMap> =
        cached_block_states
            .iter()
            .map(|(nid, st)| (nid.clone(), st.latest_agg_buckets.clone()))
            .collect();
    let agg_cache_out = crate::block_aggregates::record_accepted_blocks_batch_with_cache(
        tx,
        &admitted_blocks,
        received_at,
        strictly_above_hwm_fast_path,
        &cached_last_accepted,
        &cached_agg_buckets,
    )
    .await?;

    let mut trimmed_nodes: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut updated_id_cache: HashMap<String, (Option<String>, Option<usize>)> = HashMap::new();
    let mut nodes_to_trim: Vec<String> = histories
        .iter()
        .filter(|(_, history)| history.identity_inserted)
        .map(|(node_id, _)| node_id.to_string())
        .collect();
    if !nodes_to_trim.is_empty() {
        nodes_to_trim.sort();
        let mut need_db_trim_check: Vec<&str> = Vec::new();
        for nid in &nodes_to_trim {
            let base_count = fast_identity_stats.get(nid).map(|(_, c)| *c).or_else(|| {
                cached_block_states
                    .get(nid)
                    .and_then(|s| s.identity_window_count)
            });
            let added = fast_identity_inserted.get(nid).copied().unwrap_or(0);
            if strictly_above_hwm_fast_path
                && let Some(prev_count) = base_count
                && (prev_count + added) as i64 <= MAX_WINDOW_HEIGHTS
            {
                let prev_min = fast_identity_stats
                    .get(nid)
                    .and_then(|(m, _)| m.as_deref())
                    .or_else(|| {
                        cached_block_states
                            .get(nid)
                            .and_then(|s| s.identity_min_retained_until.as_deref())
                    });
                let next_min = match (prev_min, fast_identity_retention.as_deref()) {
                    (Some(a), Some(b)) => Some(a.min(b).to_owned()),
                    (Some(a), None) => Some(a.to_owned()),
                    (None, Some(b)) => Some(b.to_owned()),
                    (None, None) => None,
                };
                updated_id_cache.insert(nid.clone(), (next_min, Some(prev_count + added)));
            } else {
                need_db_trim_check.push(nid.as_str());
            }
        }
        if !need_db_trim_check.is_empty() {
            for node_id in nodes_needing_identity_trim(tx, &need_db_trim_check).await? {
                if trim_block_identity_window(tx, &node_id).await? {
                    trimmed_nodes.insert(node_id);
                    #[cfg(test)]
                    {
                        identity_window_deletes += 1;
                    }
                }
            }
        }
    }

    for (sample, outcome) in report.block_summaries.iter().zip(&samples) {
        let BlockOutcome::Refused(refusal) = outcome else {
            continue;
        };
        if !refusal.records_gap() {
            continue;
        }
        // The Server records the History Gap for a refused sample itself, so
        // the reason operators read is the Server's own diagnosis of what it
        // refused and why, not an Agent claim about itself.
        //
        // The row is upserted rather than ignored so the Server's text wins
        // even when the Agent recorded the same (node, from, to, kind) triple
        // first: the unique gap index folds the Agent's row into this one, and
        // authored_by is what lets the Admin surface present only the rows the
        // Server wrote as its own live refusal (AGENTS.md: the Server is the
        // trust boundary and never presents Agent input as its own evidence).
        sqlx::query("INSERT INTO block_history_gaps (node_id, from_height, to_height, kind, reason, created_at, authored_by) VALUES ($1, $2, $3, 'server_rejected', $4, $5, 'server') ON CONFLICT(node_id, from_height, to_height, kind) DO UPDATE SET reason=excluded.reason, created_at=excluded.created_at, authored_by=excluded.authored_by")
            .bind(sample.node_id.to_string())
            .bind(sample.block_number as i64)
            .bind(sample.block_number as i64)
            .bind(refusal.reason())
            .bind(received_at)
            .execute(&mut **tx)
            .await?;
    }

    let mut gaps = Vec::with_capacity(report.history_gaps.len());
    for gap in &report.history_gaps {
        if let Some(refusal) = nodes.refusal(gap.node_id) {
            gaps.push(GapOutcome::Refused(refusal.clone()));
            continue;
        }
        let kind = match gap.kind {
            GapKind::UnrecoverableBackfill => "unrecoverable_backfill",
            GapKind::SpoolOverflow => "spool_overflow",
            GapKind::ServerRejected => "server_rejected",
        };
        let node_id = gap.node_id.to_string();
        // An Agent-declared gap is Agent evidence: it is stored with its
        // author so the Server never presents it as its own refusal, and it
        // never overwrites the Server's own text for the same triple.
        sqlx::query("INSERT INTO block_history_gaps (node_id, from_height, to_height, kind, reason, created_at, authored_by) VALUES ($1, $2, $3, $4, $5, $6, 'agent') ON CONFLICT DO NOTHING")
            .bind(&node_id)
            .bind(gap.from_height as i64)
            .bind(gap.to_height as i64)
            .bind(kind)
            .bind(redacted(&gap.reason))
            .bind(gap.recorded_at.to_string())
            .execute(&mut **tx)
            .await?;
        if gap.kind == GapKind::UnrecoverableBackfill {
            open_uncovered_gap(tx, &node_id, gap.from_height, gap.to_height, received_at).await?;
            // A gap declared over heights already covered can settle at once.
            touched.push(TouchedRange {
                node_id,
                from_height: gap.from_height,
                to_height: gap.to_height,
            });
        }
        gaps.push(GapOutcome::Accepted);
    }

    // A backfill in this Report, or a gap it declared over heights already
    // covered, can settle a History Gap: resolve it in the same transaction so
    // resolved_at always agrees with the coverage it is derived from. Only the
    // gaps around the heights this Report closed and the ranges it declared
    // can have settled, so a live tip Report examines no gap at all.
    let settlement = if touched.is_empty() {
        None
    } else {
        let started = std::time::Instant::now();
        let settlement = settle_touched_history_gaps(tx, &touched, received_at).await?;
        Some((settlement, started.elapsed()))
    };

    let mut gap_opened_nodes: std::collections::HashSet<String> = std::collections::HashSet::new();
    for gap in &report.history_gaps {
        if gap.kind == GapKind::UnrecoverableBackfill && nodes.refusal(gap.node_id).is_none() {
            gap_opened_nodes.insert(gap.node_id.to_string());
        }
    }
    let mut touched_cache_nodes: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    touched_cache_nodes.extend(updated_has_open_gaps.keys().cloned());
    touched_cache_nodes.extend(updated_covered.keys().cloned());
    touched_cache_nodes.extend(agg_cache_out.last_accepted.keys().cloned());
    touched_cache_nodes.extend(agg_cache_out.updated_buckets.keys().cloned());
    touched_cache_nodes.extend(updated_id_cache.keys().cloned());
    touched_cache_nodes.extend(trimmed_nodes.iter().cloned());
    let mut block_state_updates: Vec<(String, CachedNodeBlockState)> = Vec::new();
    let mut evict_block_states: Vec<String> = Vec::new();
    for nid in &gap_opened_nodes {
        evict_block_states.push(nid.clone());
    }
    for nid in touched_cache_nodes {
        if gap_opened_nodes.contains(&nid) {
            continue;
        }
        let mut next = cached_block_states
            .get(&nid)
            .map(|arc| (**arc).clone())
            .unwrap_or_default();
        if let Some(&has_gaps) = updated_has_open_gaps.get(&nid) {
            next.has_open_gaps = Some(has_gaps);
        }
        if let Some(&cov) = updated_covered.get(&nid) {
            next.latest_covered = Some(cov);
        }
        if let Some(last) = agg_cache_out.last_accepted.get(&nid) {
            if next
                .last_accepted_block
                .as_ref()
                .is_none_or(|prev| last.0 > prev.0)
            {
                next.last_accepted_block = Some(last.clone());
            }
        }
        if let Some(buckets) = agg_cache_out.updated_buckets.get(&nid) {
            for (k, v) in buckets {
                next.latest_agg_buckets.insert(k.clone(), v.clone());
            }
            // Keep at most the 2 newest buckets per grain (4 entries total).
            if next.latest_agg_buckets.len() > 4 {
                let mut by_grain: HashMap<
                    i64,
                    Vec<(String, crate::block_aggregates::BlockAggBucketSummary)>,
                > = HashMap::new();
                for ((grain, start), val) in next.latest_agg_buckets.drain() {
                    by_grain.entry(grain).or_default().push((start, val));
                }
                for (grain, mut list) in by_grain {
                    list.sort_by(|a, b| b.0.cmp(&a.0));
                    for (start, val) in list.into_iter().take(2) {
                        next.latest_agg_buckets.insert((grain, start), val);
                    }
                }
            }
        }
        if trimmed_nodes.contains(&nid) {
            next.identity_min_retained_until = None;
            next.identity_window_count = None;
        } else if let Some((min_ru, count)) = updated_id_cache.get(&nid) {
            next.identity_min_retained_until = min_ru.clone();
            next.identity_window_count = *count;
        }
        block_state_updates.push((nid, next));
    }

    Ok(BlockAdmission {
        samples,
        gaps,
        identity_contradicted,
        settlement,
        block_state_updates,
        evict_block_states,
        #[cfg(test)]
        identity_window_deletes,
    })
}

/// Judge one sample of an admitted Node and, when it is admitted, write it.
#[cfg_attr(test, allow(clippy::too_many_arguments))]
async fn admit_sample(
    tx: &mut Transaction<'_, Any>,
    sample: &BlockSummary,
    history: &mut NodeHistory,
    received_at: &str,
    observed_at: Rfc3339,
    touched: &mut Vec<TouchedRange>,
    admitted_blocks: &mut Vec<crate::block_aggregates::AcceptedBlockOwned>,
    #[cfg(test)] identity_window_deletes: &mut usize,
) -> Result<BlockOutcome, sqlx::Error> {
    let node_id = sample.node_id.to_string();
    let height = sample.block_number as i64;
    match sample.source {
        BlockSource::GapBackfill => {
            history
                .flush_accepted_heights(tx, &node_id, received_at, touched)
                .await?;
            if !backfill_admitted(tx, &node_id, sample.block_number).await? {
                return Ok(BlockOutcome::OutsideOpenGap);
            }
        }
        BlockSource::Subscription => {
            if history.high_watermark.is_some_and(|mark| height <= mark) {
                return Ok(BlockOutcome::ResyncReplay);
            }
        }
    }
    if !history.identity_pruned {
        prune_expired_block_identity(tx, &node_id, received_at).await?;
        history.identity_pruned = true;
        #[cfg(test)]
        {
            *identity_window_deletes += 1;
        }
    }
    match observe_block_identity_sample(tx, sample, observed_at, received_at).await? {
        IdentityObservation::Diverged => return Ok(BlockOutcome::ChainDivergence),
        IdentityObservation::Inserted => history.identity_inserted = true,
        IdentityObservation::Refreshed => {}
    }
    if !insert_summary(tx, sample, observed_at, received_at).await? {
        return Ok(BlockOutcome::AlreadyRecorded);
    }
    history.accepted_heights.push(sample.block_number);

    // Only the live subscription reports the head; a backfilled hole lies
    // below it and must never move the observed network head backwards.
    let observed_at_str = observed_at.to_string();
    if sample.source == BlockSource::Subscription {
        history.latest_subscription_head = Some((
            height,
            sample.block_hash.to_string(),
            observed_at_str.clone(),
        ));
    }
    history.added_blocks += 1;
    history.added_txs += sample.transaction_count as i64;
    history.added_self_seals +=
        i64::from(sample.attribution.seal_signer_match == SealSignerMatch::SignerSelf);
    history.max_accepted_height = Some(
        history
            .max_accepted_height
            .map_or(height, |mark| mark.max(height)),
    );
    history.high_watermark = Some(
        history
            .high_watermark
            .map_or(height, |mark| mark.max(height)),
    );
    admitted_blocks.push(crate::block_aggregates::AcceptedBlockOwned {
        node_id,
        block_number: height,
        block_timestamp_ms: sample.block_timestamp_ms as i64,
        observed_at: observed_at_str,
        transaction_count: sample.transaction_count as i64,
    });
    Ok(BlockOutcome::Accepted)
}

/// Insert the Block Summary row; `false` when the height is already recorded.
async fn insert_summary(
    tx: &mut Transaction<'_, Any>,
    sample: &BlockSummary,
    observed_at: Rfc3339,
    received_at: &str,
) -> Result<bool, sqlx::Error> {
    let proposer = match &sample.attribution.protocol_proposer {
        platpulse_core::block::ProtocolProposer::Verified { identity } => {
            ("verified", Some(identity.as_str()))
        }
        platpulse_core::block::ProtocolProposer::Unknown {} => ("unknown", None),
    };
    let signer = match sample.attribution.seal_signer_match {
        SealSignerMatch::SignerSelf => "self",
        SealSignerMatch::Other => "other",
        SealSignerMatch::Unknown => "unknown",
    };
    let inserted = sqlx::query("INSERT INTO block_summaries (node_id, block_number, block_hash, parent_hash, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp, block_timestamp_ms, observed_at, transaction_count, block_interval_ms, source, coinbase, seal_signer_key_fingerprint, seal_signer_match, node_key_fingerprint, node_key_valid_from, node_key_valid_until, node_key_history_complete, seal_recovery_rule, seal_evidence, protocol_proposer_kind, protocol_proposer_identity, attribution_reason, accepted_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26) ON CONFLICT DO NOTHING")
        .bind(sample.node_id.to_string()).bind(sample.block_number as i64).bind(sample.block_hash.to_string()).bind(sample.parent_hash.to_string())
        .bind(sample.network_identity.genesis_hash.to_string()).bind(sample.network_identity.chain_id as i64).bind(sample.network_identity.p2p_network_id as i64).bind(sample.network_identity.address_hrp.as_deref().unwrap_or(""))
        .bind(sample.block_timestamp_ms as i64).bind(observed_at.to_string()).bind(sample.transaction_count as i64).bind(sample.block_interval_ms.map(|v| v as i64)).bind(match sample.source { BlockSource::Subscription => "subscription", BlockSource::GapBackfill => "gap_backfill" })
        .bind(sample.attribution.coinbase.to_string()).bind(sample.attribution.seal_signer_key_fingerprint.as_ref().map(ToString::to_string)).bind(signer).bind(sample.attribution.node_key.as_ref().map(|key| key.fingerprint.to_string())).bind(sample.attribution.node_key.as_ref().and_then(|key| key.valid_from.map(|value| value.to_string()))).bind(sample.attribution.node_key.as_ref().and_then(|key| key.valid_until.map(|value| value.to_string()))).bind(sample.attribution.node_key.as_ref().is_some_and(|key| key.history_complete) as i64).bind(sample.attribution.seal_recovery_rule.as_deref()).bind(sample.attribution.seal_evidence.as_deref()).bind(proposer.0).bind(proposer.1).bind(&sample.attribution.attribution_reason).bind(received_at)
        .execute(&mut **tx).await?;
    Ok(inserted.rows_affected() == 1)
}
