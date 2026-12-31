//! Leader-follower durable group commit for SQLite Report Ingestion.
//!
//! Each HTTP request completes validation, hashing, and per-Agent/per-Node
//! fencing concurrently on Tokio workers before entering the queue. One leader
//! drains up to [`MAX_GROUP_SIZE`] queued Reports into a single
//! `BEGIN IMMEDIATE` transaction (wrapping each Report in a `SAVEPOINT` when
//! multiple Reports share the batch so a refusal or failure rolls back only
//! that Report), commits once under `PRAGMA synchronous = FULL`, and replies
//! to every waiting handler only after the durable commit returns `Ok(())`.
//!
//! No background task is spawned; when idle, a single arriving Report pays
//! zero batching delay and zero `SAVEPOINT` overhead.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

use axum::http::StatusCode;
use axum::response::Response;
use sqlx::{Any, Transaction};
use tokio::sync::oneshot;

use crate::cutover::InventoryCutover;
use crate::enrollment::AgentAuthInfo;
use crate::http::realtime::{AdminResource, PublicResource};
use crate::http::{AppState, RequestId};
use platpulse_core::{AgentReport, InventoryDeclaration, Sha256Hex};

use super::{
    PendingIngestionCacheUpdate, error, execute_report_in_tx, record_security_event,
    storage_failure,
};

const MAX_GROUP_SIZE: usize = 32;

/// Realtime invalidations accumulated by one committed Report.
#[derive(Debug, Default)]
pub(super) struct PostCommitEvents {
    pub(super) admin_node: bool,
    pub(super) public_node_all: bool,
    pub(super) public_node_ids: Vec<String>,
    pub(super) public_network_keys: Vec<String>,
    pub(super) peer_component_present: bool,
    pub(super) alert_changes: bool,
    pub(super) rejected_agent_id: Option<String>,
}

impl PostCommitEvents {
    pub(super) fn publish_single(self, state: &AppState) {
        publish_coalesced(state, std::iter::once(self));
    }
}

fn publish_coalesced(state: &AppState, events: impl IntoIterator<Item = PostCommitEvents>) {
    let mut admin_node = false;
    let mut public_node_all = false;
    let mut peer_component_present = false;
    let mut alert_changes = false;
    let mut public_node_ids: HashSet<String> = HashSet::new();
    let mut public_network_keys: HashSet<String> = HashSet::new();
    let mut rejected_agent_ids: HashSet<String> = HashSet::new();

    for ev in events {
        admin_node |= ev.admin_node;
        public_node_all |= ev.public_node_all;
        peer_component_present |= ev.peer_component_present;
        alert_changes |= ev.alert_changes;
        public_node_ids.extend(ev.public_node_ids);
        public_network_keys.extend(ev.public_network_keys);
        if let Some(agent_id) = ev.rejected_agent_id {
            rejected_agent_ids.insert(agent_id);
        }
    }

    if admin_node {
        state
            .admin_realtime()
            .publish(AdminResource::Node, None::<String>);
    }
    if public_node_all {
        state
            .public_realtime()
            .publish(PublicResource::Node, None::<String>);
    } else {
        for node_id in public_node_ids {
            state
                .public_realtime()
                .publish(PublicResource::Node, Some(node_id));
        }
    }
    for network_key in public_network_keys {
        state
            .public_realtime()
            .publish(PublicResource::Network, Some(network_key));
    }
    if peer_component_present {
        state.notify_geo_backfill();
        state
            .admin_realtime()
            .publish(AdminResource::Peer, None::<String>);
        state
            .admin_realtime()
            .publish(AdminResource::Geo, None::<String>);
    }
    if alert_changes {
        state
            .admin_realtime()
            .publish(AdminResource::Alerts, None::<String>);
    }
    for agent_id in rejected_agent_ids {
        state
            .admin_realtime()
            .publish(AdminResource::Agent, Some(agent_id));
    }
}

/// Transaction-scoped cache of read-mostly metadata shared across multiple
/// Reports inside a single SQLite group-commit `BEGIN IMMEDIATE` transaction.
#[derive(Default)]
pub(super) struct BatchTxContext {
    pub(super) enabled: bool,
    pub(super) retention_days: Option<(i64, i64)>,
    pub(super) networks:
        std::collections::HashMap<String, Option<crate::block_history::RegisteredNetworkIdentity>>,
    pub(super) alert_rules: Option<std::sync::Arc<super::CachedAlertRules>>,
    pub(super) alert_overrides: Option<std::sync::Arc<crate::alerts::CachedAlertOverrides>>,
    pub(super) network_heads:
        std::collections::HashMap<String, std::sync::Arc<super::CachedNetworkHeads>>,
}

impl BatchTxContext {
    pub(super) fn disabled() -> Self {
        Self::default()
    }
}

/// Outcome of running one Report inside a transaction or savepoint.
pub(super) enum ReportTxOutcome {
    /// Nothing should persist for this Report (replay, refusal, owner change,
    /// or storage failure).
    RollbackAndRespond(Response),
    /// A conflicting Boot sequence was detected: roll back any partial writes
    /// for this Report, then record one security event on the outer transaction.
    SequenceTaken {
        response: Response,
        agent_id: String,
    },
    /// Commit this Report's writes (accepted receipt or durable rejection receipt),
    /// apply `cache_update`, and publish `events` only after the outer commit succeeds.
    CommitAndRespond {
        response: Response,
        events: PostCommitEvents,
        cache_update: Box<PendingIngestionCacheUpdate>,
    },
}

pub(super) enum PendingReportPayload {
    V1(Box<AgentReport>),
    V2(Box<AgentReport<InventoryDeclaration>>),
}

pub(super) struct PendingReportInput {
    pub(super) auth: AgentAuthInfo,
    pub(super) request_id: RequestId,
    pub(super) hash: Sha256Hex,
    pub(super) cutover: InventoryCutover,
    pub(super) payload: PendingReportPayload,
    pub(super) prepared: std::sync::Arc<super::PreparedReportMeta>,
}

struct PendingReport {
    input: PendingReportInput,
    reply_tx: oneshot::Sender<Response>,
}

/// Process-local SQLite leader-follower group commit coordinator.
#[derive(Default)]
pub(crate) struct SqliteGroupCommit {
    pending: Mutex<VecDeque<PendingReport>>,
    leader_lock: tokio::sync::Mutex<()>,
    #[cfg(test)]
    group_commits: AtomicU64,
    #[cfg(test)]
    grouped_reports: AtomicU64,
}

impl SqliteGroupCommit {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn group_commits(&self) -> u64 {
        self.group_commits.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn grouped_reports(&self) -> u64 {
        self.grouped_reports.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn reset_stats(&self) {
        self.group_commits.store(0, Ordering::Release);
        self.grouped_reports.store(0, Ordering::Release);
    }

    pub(super) async fn submit(&self, state: &AppState, input: PendingReportInput) -> Response {
        let request_id = input.request_id.clone();
        let (reply_tx, mut reply_rx) = oneshot::channel();
        {
            let mut queue = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.push_back(PendingReport { input, reply_tx });
        }

        tokio::select! {
            res = &mut reply_rx => {
                res.unwrap_or_else(|_| unavailable_response(&request_id.0))
            }
            _guard = self.leader_lock.lock() => {
                if let Ok(response) = reply_rx.try_recv() {
                    return response;
                }
                let batch = self.drain_batch();
                if !batch.is_empty() {
                    self.run_batch(state, batch).await;
                }
                reply_rx.await.unwrap_or_else(|_| unavailable_response(&request_id.0))
            }
        }
    }

    fn drain_batch(&self) -> Vec<PendingReport> {
        let mut queue = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count = queue.len().min(MAX_GROUP_SIZE);
        queue.drain(..count).collect()
    }

    async fn run_batch(&self, state: &AppState, batch: Vec<PendingReport>) {
        let _sweep_off = crate::retention::hold_sweep_off().await;
        let mut tx = match crate::database::begin(state.db().pool()).await {
            Ok(tx) => tx,
            Err(db_error) => {
                for item in batch {
                    let resp = storage_failure(
                        state,
                        &item.input.request_id.0,
                        "begin report transaction",
                        &db_error,
                    );
                    let _ = item.reply_tx.send(resp);
                }
                return;
            }
        };
        let Some(_ingestion) = state.ingestion_guard() else {
            let _ = tx.rollback().await;
            for item in batch {
                let resp = error(
                    &item.input.request_id.0,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "shutting_down",
                    "Server is shutting down",
                );
                let _ = item.reply_tx.send(resp);
            }
            return;
        };

        let use_savepoints = batch.len() > 1;
        let mut batch_ctx = BatchTxContext {
            enabled: use_savepoints,
            ..Default::default()
        };
        let mut pending_replies: Vec<(oneshot::Sender<Response>, RequestId, Response)> =
            Vec::with_capacity(batch.len());
        let mut events_to_publish: Vec<PostCommitEvents> = Vec::with_capacity(batch.len());
        let mut cache_updates: Vec<PendingIngestionCacheUpdate> = Vec::with_capacity(batch.len());
        let mut any_writes = false;
        let mut iter = batch.into_iter();
        let mut aborted = None;

        for item in iter.by_ref() {
            if use_savepoints
                && let Err(failure) = sqlx::query("SAVEPOINT sp_report").execute(&mut *tx).await
            {
                let resp = storage_failure(
                    state,
                    &item.input.request_id.0,
                    "begin report savepoint",
                    &failure,
                );
                let _ = item.reply_tx.send(resp);
                aborted = Some(failure);
                break;
            }

            let outcome = match item.input.payload {
                PendingReportPayload::V1(parsed) => {
                    execute_report_in_tx(
                        state,
                        &mut tx,
                        &item.input.auth,
                        &item.input.request_id,
                        &item.input.hash,
                        &parsed,
                        item.input.cutover,
                        &item.input.prepared,
                        &mut batch_ctx,
                    )
                    .await
                }
                PendingReportPayload::V2(parsed) => {
                    execute_report_in_tx(
                        state,
                        &mut tx,
                        &item.input.auth,
                        &item.input.request_id,
                        &item.input.hash,
                        &parsed,
                        item.input.cutover,
                        &item.input.prepared,
                        &mut batch_ctx,
                    )
                    .await
                }
            };

            match outcome {
                ReportTxOutcome::CommitAndRespond {
                    response,
                    events,
                    cache_update,
                } => {
                    if use_savepoints
                        && let Err(failure) = sqlx::query("RELEASE SAVEPOINT sp_report")
                            .execute(&mut *tx)
                            .await
                    {
                        let resp = storage_failure(
                            state,
                            &item.input.request_id.0,
                            "release report savepoint",
                            &failure,
                        );
                        let _ = item.reply_tx.send(resp);
                        aborted = Some(failure);
                        break;
                    }
                    any_writes = true;
                    if batch_ctx.enabled {
                        if cache_update.clear_network_heads {
                            batch_ctx.network_heads.clear();
                        }
                        for (network_key, heads) in &cache_update.network_heads {
                            batch_ctx
                                .network_heads
                                .insert(network_key.clone(), std::sync::Arc::clone(heads));
                        }
                        if let Some(rules) = &cache_update.alert_rules {
                            batch_ctx.alert_rules = Some(std::sync::Arc::clone(rules));
                        }
                        if let Some(overrides) = &cache_update.alert_overrides {
                            batch_ctx.alert_overrides = Some(std::sync::Arc::clone(overrides));
                        }
                        for (network_key, identity) in &cache_update.networks {
                            batch_ctx
                                .networks
                                .insert(network_key.clone(), Some(identity.clone()));
                        }
                    }
                    events_to_publish.push(events);
                    if !cache_update.is_empty() {
                        cache_updates.push(*cache_update);
                    }
                    pending_replies.push((item.reply_tx, item.input.request_id, response));
                }
                ReportTxOutcome::RollbackAndRespond(response) => {
                    if use_savepoints {
                        if let Err(failure) = rollback_release_savepoint(&mut tx).await {
                            let resp = storage_failure(
                                state,
                                &item.input.request_id.0,
                                "rollback report savepoint",
                                &failure,
                            );
                            let _ = item.reply_tx.send(resp);
                            aborted = Some(failure);
                            break;
                        }
                        pending_replies.push((item.reply_tx, item.input.request_id, response));
                    } else {
                        let _ = tx.rollback().await;
                        let _ = item.reply_tx.send(response);
                        return;
                    }
                }
                ReportTxOutcome::SequenceTaken { response, agent_id } => {
                    if use_savepoints {
                        if let Err(failure) = rollback_release_savepoint(&mut tx).await {
                            let resp = storage_failure(
                                state,
                                &item.input.request_id.0,
                                "rollback conflicting report savepoint",
                                &failure,
                            );
                            let _ = item.reply_tx.send(resp);
                            aborted = Some(failure);
                            break;
                        }
                    } else {
                        let _ = tx.rollback().await;
                        match crate::database::begin(state.db().pool()).await {
                            Ok(mut ev_tx) => {
                                if let Err(failure) =
                                    record_security_event(&mut ev_tx, &agent_id).await
                                {
                                    let _ = item.reply_tx.send(storage_failure(
                                        state,
                                        &item.input.request_id.0,
                                        "record security event",
                                        &failure,
                                    ));
                                    return;
                                }
                                if let Err(failure) = ev_tx.commit().await {
                                    let _ = item.reply_tx.send(storage_failure(
                                        state,
                                        &item.input.request_id.0,
                                        "commit security event",
                                        &failure,
                                    ));
                                    return;
                                }
                            }
                            Err(failure) => {
                                let _ = item.reply_tx.send(storage_failure(
                                    state,
                                    &item.input.request_id.0,
                                    "begin security event",
                                    &failure,
                                ));
                                return;
                            }
                        }
                        let _ = item.reply_tx.send(response);
                        return;
                    }
                    if let Err(failure) = record_security_event(&mut tx, &agent_id).await {
                        let resp = storage_failure(
                            state,
                            &item.input.request_id.0,
                            "record security event",
                            &failure,
                        );
                        let _ = item.reply_tx.send(resp);
                        aborted = Some(failure);
                        break;
                    }
                    any_writes = true;
                    pending_replies.push((item.reply_tx, item.input.request_id, response));
                }
            }
        }

        if let Some(failure) = aborted {
            let _ = tx.rollback().await;
            for (reply_tx, request_id, _) in pending_replies {
                let _ = reply_tx.send(storage_failure(
                    state,
                    &request_id.0,
                    "abort report group commit",
                    &failure,
                ));
            }
            for item in iter {
                let _ = item.reply_tx.send(storage_failure(
                    state,
                    &item.input.request_id.0,
                    "abort report group commit",
                    &failure,
                ));
            }
            return;
        }

        if any_writes {
            if let Err(commit_failure) = tx.commit().await {
                for (reply_tx, request_id, _) in pending_replies {
                    let _ = reply_tx.send(storage_failure(
                        state,
                        &request_id.0,
                        "commit report transaction",
                        &commit_failure,
                    ));
                }
                return;
            }
            #[cfg(test)]
            {
                self.group_commits.fetch_add(1, Ordering::AcqRel);
                self.grouped_reports
                    .fetch_add(events_to_publish.len() as u64, Ordering::AcqRel);
            }
            for update in cache_updates {
                state.ingestion_cache().apply(update);
            }
            publish_coalesced(state, events_to_publish);
        } else {
            let _ = tx.rollback().await;
        }

        for (reply_tx, _, response) in pending_replies {
            let _ = reply_tx.send(response);
        }
    }
}

async fn rollback_release_savepoint(tx: &mut Transaction<'_, Any>) -> Result<(), sqlx::Error> {
    sqlx::query("ROLLBACK TO SAVEPOINT sp_report")
        .execute(&mut **tx)
        .await?;
    sqlx::query("RELEASE SAVEPOINT sp_report")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn unavailable_response(request_id: &str) -> Response {
    error(
        request_id,
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "Server database is unavailable",
    )
}
