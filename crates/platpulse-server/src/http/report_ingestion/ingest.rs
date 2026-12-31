//! The report handlers and the transactional ingestion of one AgentReport.
use std::collections::HashSet;
use std::str::FromStr;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::Response;
use sha2::{Digest, Sha256};
use sqlx::{Any, Transaction};

use crate::enrollment::AgentAuthInfo;
use crate::http::{AppState, RequestId};
use platpulse_core::component::ComponentKey;
use platpulse_core::protocol::SUPPORTED_PROTOCOL_MAJORS;
use platpulse_core::{
    AgentReport, ComponentRevision, InventoryAcceptance, InventoryDeclaration,
    InventoryDisposition, InventoryReceiptV2, NodeCurrentDisposition, NodeReceipt,
    ReceiptDisposition, Rejection, ReportInventory, ReportReceipt, ReportReceiptV2,
    SampleDisposition, SampleDispositionKind, SampleRef, Sha256Hex,
};

use super::*;
use crate::block_history::{Refusal, admit_with_preload, observe_gap_settlement};

/// The Receipt line for one sample: terminal exactly when admission refused it.
fn disposition(
    node_id: platpulse_core::NodeId,
    sample: SampleRef,
    rejection: Option<Rejection>,
) -> SampleDisposition {
    SampleDisposition {
        node_id,
        sample,
        disposition: if rejection.is_some() {
            SampleDispositionKind::TerminalRejected
        } else {
            SampleDispositionKind::Accepted
        },
        rejection,
    }
}

pub(crate) fn validate_report_body_size(len: usize) -> Result<(), StatusCode> {
    if len > platpulse_core::protocol::MAX_REPORT_BODY_BYTES {
        Err(StatusCode::PAYLOAD_TOO_LARGE)
    } else {
        Ok(())
    }
}

pub(super) async fn handler(
    State(state): State<AppState>,
    Extension(auth): Extension<AgentAuthInfo>,
    Extension(request_id): Extension<RequestId>,
    body: Bytes,
) -> Response {
    let parsed: AgentReport = match serde_json::from_slice(&body) {
        Ok(report) => report,
        Err(_) => {
            return error(
                &request_id.0,
                StatusCode::BAD_REQUEST,
                "invalid_report",
                "Agent report is invalid",
            );
        }
    };
    ingest_report(
        state,
        auth,
        request_id,
        body,
        PendingReportPayload::V1(Box::new(parsed)),
    )
    .await
}

/// v2 ingestion entry point: the report declares Inventory content only and the
/// Server allocates the accepted revision and canonical fingerprint.
pub(super) async fn handler_v2(
    State(state): State<AppState>,
    Extension(auth): Extension<AgentAuthInfo>,
    Extension(request_id): Extension<RequestId>,
    body: Bytes,
) -> Response {
    let parsed: AgentReport<InventoryDeclaration> = match serde_json::from_slice(&body) {
        Ok(report) => report,
        Err(_) => {
            return error(
                &request_id.0,
                StatusCode::BAD_REQUEST,
                "invalid_report",
                "Agent report is invalid",
            );
        }
    };
    ingest_report(
        state,
        auth,
        request_id,
        body,
        PendingReportPayload::V2(Box::new(parsed)),
    )
    .await
}

async fn ingest_report(
    state: AppState,
    auth: AgentAuthInfo,
    request_id: RequestId,
    body: Bytes,
    payload: PendingReportPayload,
) -> Response {
    let span = tracing::Span::current();
    span.record("agent_id", auth.agent_id.as_str());
    if state.is_shutting_down() {
        return error(
            &request_id.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "shutting_down",
            "Server is shutting down",
        );
    }
    if validate_report_body_size(body.len()).is_err() {
        return error(
            &request_id.0,
            StatusCode::PAYLOAD_TOO_LARGE,
            "report_too_large",
            "Agent report exceeds the protocol size limit",
        );
    }
    let digest = Sha256::digest(&body);
    let mut hex_buf = [0u8; 66];
    hex_buf[0] = b'0';
    hex_buf[1] = b'x';
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, byte) in digest.iter().enumerate() {
        hex_buf[2 + i * 2] = HEX[(byte >> 4) as usize];
        hex_buf[2 + i * 2 + 1] = HEX[(byte & 0x0f) as usize];
    }
    let hex_str = std::str::from_utf8(&hex_buf).expect("ASCII hex");
    let hash = Sha256Hex::from_str(hex_str).expect("SHA-256 output is valid");
    let (valid, report_agent_id, node_obs_count) = match &payload {
        PendingReportPayload::V1(r) => (r.validate().is_ok(), r.agent_id, r.nodes.len()),
        PendingReportPayload::V2(r) => (r.validate().is_ok(), r.agent_id, r.nodes.len()),
    };
    if !valid {
        return error(
            &request_id.0,
            StatusCode::BAD_REQUEST,
            "invalid_report",
            "Agent report is invalid",
        );
    }
    if report_agent_id.to_string() != auth.agent_id {
        return error(
            &request_id.0,
            StatusCode::FORBIDDEN,
            "agent_identity_mismatch",
            "Agent identity is not authorized",
        );
    }
    match &payload {
        PendingReportPayload::V1(r) => {
            span.record("boot_id", tracing::field::display(&r.boot_id));
            span.record("report_id", tracing::field::display(&r.report_id));
            span.record("report_sequence", r.report_sequence);
        }
        PendingReportPayload::V2(r) => {
            span.record("boot_id", tracing::field::display(&r.boot_id));
            span.record("report_id", tracing::field::display(&r.report_id));
            span.record("report_sequence", r.report_sequence);
        }
    }
    tracing::debug!("report received with {node_obs_count} Node observation(s)");
    let cutover = state.db().inventory_cutover();
    if cutover.business_writes_blocked() {
        return error(
            &request_id.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "inventory_cutover_required",
            "Converted deployment awaits the coordinated Inventory cutover; stop the Server and run 'platpulse-server cutover resume'",
        );
    }
    let fences = state.write_fences();
    let _agent_fence = fences.agents.hold(&auth.agent_id).await;
    let mut node_id_set = HashSet::new();
    match &payload {
        PendingReportPayload::V1(r) => {
            for node in r.inventory.nodes() {
                node_id_set.insert(node.node_id);
            }
            for node in &r.nodes {
                node_id_set.insert(node.node_id);
            }
            for s in &r.block_summaries {
                node_id_set.insert(s.node_id);
            }
            for g in &r.history_gaps {
                node_id_set.insert(g.node_id);
            }
        }
        PendingReportPayload::V2(r) => {
            for node in r.inventory.nodes() {
                node_id_set.insert(node.node_id);
            }
            for node in &r.nodes {
                node_id_set.insert(node.node_id);
            }
            for s in &r.block_summaries {
                node_id_set.insert(s.node_id);
            }
            for g in &r.history_gaps {
                node_id_set.insert(g.node_id);
            }
        }
    }
    let node_ids: Vec<String> = node_id_set.into_iter().map(|id| id.to_string()).collect();
    let prepared = std::sync::Arc::new(PreparedReportMeta::from_payload(&payload, &hash));
    let _node_fences = fences.nodes.hold_all(node_ids).await;

    if state.db().backend() == crate::database::StorageBackend::Sqlite {
        return state
            .report_group_commit()
            .submit(
                &state,
                PendingReportInput {
                    auth,
                    request_id,
                    hash,
                    cutover,
                    payload,
                    prepared,
                },
            )
            .await;
    }

    // PostgreSQL path: run directly on the pool with no group commit wrapper.
    let _sweep_off = crate::retention::hold_sweep_off().await;
    let mut tx = match crate::database::begin(state.db().pool()).await {
        Ok(tx) => tx,
        Err(db_error) => {
            return storage_failure(&state, &request_id.0, "begin report transaction", &db_error);
        }
    };
    let _ingestion = match state.ingestion_guard() {
        Some(guard) => guard,
        None => {
            return error(
                &request_id.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "shutting_down",
                "Server is shutting down",
            );
        }
    };
    let mut batch_ctx = BatchTxContext::disabled();
    let outcome = match &payload {
        PendingReportPayload::V1(r) => {
            execute_report_in_tx(
                &state,
                &mut tx,
                &auth,
                &request_id,
                &hash,
                r,
                cutover,
                &prepared,
                &mut batch_ctx,
            )
            .await
        }
        PendingReportPayload::V2(r) => {
            execute_report_in_tx(
                &state,
                &mut tx,
                &auth,
                &request_id,
                &hash,
                r,
                cutover,
                &prepared,
                &mut batch_ctx,
            )
            .await
        }
    };
    match outcome {
        ReportTxOutcome::RollbackAndRespond(response) => response,
        ReportTxOutcome::SequenceTaken { response, agent_id } => {
            let _ = tx.rollback().await;
            let mut event_tx = match crate::database::begin(state.db().pool()).await {
                Ok(tx) => tx,
                Err(failure) => {
                    return storage_failure(
                        &state,
                        &request_id.0,
                        "begin security event",
                        &failure,
                    );
                }
            };
            if let Err(failure) = record_security_event(&mut event_tx, &agent_id).await {
                return storage_failure(&state, &request_id.0, "record security event", &failure);
            }
            if let Err(failure) = event_tx.commit().await {
                return storage_failure(&state, &request_id.0, "commit security event", &failure);
            }
            response
        }
        ReportTxOutcome::CommitAndRespond {
            response,
            events,
            cache_update,
        } => {
            if let Err(commit_failure) = tx.commit().await {
                return storage_failure(
                    &state,
                    &request_id.0,
                    "commit report transaction",
                    &commit_failure,
                );
            }
            state.ingestion_cache().apply(*cache_update);
            events.publish_single(&state);
            response
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_report_in_tx<I: ReportInventory>(
    state: &AppState,
    tx: &mut Transaction<'_, Any>,
    auth: &AgentAuthInfo,
    request_id: &RequestId,
    hash: &Sha256Hex,
    parsed: &AgentReport<I>,
    cutover: crate::cutover::InventoryCutover,
    prepared: &PreparedReportMeta,
    batch_ctx: &mut BatchTxContext,
) -> ReportTxOutcome {
    let admission = match admit_report(
        tx,
        &auth.agent_id,
        parsed,
        prepared,
        cutover,
        state.ingestion_cache(),
        batch_ctx,
    )
    .await
    {
        Ok(ReportVerdict::Admitted(admission)) => *admission,
        Ok(ReportVerdict::Replay(replay)) => {
            return ReportTxOutcome::RollbackAndRespond(replay.into_response(&request_id.0));
        }
        Ok(ReportVerdict::Refused(ReportRefusal::NotReplayable)) => {
            return ReportTxOutcome::RollbackAndRespond(error(
                &request_id.0,
                StatusCode::CONFLICT,
                "report_not_replayable",
                "Frozen v1 Reports are replay-only after the Inventory cutover; new Reports must use protocol v2",
            ));
        }
        Ok(ReportVerdict::Refused(ReportRefusal::AgentRemoved)) => {
            return ReportTxOutcome::RollbackAndRespond(error(
                &request_id.0,
                StatusCode::UNAUTHORIZED,
                "agent_auth_required",
                "Agent credential is invalid",
            ));
        }
        Ok(ReportVerdict::Refused(ReportRefusal::SequenceTaken)) => {
            return ReportTxOutcome::SequenceTaken {
                response: error(
                    &request_id.0,
                    StatusCode::CONFLICT,
                    "conflicting_boot",
                    "Boot sequence conflicts with a stored report",
                ),
                agent_id: auth.agent_id.clone(),
            };
        }
        Ok(ReportVerdict::Rejected(rejection)) => {
            if rejection.security_event
                && let Err(failure) = record_security_event(tx, &auth.agent_id).await
            {
                return ReportTxOutcome::RollbackAndRespond(storage_failure(
                    state,
                    &request_id.0,
                    "record security event",
                    &failure,
                ));
            }
            let receipt = into_ingest_receipt::<I>(rejected(
                parsed.report_id,
                hash.clone(),
                rejection.code,
                rejection.reason,
            ));
            let evidence = RejectionEvidence::of(parsed, &receipt);
            let received_at = now().to_string();
            return match store_receipt(
                tx,
                parsed,
                hash,
                prepared,
                &receipt,
                &received_at,
                Some(evidence),
            )
            .await
            {
                Ok(StoreOutcome::Stored(receipt_bytes, disposition)) => {
                    ReportTxOutcome::CommitAndRespond {
                        response: raw_json_receipt_response(receipt_bytes, disposition),
                        events: PostCommitEvents {
                            rejected_agent_id: Some(parsed.agent_id.to_string()),
                            ..Default::default()
                        },
                        cache_update: Box::new(PendingIngestionCacheUpdate::default()),
                    }
                }
                Ok(StoreOutcome::Replay(replay)) => {
                    ReportTxOutcome::RollbackAndRespond(replay.into_response(&request_id.0))
                }
                Ok(StoreOutcome::SequenceTaken) => ReportTxOutcome::SequenceTaken {
                    response: error(
                        &request_id.0,
                        StatusCode::CONFLICT,
                        "conflicting_boot",
                        "Boot sequence conflicts with a stored report",
                    ),
                    agent_id: parsed.agent_id.to_string(),
                },
                Err(failure) => ReportTxOutcome::RollbackAndRespond(storage_failure(
                    state,
                    &request_id.0,
                    "store rejection receipt",
                    &failure,
                )),
            };
        }
        Err(failure) => {
            return ReportTxOutcome::RollbackAndRespond(
                failure.into_response(state, &request_id.0),
            );
        }
    };
    let mut admission = admission;
    let now_text = now().to_string();
    let stamp = ReportStamp::new(
        &now_text,
        parsed.host.clock_skew.latest,
        parsed.generated_at,
    );
    let capabilities = prepared.capabilities_json.as_str();
    let mut admission_cache_update = PendingIngestionCacheUpdate::default();
    let (mut ownership_contradiction, owned_report_node_ids) = match admission
        .apply(
            tx,
            &auth.agent_id,
            parsed,
            &now_text,
            state.ingestion_cache(),
            &mut admission_cache_update,
        )
        .await
    {
        Ok(InventoryApplied::Applied {
            ownership_contradiction,
            owned_report_node_ids,
        }) => (ownership_contradiction, owned_report_node_ids),
        Ok(InventoryApplied::OwnerChanged) => {
            return ReportTxOutcome::RollbackAndRespond(error(
                &request_id.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "Node ownership changed while the report was admitted; retry the report",
            ));
        }
        Err(failure) => {
            return ReportTxOutcome::RollbackAndRespond(
                failure.into_response(state, &request_id.0),
            );
        }
    };
    let Admission {
        agent,
        declared_revision,
        inventory_hash,
        inventory_unchanged,
        inventory_revision: effective_inventory_revision,
        nodes: node_admission,
        registered_networks,
        preloaded_owners: _,
        preloaded_active_nodes: _,
        newly_loaded_networks,
    } = admission;
    let geo_provider = state.geo_config().provider;
    let history = state.capacity().history_gate();
    let projection = match save_current(
        tx,
        &history,
        parsed,
        prepared,
        &node_admission,
        state.ingestion_cache(),
        stamp,
        geo_provider,
        batch_ctx,
    )
    .await
    {
        Ok(out) => out,
        Err(save_error) => {
            return ReportTxOutcome::RollbackAndRespond(storage_failure(
                state,
                &request_id.0,
                "save current observations",
                &save_error,
            ));
        }
    };
    let mut cache_update = projection.cache_update;
    cache_update.relations = admission_cache_update.relations;
    cache_update.evict_relations = admission_cache_update.evict_relations;
    cache_update.evict_agent_relations_except = admission_cache_update.evict_agent_relations_except;
    cache_update.networks = newly_loaded_networks;
    let mut cached_block_states = std::collections::HashMap::new();
    for s in &parsed.block_summaries {
        let nid = s.node_id.to_string();
        if !cached_block_states.contains_key(&nid)
            && let Some(hit) = state.ingestion_cache().get_block_state(&nid)
        {
            cached_block_states.insert(nid, hit);
        }
    }
    let block_admission = match admit_with_preload(
        tx,
        parsed,
        &node_admission,
        &now_text,
        &registered_networks,
        &projection.preloaded_hwms,
        &cached_block_states,
        &projection.pending_head_states,
        |at| stamp.history_at(at),
    )
    .await
    {
        Ok(admission) => admission,
        Err(failure) => {
            return ReportTxOutcome::RollbackAndRespond(storage_failure(
                state,
                &request_id.0,
                "admit block history",
                &failure,
            ));
        }
    };
    cache_update.block_states = block_admission.block_state_updates;
    cache_update.evict_block_states = block_admission.evict_block_states;
    if let Some((settlement, elapsed)) = block_admission.settlement {
        observe_gap_settlement(&state.metrics(), "report", settlement, elapsed);
    }
    if block_admission.identity_contradicted {
        ownership_contradiction = true;
    }
    if ownership_contradiction && let Err(failure) = record_security_event(tx, &auth.agent_id).await
    {
        return ReportTxOutcome::RollbackAndRespond(storage_failure(
            state,
            &request_id.0,
            "record security event",
            &failure,
        ));
    }
    let inventory_changed = !inventory_unchanged;
    let admitted_node_heads: Vec<(String, String, Option<i64>, Option<String>)> = parsed
        .inventory
        .nodes()
        .iter()
        .filter(|node| node_admission.admits(node.node_id))
        .map(|node| {
            let nid = node.node_id.to_string();
            let current_block = projection
                .chain_obs
                .get(&nid)
                .and_then(|obs| obs.current_block);
            let resync_state = projection
                .pending_head_states
                .get(&nid)
                .map(|hs| hs.resync_state.to_owned());
            (
                nid,
                node.network_key.to_string(),
                current_block,
                resync_state,
            )
        })
        .collect();
    let network_keys = admitted_node_heads
        .iter()
        .map(|(_, network_key, _, _)| network_key.clone())
        .collect::<Vec<_>>();
    let (network_reference_heads, updated_network_heads) = match update_network_references_cached(
        tx,
        &network_keys,
        &now_text,
        inventory_changed,
        &admitted_node_heads,
        &projection.node_currency_evidence,
        state.ingestion_cache(),
        batch_ctx,
    )
    .await
    {
        Ok(res) => res,
        Err(failure) => {
            return ReportTxOutcome::RollbackAndRespond(storage_failure(
                state,
                &request_id.0,
                "update network references",
                &failure,
            ));
        }
    };
    cache_update.clear_network_heads = inventory_changed;
    cache_update.network_heads = updated_network_heads;
    let nodes: Vec<NodeReceipt> = parsed
        .inventory
        .nodes()
        .iter()
        .map(|node| {
            let rejected = !node_admission.admits(node.node_id);
            NodeReceipt {
                node_id: node.node_id,
                current: if rejected {
                    NodeCurrentDisposition::Rejected
                } else {
                    NodeCurrentDisposition::Accepted
                },
                accepted_component_revisions: if rejected {
                    vec![]
                } else if let Some(observed) = parsed
                    .nodes
                    .iter()
                    .find(|candidate| candidate.node_id == node.node_id)
                {
                    let mut revisions = vec![
                        ComponentRevision {
                            component: ComponentKey::Process,
                            state_revision: observed.process.state_revision,
                            value_revision: observed.process.value_revision,
                        },
                        ComponentRevision {
                            component: ComponentKey::Rpc,
                            state_revision: observed.chain.rpc.state_revision,
                            value_revision: observed.chain.rpc.value_revision,
                        },
                        ComponentRevision {
                            component: ComponentKey::Sync,
                            state_revision: observed.chain.sync.state_revision,
                            value_revision: observed.chain.sync.value_revision,
                        },
                        ComponentRevision {
                            component: ComponentKey::Consensus,
                            state_revision: observed.chain.consensus.state_revision,
                            value_revision: observed.chain.consensus.value_revision,
                        },
                        ComponentRevision {
                            component: ComponentKey::NetworkIdentity,
                            state_revision: observed.chain.network_identity.state_revision,
                            value_revision: observed.chain.network_identity.value_revision,
                        },
                        ComponentRevision {
                            component: ComponentKey::StaticMetadata,
                            state_revision: observed.chain.static_metadata.state_revision,
                            value_revision: observed.chain.static_metadata.value_revision,
                        },
                    ];
                    if let Some(data_directory_size) = &observed.data_directory_size_bytes {
                        revisions.push(ComponentRevision {
                            component: ComponentKey::DataDirectorySizeBytes,
                            state_revision: data_directory_size.state_revision,
                            value_revision: data_directory_size.value_revision,
                        });
                    }
                    if let Some(data_directory_capacity) = &observed.data_directory_capacity_bytes {
                        revisions.push(ComponentRevision {
                            component: ComponentKey::DataDirectoryCapacityBytes,
                            state_revision: data_directory_capacity.state_revision,
                            value_revision: data_directory_capacity.value_revision,
                        });
                    }
                    if let Some(peers) = &observed.chain.peers {
                        revisions.push(ComponentRevision {
                            component: ComponentKey::Peers,
                            state_revision: peers.state_revision,
                            value_revision: peers.value_revision,
                        });
                    }
                    revisions
                } else {
                    vec![]
                },
                rejections: node_admission
                    .refusal(node.node_id)
                    .map(Refusal::rejection)
                    .into_iter()
                    .collect(),
            }
        })
        .collect();
    let samples = parsed
        .block_summaries
        .iter()
        .zip(&block_admission.samples)
        .map(|(sample, outcome)| {
            disposition(
                sample.node_id,
                SampleRef::Block {
                    height: sample.block_number,
                },
                outcome.rejection(),
            )
        })
        .chain(
            parsed
                .history_gaps
                .iter()
                .zip(&block_admission.gaps)
                .map(|(gap, outcome)| {
                    disposition(
                        gap.node_id,
                        SampleRef::Gap {
                            from_height: gap.from_height,
                            to_height: gap.to_height,
                        },
                        outcome.rejection(),
                    )
                }),
        )
        .collect::<Vec<_>>();
    let inventory_disposition = if inventory_unchanged {
        InventoryDisposition::Unchanged
    } else {
        InventoryDisposition::Accepted
    };
    let disposition = if nodes
        .iter()
        .any(|node| node.current == NodeCurrentDisposition::Rejected)
        || samples
            .iter()
            .any(|sample| sample.disposition != SampleDispositionKind::Accepted)
    {
        ReceiptDisposition::PartiallyAccepted
    } else {
        ReceiptDisposition::Accepted
    };
    let acceptance = if declared_revision.is_none() {
        Some(InventoryAcceptance {
            revision: effective_inventory_revision,
            fingerprint: inventory_hash.clone(),
        })
    } else {
        None
    };
    let receipt = if declared_revision.is_none() {
        IngestReceipt::V2(Box::new(ReportReceiptV2 {
            report_id: parsed.report_id,
            disposition,
            report_body_sha256: hash.clone(),
            server_version: crate::VERSION.to_owned(),
            supported_protocol_majors: SUPPORTED_PROTOCOL_MAJORS.to_vec(),
            server_time: now(),
            rotation_hint: None,
            inventory: Some(InventoryReceiptV2 {
                disposition: inventory_disposition,
                acceptance,
            }),
            rejections: vec![],
            nodes,
            samples,
        }))
    } else {
        IngestReceipt::V1(Box::new(ReportReceipt {
            report_id: parsed.report_id,
            disposition,
            report_body_sha256: hash.clone(),
            server_version: crate::VERSION.to_owned(),
            supported_protocol_majors: SUPPORTED_PROTOCOL_MAJORS.to_vec(),
            server_time: now(),
            rotation_hint: None,
            inventory: Some(inventory_disposition),
            rejections: vec![],
            nodes,
            samples,
        }))
    };
    let (stored_receipt_bytes, stored_disposition) =
        match store_receipt(tx, parsed, hash, prepared, &receipt, &now_text, None).await {
            Ok(StoreOutcome::Stored(bytes, disposition)) => (bytes, disposition),
            Ok(StoreOutcome::Replay(replay)) => {
                return ReportTxOutcome::RollbackAndRespond(replay.into_response(&request_id.0));
            }
            Ok(StoreOutcome::SequenceTaken) => {
                return ReportTxOutcome::SequenceTaken {
                    response: error(
                        &request_id.0,
                        StatusCode::CONFLICT,
                        "conflicting_boot",
                        "Boot sequence conflicts with a stored report",
                    ),
                    agent_id: auth.agent_id.clone(),
                };
            }
            Err(failure) => {
                return ReportTxOutcome::RollbackAndRespond(storage_failure(
                    state,
                    &request_id.0,
                    "store report receipt",
                    &failure,
                ));
            }
        };
    let report_id_str = prepared.report_id_str.as_str();
    let previous_boot_id_str = prepared.previous_boot_id_str.as_deref();
    let lifecycle_status = match parsed.boot_transition {
        platpulse_core::BootTransition::Closing => "closed",
        _ => "active",
    };
    let boot_id_str = prepared.boot_id_str.as_str();
    let needs_stale_boot_close = agent.active_boot_id.as_deref() != Some(boot_id_str)
        || agent.active_boot_status != "active";
    if needs_stale_boot_close
        && let Err(stale_failure) = sqlx::query(
            "UPDATE agent_boots SET status='closed', closed_at=COALESCE(closed_at, $1), updated_at=$2 \
         WHERE agent_id=$3 AND agent_epoch=$4 AND boot_id<>$5 AND status IN ('active','closing')",
        )
        .bind(&now_text)
        .bind(&now_text)
        .bind(&auth.agent_id)
        .bind(parsed.agent_epoch as i64)
        .bind(boot_id_str)
        .execute(&mut **tx)
        .await
    {
        return ReportTxOutcome::RollbackAndRespond(storage_failure(
            state,
            &request_id.0,
            "close stale agent boot",
            &stale_failure,
        ));
    }
    let boot_upsert = sqlx::query("INSERT INTO agent_boots (agent_id, agent_epoch, boot_id, status, previous_boot_id, last_sequence, close_report_id, closed_at, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, CASE WHEN $7='closed' THEN $8 ELSE NULL END, CASE WHEN $9='closed' THEN $10 ELSE NULL END, $11, $12) ON CONFLICT(agent_id, agent_epoch, boot_id) DO UPDATE SET status=excluded.status, previous_boot_id=COALESCE(excluded.previous_boot_id, agent_boots.previous_boot_id), last_sequence=CASE WHEN agent_boots.last_sequence >= excluded.last_sequence THEN agent_boots.last_sequence ELSE excluded.last_sequence END, close_report_id=COALESCE(excluded.close_report_id, agent_boots.close_report_id), closed_at=COALESCE(excluded.closed_at, agent_boots.closed_at), updated_at=excluded.updated_at")
        .bind(&auth.agent_id)
        .bind(parsed.agent_epoch as i64)
        .bind(boot_id_str)
        .bind(lifecycle_status)
        .bind(previous_boot_id_str)
        .bind(parsed.report_sequence as i64)
        .bind(lifecycle_status)
        .bind(report_id_str)
        .bind(lifecycle_status)
        .bind(&now_text)
        .bind(&now_text)
        .bind(&now_text)
        .execute(&mut **tx)
        .await;
    if let Err(boot_failure) = boot_upsert {
        return ReportTxOutcome::RollbackAndRespond(storage_failure(
            state,
            &request_id.0,
            "upsert agent boot",
            &boot_failure,
        ));
    }
    let clock_skew_ms = parsed.host.clock_skew.latest;
    let clock_status = match clock_skew_ms {
        Some(value)
            if value.unsigned_abs() > crate::http::agent::CLOCK_UNRELIABLE_THRESHOLD_MS as u64 =>
        {
            "clock_unreliable"
        }
        Some(_) => "known",
        None => "unknown",
    };
    let should_activate_new_boot = parsed.boot_transition
        == platpulse_core::BootTransition::DrainedPrevious
        && previous_boot_id_str == agent.active_boot_id.as_deref();
    let shutdown_diag = parsed.host.spool.latest.as_ref();
    let shutdown_state = shutdown_diag
        .and_then(|v| v.shutdown_state.as_deref())
        .unwrap_or(match parsed.boot_transition {
            platpulse_core::BootTransition::Closing => "final_stored",
            _ => "running",
        });
    let shutdown_last_error = shutdown_diag
        .and_then(|value| value.shutdown_last_error.as_deref())
        .map(crate::redaction::redact_sensitive);
    let updated = sqlx::query("UPDATE agents SET active_boot_id=$1, active_boot_status=$2, previous_boot_id=$3, close_report_id=CASE WHEN $4='closed' THEN $5 ELSE close_report_id END, last_report_sequence=$6, last_inventory_revision=$7, inventory_sha256=$8, inventory_protocol_major=$9, last_received_at=$10, clock_skew_ms=$11, clock_status=$12, agent_capabilities_json=$13, shutdown_state=$14, shutdown_started_at=$15, shutdown_deadline_at=$16, shutdown_finished_at=$17, shutdown_unresolved_from=$18, shutdown_unresolved_to=$19, shutdown_last_error=$20, shutdown_forced=$21, shutdown_report_id=CASE WHEN $22='closed' THEN $23 ELSE shutdown_report_id END, shutdown_report_sequence=$24, shutdown_updated_at=$25, updated_at=$26 WHERE agent_id=$27")
        .bind(boot_id_str).bind(lifecycle_status)
        .bind(previous_boot_id_str)
        .bind(lifecycle_status).bind(report_id_str)
        .bind(parsed.report_sequence as i64).bind(effective_inventory_revision as i64)
        .bind(inventory_hash.as_str()).bind(I::protocol_version() as i64)
        .bind(&now_text).bind(clock_skew_ms).bind(clock_status)
        .bind(capabilities)
        .bind(shutdown_state)
        .bind(shutdown_diag.and_then(|v| v.shutdown_started_at.as_ref()).map(ToString::to_string))
        .bind(shutdown_diag.and_then(|v| v.shutdown_deadline_at.as_ref()).map(ToString::to_string))
        .bind(shutdown_diag.and_then(|v| v.shutdown_finished_at.as_ref()).map(ToString::to_string))
        .bind(shutdown_diag.and_then(|v| v.shutdown_unresolved_range.map(|range| range.0 as i64)))
        .bind(shutdown_diag.and_then(|v| v.shutdown_unresolved_range.map(|range| range.1 as i64)))
        .bind(shutdown_last_error.as_deref())
        .bind(shutdown_diag.and_then(|v| v.shutdown_forced).unwrap_or(false) as i64)
        .bind(lifecycle_status)
        .bind(report_id_str)
        .bind(parsed.report_sequence as i64)
        .bind(&now_text)
        .bind(&now_text)
        .bind(&auth.agent_id)
        .execute(&mut **tx)
        .await;
    if let Err(update_failure) = updated {
        return ReportTxOutcome::RollbackAndRespond(storage_failure(
            state,
            &request_id.0,
            "update agent report state",
            &update_failure,
        ));
    }
    if should_activate_new_boot {
        if let Err(failure) = sqlx::query("UPDATE agents SET active_boot_status='active', previous_boot_id=$1, close_applied_at=$2 WHERE agent_id=$3")
            .bind(parsed.previous_boot_id.map(|v| v.to_string()))
            .bind(&now_text)
            .bind(&auth.agent_id)
            .execute(&mut **tx)
            .await
        {
            return ReportTxOutcome::RollbackAndRespond(storage_failure(
                state,
                &request_id.0,
                "activate new boot",
                &failure,
            ));
        }
        if let Err(failure) = sqlx::query("UPDATE agent_boots SET status='closed', closed_at=$1, updated_at=$2 WHERE agent_id=$3 AND agent_epoch=$4 AND boot_id=$5")
            .bind(&now_text).bind(&now_text).bind(&auth.agent_id)
            .bind(parsed.agent_epoch as i64)
            .bind(parsed.previous_boot_id.map(|v| v.to_string()))
            .execute(&mut **tx)
            .await
        {
            return ReportTxOutcome::RollbackAndRespond(storage_failure(
                state,
                &request_id.0,
                "close previous boot",
                &failure,
            ));
        }
    }
    let node_ids: Vec<String> = owned_report_node_ids;
    let mut preload_node_networks = std::collections::HashMap::new();
    for node in parsed.inventory.nodes() {
        if node_admission.admits(node.node_id) {
            preload_node_networks.insert(node.node_id.to_string(), node.network_key.to_string());
        }
    }
    let preload_networks = registered_networks
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                (
                    Some(v.genesis_hash),
                    Some(v.chain_id),
                    Some(v.p2p_network_id),
                    Some(v.address_hrp),
                ),
            )
        })
        .collect();
    let mut cached_alert_states = std::collections::HashMap::new();
    if let Some(hit) = state.ingestion_cache().get_alert_states(&auth.agent_id) {
        cached_alert_states.insert(auth.agent_id.clone(), hit);
    }
    for nid in &node_ids {
        if let Some(hit) = state.ingestion_cache().get_alert_states(nid) {
            cached_alert_states.insert(nid.clone(), hit);
        }
    }
    let agent_last_received_at_preload = agent
        .last_received_at
        .as_deref()
        .is_none_or(|prev| prev <= now_text.as_str())
        .then(|| now_text.clone());
    let preloaded_rules = if batch_ctx.enabled
        && let Some(cached) = &batch_ctx.alert_rules
    {
        Some(std::sync::Arc::clone(cached))
    } else if let Some(cached) = state.ingestion_cache().get_alert_rules() {
        Some(cached)
    } else {
        match crate::alerts::load_raw_rules(tx).await {
            Ok(loaded) => {
                let arc = std::sync::Arc::new(loaded);
                cache_update.alert_rules = Some(std::sync::Arc::clone(&arc));
                Some(arc)
            }
            Err(failure) => {
                return ReportTxOutcome::RollbackAndRespond(storage_failure(
                    state,
                    &request_id.0,
                    "load alert rules",
                    &failure,
                ));
            }
        }
    };
    let preloaded_overrides = if batch_ctx.enabled
        && let Some(cached) = &batch_ctx.alert_overrides
    {
        Some(std::sync::Arc::clone(cached))
    } else if let Some(cached) = state.ingestion_cache().get_alert_overrides() {
        Some(cached)
    } else {
        match crate::alerts::load_raw_overrides(tx).await {
            Ok(loaded) => {
                let arc = std::sync::Arc::new(loaded);
                cache_update.alert_overrides = Some(std::sync::Arc::clone(&arc));
                Some(arc)
            }
            Err(failure) => {
                return ReportTxOutcome::RollbackAndRespond(storage_failure(
                    state,
                    &request_id.0,
                    "load alert rule overrides",
                    &failure,
                ));
            }
        }
    };
    let eval_preload = crate::alerts::ReportEvalPreload {
        preloaded_rules,
        preloaded_overrides,
        agent_last_received_at: agent_last_received_at_preload,
        host_disk: projection.host_disk,
        host_memory: projection.host_memory,
        node_networks: preload_node_networks,
        networks: preload_networks,
        network_reference_heads,
        block_states: projection.block_states,
        chain_obs: projection.chain_obs,
        components: projection.node_components,
        node_max_value_received_at: projection.node_max_value_received_at,
        currency: projection.node_currency_evidence,
        preloaded_component_nodes: projection.preloaded_component_nodes,
        cached_states: cached_alert_states,
    };
    let (alert_changes, updated_alert_states) = match crate::alerts::evaluate_report_with_preload(
        tx,
        &auth.agent_id,
        &node_ids,
        state.channels(),
        crate::auth::now_utc(),
        eval_preload,
    )
    .await
    {
        Ok(res) => res,
        Err(crate::alerts::AlertError::Database(failure)) => {
            return ReportTxOutcome::RollbackAndRespond(storage_failure(
                state,
                &request_id.0,
                "evaluate report alerts",
                &failure,
            ));
        }
        Err(crate::alerts::AlertError::Validation(reason)) => {
            tracing::error!(error = %reason, "report ingestion alert evaluation failed");
            return ReportTxOutcome::RollbackAndRespond(error(
                &request_id.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "Server database is unavailable",
            ));
        }
    };
    cache_update.alert_states = updated_alert_states;
    let peer_component_present = parsed.nodes.iter().any(|node| node.chain.peers.is_some());
    let public_node_all = inventory_changed || parsed.inventory.nodes().is_empty();
    let public_node_ids = if !public_node_all {
        parsed
            .nodes
            .iter()
            .filter(|node| node_admission.admits(node.node_id))
            .map(|node| node.node_id.to_string())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let public_network_keys = parsed
        .inventory
        .nodes()
        .iter()
        .map(|node| node.network_key.to_string())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    ReportTxOutcome::CommitAndRespond {
        response: raw_json_receipt_response(stored_receipt_bytes, stored_disposition),
        events: PostCommitEvents {
            admin_node: true,
            public_node_all,
            public_node_ids,
            public_network_keys,
            peer_component_present,
            alert_changes: alert_changes > 0,
            rejected_agent_id: None,
        },
        cache_update: Box::new(cache_update),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::report_ingestion::test_helpers::*;

    use std::sync::Arc;

    use axum::body::{Bytes, to_bytes};
    use axum::extract::{Extension, State};
    use axum::http::StatusCode;

    use crate::auth::AuthConfig;
    use crate::enrollment::{
        AgentAuthInfo, RECOVERY_TOKEN_DEFAULT_LIFETIME, create_recovery_token, recover,
    };
    use crate::http::{AppState, RequestId};

    use crate::secrets::load_pepper_file;

    use platpulse_core::{
        AgentReport, InventoryAcceptance, InventoryDeclaration, InventoryDisposition,
        ReceiptDisposition, ReportReceiptV2,
    };

    /// The two Nodes the v2 fixtures declare. A content change in these tests
    /// moves an RPC Endpoint, which the canonical declaration fingerprint covers.
    pub(super) const V2_NODE_A: &str = "0195f2a1-0014-4014-8014-000000000014";
    const V2_NODE_B: &str = "0195f2a1-0015-4015-8015-000000000015";
    const V2_BOOT_ID: &str = "0195f2a1-0012-4012-8012-000000000012";

    /// A v2 report built from the frozen v2 fixture. The declaration lists one
    /// Node per endpoint and the observation view is regenerated to match, so
    /// the report is a complete current view whose only declared change is the
    /// endpoint (or Node set).
    pub(super) fn v2_report_body(
        report_id: &str,
        sequence: u64,
        epoch: u64,
        boot_id: &str,
        endpoints: &[&str],
    ) -> Vec<u8> {
        let mut report: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v2_minimal.json"
        ))
        .unwrap();
        let template_node = report["inventory"]["nodes"][0].clone();
        let template_observation = report["nodes"][0].clone();
        let mut inventory_nodes = Vec::new();
        let mut observations = Vec::new();
        for (index, endpoint) in endpoints.iter().enumerate() {
            let node_id = if index == 0 { V2_NODE_A } else { V2_NODE_B };
            let mut node = template_node.clone();
            node["node_id"] = serde_json::json!(node_id);
            node["rpc_endpoint"] = serde_json::json!(endpoint);
            inventory_nodes.push(node);
            let mut observation = template_observation.clone();
            observation["node_id"] = serde_json::json!(node_id);
            observations.push(observation);
        }
        report["agent_epoch"] = serde_json::json!(epoch);
        report["report_sequence"] = serde_json::json!(sequence);
        report["report_id"] = serde_json::json!(report_id);
        report["boot_id"] = serde_json::json!(boot_id);
        report["inventory"]["nodes"] = serde_json::json!(inventory_nodes);
        report["nodes"] = serde_json::json!(observations);
        serde_json::to_vec(&report).unwrap()
    }

    pub(super) fn declaration_fingerprint(body: &[u8]) -> String {
        let report: AgentReport<InventoryDeclaration> = serde_json::from_slice(body).unwrap();
        report.inventory.fingerprint().to_string()
    }

    pub(super) async fn submit_v2_raw(
        state: &AppState,
        agent_id: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Vec<u8>) {
        let response = handler_v2(
            State(state.clone()),
            Extension(AgentAuthInfo {
                agent_id: agent_id.to_owned(),
                credential_id: "test-credential".to_owned(),
            }),
            Extension(RequestId(Arc::from("test-request"))),
            Bytes::from(body),
        )
        .await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, bytes.to_vec())
    }

    pub(super) async fn submit_v2(
        state: &AppState,
        agent_id: &str,
        body: Vec<u8>,
    ) -> ReportReceiptV2 {
        let (status, bytes) = submit_v2_raw(state, agent_id, body).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "unexpected v2 report response: {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice::<ReportResponseV2>(&bytes)
            .unwrap()
            .receipt
    }

    pub(super) fn v2_acceptance(receipt: &ReportReceiptV2) -> InventoryAcceptance {
        receipt
            .inventory
            .as_ref()
            .expect("v2 receipt carries an Inventory outcome")
            .acceptance
            .clone()
            .expect("an appliable v2 receipt binds an acceptance pair")
    }

    pub(super) async fn accepted_inventory_revision(state: &AppState, agent_id: &str) -> i64 {
        sqlx::query_scalar("SELECT last_inventory_revision FROM agents WHERE agent_id = $1")
            .bind(agent_id)
            .fetch_one(state.db().pool())
            .await
            .unwrap()
    }

    pub(super) async fn accepted_inventory_fingerprint(
        state: &AppState,
        agent_id: &str,
    ) -> Option<String> {
        sqlx::query_scalar("SELECT inventory_sha256 FROM agents WHERE agent_id = $1")
            .bind(agent_id)
            .fetch_one(state.db().pool())
            .await
            .unwrap()
    }

    /// Issue #187: a failed write anywhere in the v2 receipt transaction must
    /// roll back the whole thing — allocation, projection, and receipt — and
    /// publish no post-commit invalidation. An injected trigger is the
    /// controlled failure source; the production path itself is untouched.
    pub(super) async fn v2_write_failure_rolls_back_all_writes(
        trigger_name: &str,
        timing: &str,
        operation: &str,
        table: &str,
        message: &str,
    ) {
        let (dir, state, agent_id) = state_with_agent().await;
        let body = v2_report_body(
            "0195f2a1-0240-4240-8240-000000000001",
            1,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6790"],
        );
        let events_before = state.admin_realtime().pending_events().len();
        crate::test_support::install_failure_trigger(
            state.db().pool(),
            trigger_name,
            timing,
            operation,
            table,
            message,
        )
        .await
        .unwrap();

        let (status, response) = submit_v2_raw(&state, &agent_id, body.clone()).await;
        assert_ne!(
            status,
            StatusCode::OK,
            "the injected failure must not be accepted: {}",
            String::from_utf8_lossy(&response)
        );

        assert_eq!(
            accepted_inventory_revision(&state, &agent_id).await,
            0,
            "a rollback must not leave an allocated revision"
        );
        assert_eq!(
            accepted_inventory_fingerprint(&state, &agent_id).await,
            None
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agent_report_receipts")
                .fetch_one(state.db().pool())
                .await
                .unwrap(),
            0,
            "a rollback must not leave a receipt"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM nodes")
                .fetch_one(state.db().pool())
                .await
                .unwrap(),
            0,
            "a rollback must not leave a projection"
        );
        assert_eq!(
            state.admin_realtime().pending_events().len(),
            events_before,
            "a rollback must publish no invalidation"
        );

        // Drop the trigger and reopen the real database: the rolled-back state
        // is durable, and no invalidation is replayed across the restart.
        crate::test_support::drop_failure_trigger(state.db().pool(), trigger_name, table)
            .await
            .unwrap();
        state.db().close().await;
        let database = crate::test_support::test_database_in(dir.path()).await;
        let auth = AuthConfig::development(
            load_pepper_file(&dir.path().join("pepper")).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        );
        let reopened = AppState::new(database, None, auth);
        assert_eq!(
            accepted_inventory_revision(&reopened, &agent_id).await,
            0,
            "a rollback must stay rolled back after reopening the database"
        );
        assert_eq!(
            accepted_inventory_fingerprint(&reopened, &agent_id).await,
            None
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agent_report_receipts")
                .fetch_one(reopened.db().pool())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM nodes")
                .fetch_one(reopened.db().pool())
                .await
                .unwrap(),
            0
        );
        assert_eq!(reopened.admin_realtime().pending_events().len(), 0);

        // The database is still usable: the same report now commits revision 1.
        let recovered = submit_v2(&reopened, &agent_id, body).await;
        assert_eq!(v2_acceptance(&recovered).revision, 1);
        assert_eq!(accepted_inventory_revision(&reopened, &agent_id).await, 1);
    }

    /// A rejected report records no sequence gap: the next accepted report
    /// records the one gap that covers it, so Admin diagnostics count a single
    /// missing range instead of two overlapping ones.
    #[tokio::test]
    pub(super) async fn a_rejected_report_records_no_sequence_gap() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut report: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;

        let mut unknown_key = report.clone();
        unknown_key.report_sequence = 3;
        unknown_key.report_id = "0195f2a1-0029-4029-8029-000000000029".parse().unwrap();
        unknown_key.inventory.revision = 2;
        unknown_key.inventory.nodes[0].network_key = "platon-unregistered".parse().unwrap();
        unknown_key.validate().unwrap();
        let rejected = submit(&state, &agent_id, serde_json::to_vec(&unknown_key).unwrap()).await;
        assert_eq!(rejected.disposition, ReceiptDisposition::Rejected);
        let gaps = || async {
            sqlx::query_as::<_, (i64, i64)>(
                "SELECT from_sequence, to_sequence FROM report_sequence_gaps WHERE agent_id=$1 ORDER BY gap_id",
            )
            .bind(&agent_id)
            .fetch_all(state.db().pool())
            .await
            .unwrap()
        };
        assert_eq!(gaps().await, Vec::<(i64, i64)>::new());

        report.report_sequence = 4;
        report.report_id = "0195f2a1-0030-4030-8030-000000000030".parse().unwrap();
        let accepted = submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(accepted.disposition, ReceiptDisposition::Accepted);
        assert_eq!(gaps().await, vec![(2, 3)]);
    }

    /// A failed boot status read answers 503: it must not pass for an unseen
    /// boot and turn a database failure into a competing-boot security event.
    #[tokio::test]
    pub(super) async fn a_failed_boot_status_read_is_unavailable_not_a_competing_boot() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut report: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        sqlx::query("ALTER TABLE agent_boots RENAME TO agent_boots_unavailable")
            .execute(state.db().pool())
            .await
            .unwrap();

        report.boot_id = "0195f2a1-0031-4031-8031-000000000031".parse().unwrap();
        report.report_id = "0195f2a1-0032-4032-8032-000000000032".parse().unwrap();
        let status = submit_status(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let security_events: i64 =
            sqlx::query_scalar("SELECT security_event_count FROM agents WHERE agent_id=$1")
                .bind(&agent_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(security_events, 0);
    }

    #[tokio::test]
    pub(super) async fn boot_sequence_gaps_and_competing_boots_are_recorded_and_rejected() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut report: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        report.report_sequence = 3;
        report.report_id = "0195f2a1-0026-4026-8026-000000000026".parse().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        let gaps: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM report_sequence_gaps WHERE agent_id=$1")
                .bind(&agent_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(gaps, 1);

        let old_boot = report.boot_id;
        report.boot_id = "0195f2a1-0027-4027-8027-000000000027".parse().unwrap();
        report.report_sequence = 1;
        report.report_id = "0195f2a1-0028-4028-8028-000000000028".parse().unwrap();
        let response = handler(
            State(state.clone()),
            Extension(AgentAuthInfo {
                agent_id: agent_id.clone(),
                credential_id: "test".into(),
            }),
            Extension(RequestId(Arc::from("test-request"))),
            Bytes::from(serde_json::to_vec(&report).unwrap()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let receipt: ReportResponse =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(receipt.receipt.disposition, ReceiptDisposition::Rejected);
        assert_eq!(
            receipt.receipt.rejections[0].code,
            platpulse_core::RejectionCode::ConflictingBoot
        );
        assert_ne!(old_boot, report.boot_id);
    }

    #[tokio::test]
    pub(super) async fn conflicting_report_sequence_records_one_security_event() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let original: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&original).unwrap()).await;

        let mut conflict = original;
        conflict.report_id = "0195f2a1-0034-4034-8034-000000000034".parse().unwrap();
        conflict.host.cpu_percent.latest = Some(42.0);
        let response = handler(
            State(state.clone()),
            Extension(AgentAuthInfo {
                agent_id: agent_id.clone(),
                credential_id: "test".into(),
            }),
            Extension(RequestId(Arc::from("sequence-conflict"))),
            Bytes::from(serde_json::to_vec(&conflict).unwrap()),
        )
        .await;

        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT security_event_count FROM agents WHERE agent_id=$1",
            )
            .bind(&agent_id)
            .fetch_one(state.db().pool())
            .await
            .unwrap(),
            1
        );
    }

    /// A Report rejected for its own content still lands on its (Boot,
    /// sequence) slot. When another Report already holds that slot the
    /// rejection is a competing body, not a storage failure the Agent would
    /// retry forever.
    #[tokio::test]
    pub(super) async fn a_rejected_report_on_a_taken_sequence_is_a_conflicting_boot() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut report: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        report.report_sequence = 2;
        report.inventory.revision = 2;
        report.report_id = "0195f2a1-0041-4041-8041-000000000041".parse().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;

        // Sequence 1 again under a new identity, declaring the revision the
        // Agent already moved past: rejected content on a taken slot.
        report.report_sequence = 1;
        report.inventory.revision = 1;
        report.report_id = "0195f2a1-0042-4042-8042-000000000042".parse().unwrap();
        let response = handler(
            State(state.clone()),
            Extension(AgentAuthInfo {
                agent_id: agent_id.clone(),
                credential_id: "test".into(),
            }),
            Extension(RequestId(Arc::from("test-request"))),
            Bytes::from(serde_json::to_vec(&report).unwrap()),
        )
        .await;
        let status = response.status();
        let error = body_json(response).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["error"]["code"], "conflicting_boot", "{error}");
        let security_events: i64 =
            sqlx::query_scalar("SELECT security_event_count FROM agents WHERE agent_id=$1")
                .bind(&agent_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(security_events, 1);
        let stored: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM agent_report_receipts WHERE report_id=$1")
                .bind(report.report_id.to_string())
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(stored, 0);
    }

    /// A Report that breaks several rules gets the earliest verdict in the
    /// admission order. A competing Boot is decided before the revision it
    /// declares, so the Agent's security signal is not hidden behind an
    /// Inventory revision conflict.
    #[tokio::test]
    pub(super) async fn a_competing_boot_with_an_older_revision_is_a_conflicting_boot() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut report: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        report.report_sequence = 2;
        report.inventory.revision = 2;
        report.report_id = "0195f2a1-0043-4043-8043-000000000043".parse().unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;

        report.boot_id = "0195f2a1-0044-4044-8044-000000000044".parse().unwrap();
        report.report_sequence = 1;
        report.inventory.revision = 1;
        report.report_id = "0195f2a1-0045-4045-8045-000000000045".parse().unwrap();
        let receipt = submit(&state, &agent_id, serde_json::to_vec(&report).unwrap()).await;
        assert_eq!(receipt.disposition, ReceiptDisposition::Rejected);
        assert_eq!(
            receipt.rejections[0].code,
            platpulse_core::RejectionCode::ConflictingBoot
        );
        let security_events: i64 =
            sqlx::query_scalar("SELECT security_event_count FROM agents WHERE agent_id=$1")
                .bind(&agent_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(security_events, 1);
    }

    /// The Server allocates a revision only once every fence permits the
    /// declaration (ADR 0007): an exhausted range must not hide that the
    /// Report is older than the accepted one.
    #[tokio::test]
    pub(super) async fn an_exhausted_revision_does_not_mask_a_stale_report() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let body_a = v2_report_body(
            "0195f2a1-0221-4221-8221-000000000001",
            1,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6790"],
        );
        sqlx::query(
            "UPDATE agents SET last_inventory_revision = $1, inventory_sha256 = $2 WHERE agent_id = $3",
        )
        .bind(i64::MAX)
        .bind(declaration_fingerprint(&body_a))
        .bind(&agent_id)
        .execute(state.db().pool())
        .await
        .unwrap();
        submit_v2(&state, &agent_id, body_a).await;
        let later = v2_report_body(
            "0195f2a1-0221-4221-8221-000000000003",
            3,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6790"],
        );
        submit_v2(&state, &agent_id, later).await;

        let stale_and_changed = v2_report_body(
            "0195f2a1-0221-4221-8221-000000000002",
            2,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6791"],
        );
        let rejected = submit_v2(&state, &agent_id, stale_and_changed).await;
        assert_eq!(rejected.disposition, ReceiptDisposition::Rejected);
        assert_eq!(
            rejected.rejections[0].code,
            platpulse_core::RejectionCode::StaleReport
        );
    }

    /// Whole-Inventory validation also precedes allocation (ADR 0007): a
    /// declaration naming an unregistered Network is rejected for that, not
    /// for the revision it could never have been given.
    #[tokio::test]
    pub(super) async fn an_exhausted_revision_does_not_mask_an_unknown_network_key() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let body_a = v2_report_body(
            "0195f2a1-0222-4222-8222-000000000001",
            1,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6790"],
        );
        sqlx::query(
            "UPDATE agents SET last_inventory_revision = $1, inventory_sha256 = $2 WHERE agent_id = $3",
        )
        .bind(i64::MAX)
        .bind(declaration_fingerprint(&body_a))
        .bind(&agent_id)
        .execute(state.db().pool())
        .await
        .unwrap();
        submit_v2(&state, &agent_id, body_a).await;

        let mut unknown: serde_json::Value = serde_json::from_slice(&v2_report_body(
            "0195f2a1-0222-4222-8222-000000000002",
            2,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6790"],
        ))
        .unwrap();
        unknown["inventory"]["nodes"][0]["network_key"] = serde_json::json!("unregistered-net");
        let rejected = submit_v2(&state, &agent_id, serde_json::to_vec(&unknown).unwrap()).await;
        assert_eq!(rejected.disposition, ReceiptDisposition::Rejected);
        assert_eq!(
            rejected.rejections[0].code,
            platpulse_core::RejectionCode::NetworkKeyUnknown
        );
    }

    #[tokio::test]
    pub(super) async fn closing_then_drained_previous_atomically_rotates_boot_and_rejects_old_reports()
     {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut closing: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let old_boot = closing.boot_id;
        closing.report_sequence = 2;
        closing.report_id = "0195f2a1-0030-4030-8030-000000000030".parse().unwrap();
        closing.boot_transition = platpulse_core::BootTransition::Closing;
        submit(&state, &agent_id, serde_json::to_vec(&closing).unwrap()).await;

        let mut stale = closing.clone();
        stale.report_id = "0195f2a1-0031-4031-8031-000000000031".parse().unwrap();
        stale.report_sequence = 3;
        stale.boot_transition = platpulse_core::BootTransition::Continuing;
        let stale_receipt = submit(&state, &agent_id, serde_json::to_vec(&stale).unwrap()).await;
        assert_eq!(
            stale_receipt.rejections[0].code,
            platpulse_core::RejectionCode::StaleReport
        );

        let mut next = closing;
        next.boot_id = "0195f2a1-0032-4032-8032-000000000032".parse().unwrap();
        next.previous_boot_id = Some(old_boot);
        next.boot_transition = platpulse_core::BootTransition::DrainedPrevious;
        next.report_sequence = 1;
        next.report_id = "0195f2a1-0033-4033-8033-000000000033".parse().unwrap();
        let next_receipt = submit(&state, &agent_id, serde_json::to_vec(&next).unwrap()).await;
        assert_eq!(next_receipt.disposition, ReceiptDisposition::Accepted);

        let statuses = sqlx::query_as::<_, (String, String)>(
            "SELECT boot_id, status FROM agent_boots WHERE agent_id=$1 ORDER BY boot_id",
        )
        .bind(&agent_id)
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert_eq!(statuses.len(), 2);
        assert!(
            statuses
                .iter()
                .any(|(boot, status)| boot == &old_boot.to_string() && status == "closed")
        );
        assert!(
            statuses
                .iter()
                .any(|(boot, status)| boot == &next.boot_id.to_string() && status == "active")
        );
        let security_events: i64 =
            sqlx::query_scalar("SELECT security_event_count FROM agents WHERE agent_id=$1")
                .bind(&agent_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(security_events, 0);
    }

    // Issue #179: a manual repair (or a crash/fork window) can leave
    // `agents.active_boot_status = 'closed'` while the matching `agent_boots`
    // row is still `active`. The first report of the next Boot must close that
    // stale row inside the same transaction instead of hard-failing the
    // `agent_boots_one_active` upsert and answering a bare 503 forever.
    #[tokio::test]
    pub(super) async fn inconsistent_agents_boot_status_does_not_block_a_new_boot() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let first: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let old_boot = first.boot_id;
        submit(&state, &agent_id, serde_json::to_vec(&first).unwrap()).await;

        // Operator repair that only touched `agents`: the Boot row is stale.
        sqlx::query("UPDATE agents SET active_boot_status='closed' WHERE agent_id=$1")
            .bind(&agent_id)
            .execute(state.db().pool())
            .await
            .unwrap();

        let mut next = first.clone();
        next.boot_id = "0195f2a1-0094-4094-8094-000000000094".parse().unwrap();
        next.previous_boot_id = Some(old_boot);
        next.boot_transition = platpulse_core::BootTransition::DrainedPrevious;
        next.report_sequence = 1;
        next.report_id = "0195f2a1-0095-4095-8095-000000000095".parse().unwrap();
        let receipt = submit(&state, &agent_id, serde_json::to_vec(&next).unwrap()).await;
        assert_eq!(receipt.disposition, ReceiptDisposition::Accepted);

        let statuses = sqlx::query_as::<_, (String, String)>(
            "SELECT boot_id, status FROM agent_boots WHERE agent_id=$1 ORDER BY boot_id",
        )
        .bind(&agent_id)
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert_eq!(statuses.len(), 2);
        assert!(
            statuses
                .iter()
                .any(|(boot, status)| boot == &old_boot.to_string() && status == "closed")
        );
        assert!(
            statuses
                .iter()
                .any(|(boot, status)| boot == &next.boot_id.to_string() && status == "active")
        );
        let active: (Option<String>, String) = sqlx::query_as(
            "SELECT active_boot_id, active_boot_status FROM agents WHERE agent_id=$1",
        )
        .bind(&agent_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(
            active,
            (Some(next.boot_id.to_string()), "active".to_owned())
        );
    }

    // Issue #179: a database constraint failure during ingestion must not be
    // reported as a content-free `unavailable`; the operator needs a concrete
    // code to tell a constraint bug from a genuinely unavailable database.
    #[tokio::test]
    pub(super) async fn database_constraint_failures_are_not_reported_as_unavailable() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let failure = sqlx::query("INSERT INTO agents (agent_id, agent_epoch, active_boot_id, last_report_sequence, last_received_at, created_at, updated_at) VALUES ($1, 1, NULL, NULL, NULL, $2, $3)")
            .bind(&agent_id)
            .bind("2026-08-12T08:00:00Z")
            .bind("2026-08-12T08:00:00Z")
            .execute(state.db().pool())
            .await
            .unwrap_err();
        let response = storage_error("test-request", "test constraint", &failure);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "storage_conflict");
        assert_eq!(body["error"]["requestId"], "test-request");
    }

    // The same contract holds for the Inventory projection: a constraint the
    // Node relations break is a storage conflict, and nothing of the Report
    // commits.
    #[tokio::test]
    pub(super) async fn a_constraint_failure_in_the_inventory_projection_is_a_storage_conflict() {
        let (_dir, state, agent_id) = state_with_agent().await;
        // A first Report opens one Agent and one Network interval per Node, so
        // a single interval per Node breaks on the second.
        sqlx::query(
            "CREATE UNIQUE INDEX one_interval_per_node ON node_relationship_intervals (node_id)",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        let body =
            include_bytes!("../../../../platpulse-core/tests/fixtures/report_v1_minimal.json")
                .to_vec();
        let response = submit_response(&state, &agent_id, body).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "storage_conflict", "{body}");
        let receipts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM agent_report_receipts WHERE agent_id=$1")
                .bind(&agent_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(receipts, 0);
    }

    #[tokio::test]
    pub(super) async fn accepted_inventory_persists_observations_and_replay_is_exact() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let body =
            include_bytes!("../../../../platpulse-core/tests/fixtures/report_v1_minimal.json");
        let first = submit(&state, &agent_id, body.to_vec()).await;
        assert_eq!(first.disposition, ReceiptDisposition::Accepted);
        assert_eq!(first.inventory, Some(InventoryDisposition::Accepted));
        assert_eq!(first.nodes.len(), 1);
        let statuses: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM component_status")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert!(statuses >= 13);
        let memory: i64 = sqlx::query_scalar(
            "SELECT memory_used_bytes FROM current_host_observations WHERE agent_id = $1",
        )
        .bind(&agent_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(memory, 4_294_967_296);
        let replay = submit(&state, &agent_id, body.to_vec()).await;
        assert_eq!(replay, first);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_report_receipts")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    pub(super) async fn equal_revision_inventory_conflict_does_not_mutate_node_projection() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let original: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        submit(&state, &agent_id, serde_json::to_vec(&original).unwrap()).await;

        let mut conflict = original;
        conflict.report_sequence = 2;
        conflict.report_id = "0195f2a1-0013-4013-8013-000000000106".parse().unwrap();
        conflict.inventory.nodes[0].rpc_endpoint = "ws://127.0.0.1:6799".parse().unwrap();
        let receipt = submit(&state, &agent_id, serde_json::to_vec(&conflict).unwrap()).await;
        assert_eq!(receipt.disposition, ReceiptDisposition::Rejected);
        assert_eq!(
            receipt.rejections[0].code,
            platpulse_core::RejectionCode::InventoryRevisionConflict
        );

        let endpoint: String =
            sqlx::query_scalar("SELECT rpc_endpoint FROM nodes WHERE node_id=$1")
                .bind("0195f2a1-0014-4014-8014-000000000014")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(endpoint, "ws://127.0.0.1:6790");
    }

    #[tokio::test]
    pub(super) async fn equal_revision_inventory_conflict_records_durable_rejection_evidence() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let original: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        let accepted = submit(&state, &agent_id, serde_json::to_vec(&original).unwrap()).await;
        assert_eq!(accepted.disposition, ReceiptDisposition::Accepted);

        let mut conflict = original.clone();
        conflict.report_sequence = 2;
        conflict.report_id = "0195f2a1-0013-4013-8013-000000000120".parse().unwrap();
        conflict.inventory.nodes[0].rpc_endpoint = "ws://127.0.0.1:6799".parse().unwrap();
        let reported_revision = conflict.inventory.revision;
        let reported_sha256 = conflict.inventory.content_sha256();
        let receipt = submit(&state, &agent_id, serde_json::to_vec(&conflict).unwrap()).await;
        assert_eq!(receipt.disposition, ReceiptDisposition::Rejected);
        assert_eq!(
            receipt.rejections[0].code,
            platpulse_core::RejectionCode::InventoryRevisionConflict
        );

        // Issue #181: the refusal is durable Server evidence, not only a
        // decoded receipt body: the newest receipt names the deciding code
        // and the revision/hash the refused report declared.
        let (disposition, rejection_code, inventory_revision, inventory_sha256): (
            String,
            Option<String>,
            Option<i64>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT disposition, rejection_code, inventory_revision, inventory_sha256 FROM agent_report_receipts WHERE agent_id=$1 ORDER BY received_at DESC, report_sequence DESC LIMIT 1",
        )
        .bind(&agent_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(disposition, "rejected");
        assert_eq!(
            rejection_code.as_deref(),
            Some("inventory_revision_conflict")
        );
        assert_eq!(inventory_revision, Some(reported_revision as i64));
        assert_eq!(
            inventory_sha256.as_deref(),
            Some(reported_sha256.as_str()),
            "the refused report's declared Inventory hash must be recorded"
        );

        // Issue #181: a rejection writes no projection row, so the Admin
        // invalidation is the only signal an already-open Agent page gets. An
        // accepted report publishes node/peer/geo work but never scopes an
        // `agent` event, so this event can only come from the refusal.
        assert!(
            state
                .admin_realtime()
                .pending_events()
                .iter()
                .any(|event| event.wire_resource() == "agent"
                    && event.resource_id.as_deref() == Some(agent_id.as_str())),
            "a rejected report must invalidate the Admin view of its Agent"
        );
    }

    #[tokio::test]
    pub(super) async fn stale_inventory_revision_is_rejected_without_lifecycle_mutation() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut original: AgentReport = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        original.inventory.revision = 2;
        submit(&state, &agent_id, serde_json::to_vec(&original).unwrap()).await;
        let mut stale = original.clone();
        stale.report_sequence = 2;
        stale.report_id = "0195f2a1-0013-4013-8013-000000000101".parse().unwrap();
        stale.inventory.revision = 1;
        let response = handler(
            State(state.clone()),
            Extension(AgentAuthInfo {
                agent_id: agent_id.clone(),
                credential_id: "test".into(),
            }),
            Extension(RequestId(Arc::from("stale"))),
            Bytes::from(serde_json::to_vec(&stale).unwrap()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let receipt: ReportResponse =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(receipt.receipt.disposition, ReceiptDisposition::Rejected);
        assert_eq!(
            receipt.receipt.rejections[0].code,
            platpulse_core::RejectionCode::InventoryRevisionConflict
        );
        let lifecycle: String =
            sqlx::query_scalar("SELECT lifecycle FROM nodes WHERE node_id = $1")
                .bind("0195f2a1-0014-4014-8014-000000000014")
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(lifecycle, "active");
    }

    pub(super) fn v2_with_transition(
        body: Vec<u8>,
        transition: platpulse_core::BootTransition,
        previous_boot_id: Option<&str>,
    ) -> Vec<u8> {
        let mut report: AgentReport<InventoryDeclaration> = serde_json::from_slice(&body).unwrap();
        report.boot_transition = transition;
        report.previous_boot_id = previous_boot_id.map(|id| id.parse().expect("valid boot id"));
        serde_json::to_vec(&report).unwrap()
    }

    /// Issue #187: a Server that committed a receipt but lost the response
    /// returns the *original* receipt for the identical report identity and
    /// bytes, even after a newer declaration was accepted. Different bytes
    /// under the same identity are a conflict.
    #[tokio::test]
    pub(super) async fn v2_replay_returns_the_original_receipt_and_identity_conflict_is_rejected() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let first_body = v2_report_body(
            "0195f2a1-0200-4200-8200-000000000001",
            1,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6790"],
        );
        let first = submit_v2(&state, &agent_id, first_body.clone()).await;
        assert_eq!(first.disposition, ReceiptDisposition::Accepted);
        assert_eq!(v2_acceptance(&first).revision, 1);
        let first_fingerprint = v2_acceptance(&first).fingerprint;

        let second = submit_v2(
            &state,
            &agent_id,
            v2_report_body(
                "0195f2a1-0200-4200-8200-000000000002",
                2,
                1,
                V2_BOOT_ID,
                &["ws://127.0.0.1:6791"],
            ),
        )
        .await;
        let second_fingerprint = v2_acceptance(&second).fingerprint;
        assert_ne!(first_fingerprint, second_fingerprint);
        assert_eq!(accepted_inventory_revision(&state, &agent_id).await, 2);

        // The exact original bytes return the exact original receipt and move
        // nothing: no allocation, no projection, no revision change.
        let replayed = submit_v2(&state, &agent_id, first_body).await;
        assert_eq!(replayed, first, "the replay must be the original receipt");
        assert_eq!(accepted_inventory_revision(&state, &agent_id).await, 2);
        assert_eq!(
            accepted_inventory_fingerprint(&state, &agent_id)
                .await
                .as_deref(),
            Some(second_fingerprint.as_str()),
            "a replay must not move the accepted declaration back"
        );

        let tampered = v2_report_body(
            "0195f2a1-0200-4200-8200-000000000001",
            1,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6799"],
        );
        let (status, _body) = submit_v2_raw(&state, &agent_id, tampered).await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "same identity with different bytes must conflict"
        );
        assert_eq!(accepted_inventory_revision(&state, &agent_id).await, 2);
    }

    /// Issue #187: the existing Epoch/Boot/Report Sequence fences stay
    /// authoritative. A late, older, or competing report cannot allocate a new
    /// revision merely because its content differs, while a legitimate newer
    /// report that restores earlier content is still a new declaration change.
    #[tokio::test]
    pub(super) async fn v2_ordering_fences_refuse_late_reports_without_allocating() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let content_a = "ws://127.0.0.1:6790";
        let content_b = "ws://127.0.0.1:6791";
        let content_c = "ws://127.0.0.1:6792";

        let first = submit_v2(
            &state,
            &agent_id,
            v2_report_body(
                "0195f2a1-0210-4210-8210-000000000001",
                1,
                1,
                V2_BOOT_ID,
                &[content_a],
            ),
        )
        .await;
        assert_eq!(v2_acceptance(&first).revision, 1);
        let second = submit_v2(
            &state,
            &agent_id,
            v2_report_body(
                "0195f2a1-0210-4210-8210-000000000002",
                3,
                1,
                V2_BOOT_ID,
                &[content_b],
            ),
        )
        .await;
        assert_eq!(v2_acceptance(&second).revision, 2);
        let accepted_before = accepted_inventory_fingerprint(&state, &agent_id).await;
        assert_eq!(accepted_inventory_revision(&state, &agent_id).await, 2);

        // A late report with an unused but older sequence and new content is a
        // stale report: refused with no allocation.
        let stale = submit_v2(
            &state,
            &agent_id,
            v2_report_body(
                "0195f2a1-0210-4210-8210-000000000003",
                2,
                1,
                V2_BOOT_ID,
                &[content_c],
            ),
        )
        .await;
        assert_eq!(stale.disposition, ReceiptDisposition::Rejected);
        assert_eq!(
            stale.rejections[0].code,
            platpulse_core::RejectionCode::StaleReport
        );
        assert_eq!(accepted_inventory_revision(&state, &agent_id).await, 2);
        assert_eq!(
            accepted_inventory_fingerprint(&state, &agent_id).await,
            accepted_before
        );

        // A stale Epoch is refused before any allocation.
        let old_epoch = v2_report_body(
            "0195f2a1-0210-4210-8210-000000000004",
            4,
            0,
            V2_BOOT_ID,
            &[content_c],
        );
        assert_eq!(
            submit_v2(&state, &agent_id, old_epoch).await.disposition,
            ReceiptDisposition::Rejected
        );
        assert_eq!(accepted_inventory_revision(&state, &agent_id).await, 2);

        // A competing Boot is refused before any allocation.
        let competing_boot = v2_report_body(
            "0195f2a1-0210-4210-8210-000000000005",
            4,
            1,
            "0195f2a1-0212-4212-8212-000000000099",
            &[content_c],
        );
        assert_eq!(
            submit_v2(&state, &agent_id, competing_boot)
                .await
                .disposition,
            ReceiptDisposition::Rejected
        );
        assert_eq!(accepted_inventory_revision(&state, &agent_id).await, 2);

        // A legitimate newer report that restores earlier content is a new
        // declaration change, not a reuse of the historical revision.
        let restored = submit_v2(
            &state,
            &agent_id,
            v2_report_body(
                "0195f2a1-0210-4210-8210-000000000006",
                4,
                1,
                V2_BOOT_ID,
                &[content_a],
            ),
        )
        .await;
        assert_eq!(restored.disposition, ReceiptDisposition::Accepted);
        assert_eq!(v2_acceptance(&restored).revision, 3);
        assert_eq!(accepted_inventory_revision(&state, &agent_id).await, 3);
    }

    /// Issue #187: the revision stays within the positive signed 64-bit range.
    /// At the ceiling an unchanged declaration is still accepted and a change
    /// that must increment fails explicitly, never wrapping or resetting.
    #[tokio::test]
    pub(super) async fn v2_revision_exhaustion_rejects_only_a_required_increment() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let body_a = v2_report_body(
            "0195f2a1-0220-4220-8220-000000000001",
            1,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6790"],
        );
        let fingerprint_a = declaration_fingerprint(&body_a);
        sqlx::query(
            "UPDATE agents SET last_inventory_revision = $1, inventory_sha256 = $2 WHERE agent_id = $3",
        )
        .bind(i64::MAX)
        .bind(&fingerprint_a)
        .bind(&agent_id)
        .execute(state.db().pool())
        .await
        .unwrap();

        let unchanged = submit_v2(&state, &agent_id, body_a).await;
        assert_eq!(unchanged.disposition, ReceiptDisposition::Accepted);
        assert_eq!(
            unchanged.inventory.as_ref().unwrap().disposition,
            InventoryDisposition::Unchanged
        );
        assert_eq!(v2_acceptance(&unchanged).revision, i64::MAX as u64);
        assert_eq!(
            accepted_inventory_revision(&state, &agent_id).await,
            i64::MAX
        );

        let changed = v2_report_body(
            "0195f2a1-0220-4220-8220-000000000002",
            2,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6791"],
        );
        let rejected = submit_v2(&state, &agent_id, changed).await;
        assert_eq!(rejected.disposition, ReceiptDisposition::Rejected);
        assert_eq!(
            rejected.rejections[0].code,
            platpulse_core::RejectionCode::InventoryRevisionConflict
        );
        assert_eq!(
            accepted_inventory_revision(&state, &agent_id).await,
            i64::MAX,
            "exhaustion must keep the existing revision"
        );
        assert_eq!(
            accepted_inventory_fingerprint(&state, &agent_id)
                .await
                .as_deref(),
            Some(fingerprint_a.as_str()),
            "exhaustion must keep the existing fingerprint"
        );
    }

    /// Issue #187: declaration comparison and version allocation live in one
    /// authoritative transaction. Two concurrent declarations that occupy the
    /// same sequence cannot both allocate: exactly one commits revision 1 and
    /// the other is fenced out by the existing sequence barrier.
    #[tokio::test]
    pub(super) async fn concurrent_v2_ingestion_never_shares_or_duplicates_a_revision() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let left = v2_report_body(
            "0195f2a1-0230-4230-8230-000000000001",
            1,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6790"],
        );
        let right = v2_report_body(
            "0195f2a1-0230-4230-8230-000000000002",
            1,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6791"],
        );
        let (left_result, right_result) = tokio::join!(
            submit_v2_raw(&state, &agent_id, left),
            submit_v2_raw(&state, &agent_id, right),
        );
        let statuses = [left_result.0, right_result.0];
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == StatusCode::OK)
                .count(),
            1,
            "exactly one concurrent declaration may commit"
        );
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == StatusCode::CONFLICT)
                .count(),
            1,
            "the loser is refused by the sequence barrier"
        );
        assert_eq!(accepted_inventory_revision(&state, &agent_id).await, 1);
        let winner = if left_result.0 == StatusCode::OK {
            &left_result.1
        } else {
            &right_result.1
        };
        let receipt: ReportResponseV2 = serde_json::from_slice(winner).unwrap();
        assert_eq!(v2_acceptance(&receipt.receipt).revision, 1);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM agent_report_receipts WHERE agent_id = $1"
            )
            .bind(&agent_id)
            .fetch_one(state.db().pool())
            .await
            .unwrap(),
            1
        );
    }

    /// Issue #187: a failed write anywhere in the v2 receipt transaction rolls
    /// back allocation, projection, and receipt, and emits no post-commit
    /// invalidation. An injected trigger is the failure source.
    #[tokio::test]
    pub(super) async fn v2_receipt_failure_rolls_back_allocation_and_projection() {
        v2_write_failure_rolls_back_all_writes(
            "abort_v2_receipt",
            "BEFORE",
            "INSERT",
            "agent_report_receipts",
            "injected receipt failure",
        )
        .await;
    }

    #[tokio::test]
    pub(super) async fn v2_projection_failure_rolls_back_allocation_and_receipt() {
        v2_write_failure_rolls_back_all_writes(
            "abort_v2_projection",
            "BEFORE",
            "INSERT",
            "nodes",
            "injected projection failure",
        )
        .await;
    }

    #[tokio::test]
    pub(super) async fn v2_allocation_failure_rolls_back_projection_and_receipt() {
        v2_write_failure_rolls_back_all_writes(
            "abort_v2_allocation",
            "BEFORE",
            "UPDATE",
            "agents",
            "injected allocation failure",
        )
        .await;
    }

    /// Issue #187: the accepted revision, fingerprint, and exact receipt are
    /// durable. A Server restart must return the original receipt and must not
    /// recompute the accepted pair against the current state.
    #[tokio::test]
    pub(super) async fn v2_accepted_revision_and_exact_replay_survive_a_server_restart() {
        let (dir, state, agent_id) = state_with_agent().await;
        let body = v2_report_body(
            "0195f2a1-0250-4250-8250-000000000001",
            1,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6790"],
        );
        let first = submit_v2(&state, &agent_id, body.clone()).await;
        let fingerprint = v2_acceptance(&first).fingerprint;
        state.db().close().await;

        let database = crate::test_support::test_database_in(dir.path()).await;
        let auth = AuthConfig::development(
            load_pepper_file(&dir.path().join("pepper")).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        );
        let restarted = AppState::new(database, None, auth);
        assert_eq!(accepted_inventory_revision(&restarted, &agent_id).await, 1);
        assert_eq!(
            accepted_inventory_fingerprint(&restarted, &agent_id)
                .await
                .as_deref(),
            Some(fingerprint.as_str())
        );
        assert_eq!(submit_v2(&restarted, &agent_id, body).await, first);
    }

    /// Issue #187: the revision belongs to the Agent identity. A Boot rotation
    /// (Closing then DrainedPrevious) and an Owner-authorized Agent Recovery
    /// (epoch advance) preserve it; only a genuine content change increments it.
    #[tokio::test]
    pub(super) async fn v2_revision_survives_boot_rotation_and_agent_recovery() {
        let (dir, state, agent_id) = state_with_agent().await;
        let content_a = "ws://127.0.0.1:6790";
        let content_b = "ws://127.0.0.1:6791";
        let first = submit_v2(
            &state,
            &agent_id,
            v2_report_body(
                "0195f2a1-0260-4260-8260-000000000001",
                1,
                1,
                V2_BOOT_ID,
                &[content_a],
            ),
        )
        .await;
        assert_eq!(v2_acceptance(&first).revision, 1);

        let closing = v2_with_transition(
            v2_report_body(
                "0195f2a1-0260-4260-8260-000000000002",
                2,
                1,
                V2_BOOT_ID,
                &[content_a],
            ),
            platpulse_core::BootTransition::Closing,
            None,
        );
        assert_eq!(
            v2_acceptance(&submit_v2(&state, &agent_id, closing).await).revision,
            1
        );

        let rotated_boot = "0195f2a1-0262-4262-8262-000000000062";
        let drained = v2_with_transition(
            v2_report_body(
                "0195f2a1-0260-4260-8260-000000000003",
                1,
                1,
                rotated_boot,
                &[content_b],
            ),
            platpulse_core::BootTransition::DrainedPrevious,
            Some(V2_BOOT_ID),
        );
        assert_eq!(
            v2_acceptance(&submit_v2(&state, &agent_id, drained).await).revision,
            2
        );

        let unchanged_after_rotation = v2_report_body(
            "0195f2a1-0260-4260-8260-000000000004",
            2,
            1,
            rotated_boot,
            &[content_b],
        );
        assert_eq!(
            v2_acceptance(&submit_v2(&state, &agent_id, unchanged_after_rotation).await).revision,
            2
        );

        // Owner-authorized Agent Recovery runs through the real enrollment path:
        // it advances the Agent Epoch and rotates the credential without
        // touching the accepted Inventory Revision.
        let pepper = load_pepper_file(&dir.path().join("pepper")).unwrap();
        let token = create_recovery_token(
            state.db(),
            &pepper,
            None,
            &agent_id,
            RECOVERY_TOKEN_DEFAULT_LIFETIME,
        )
        .await
        .unwrap();
        let recovered_agent = recover(state.db(), &pepper, &token.token).await.unwrap();
        assert_eq!(recovered_agent.agent_id, agent_id);
        assert_eq!(recovered_agent.agent_epoch, 2);
        let recovered = v2_report_body(
            "0195f2a1-0260-4260-8260-000000000005",
            3,
            2,
            rotated_boot,
            &[content_b],
        );
        assert_eq!(
            v2_acceptance(&submit_v2(&state, &agent_id, recovered).await).revision,
            2
        );
        let changed = v2_report_body(
            "0195f2a1-0260-4260-8260-000000000006",
            4,
            2,
            rotated_boot,
            &[content_a],
        );
        assert_eq!(
            v2_acceptance(&submit_v2(&state, &agent_id, changed).await).revision,
            3
        );
        assert_eq!(accepted_inventory_revision(&state, &agent_id).await, 3);
    }

    /// Issue #187: the revision belongs to one Agent identity. A second Agent
    /// identity has its own independent sequence, so one Agent's declaration
    /// change never advances another's revision.
    #[tokio::test]
    pub(super) async fn v2_distinct_agent_identities_keep_independent_revisions() {
        let (_dir, state, first_agent) = state_with_agent().await;
        let second_agent = "0195f2a1-0011-4011-8011-000000000022";
        sqlx::query(
            "INSERT INTO agents (agent_id, agent_epoch, active_boot_id, last_report_sequence, last_received_at, created_at, updated_at) VALUES ($1, 1, NULL, NULL, NULL, $2, $3)",
        )
        .bind(second_agent)
        .bind("2026-08-12T08:00:00Z")
        .bind("2026-08-12T08:00:00Z")
        .execute(state.db().pool())
        .await
        .unwrap();

        let first_body = v2_report_body(
            "0195f2a1-0270-4270-8270-000000000001",
            1,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6790"],
        );
        let mut second_value: serde_json::Value = serde_json::from_slice(&v2_report_body(
            "0195f2a1-0270-4270-8270-000000000002",
            1,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6791"],
        ))
        .unwrap();
        second_value["agent_id"] = serde_json::json!(second_agent);
        let second_body = serde_json::to_vec(&second_value).unwrap();

        let first = submit_v2(&state, &first_agent, first_body).await;
        assert_eq!(v2_acceptance(&first).revision, 1);
        let second = submit_v2(&state, second_agent, second_body).await;
        assert_eq!(
            v2_acceptance(&second).revision,
            1,
            "a new Agent identity starts its own sequence"
        );

        // A content change for the first identity advances only its revision.
        let first_changed = v2_report_body(
            "0195f2a1-0270-4270-8270-000000000003",
            2,
            1,
            V2_BOOT_ID,
            &["ws://127.0.0.1:6799"],
        );
        assert_eq!(
            v2_acceptance(&submit_v2(&state, &first_agent, first_changed).await).revision,
            2
        );
    }

    #[tokio::test]
    async fn report_with_zero_capacity_disk_mount_ingests_and_does_not_abort_alert_sweep() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut raw: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        restamp_fixture(&mut raw, crate::auth::now_utc());
        raw["host"]["disk"]["latest"]["mounts"] = serde_json::json!([
            {
                "mount_path": "/sys/fs/fuse/connections",
                "total_bytes": 0,
                "used_bytes": 0
            }
        ]);

        let receipt = submit(&state, &agent_id, serde_json::to_vec(&raw).unwrap()).await;
        assert_eq!(
            receipt.disposition,
            platpulse_core::ReceiptDisposition::Accepted
        );

        crate::alerts::sweep(&state)
            .await
            .expect("alerts::sweep succeeds with a zero-capacity mount");
    }

    #[tokio::test]
    async fn resumed_cutover_refuses_new_v1_reports_after_restart() {
        let (dir, state, agent_id) = state_with_agent().await;
        sqlx::query(
            "INSERT INTO inventory_migration (singleton, protocol_major, preserved_revision, previous_sha256, fingerprint_sha256, converted_at) VALUES (1, 2, 1, 'prev-sha', 'fp-sha', '2026-10-20T00:00:00Z')",
        )
        .execute(state.db().pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inventory_cutover (singleton, state, resumed_at, checkpoint_manifest_sha256, conversion_manifest_sha256, agent_id, protocol_major, preserved_revision, previous_sha256, fingerprint_sha256) VALUES (1, 'resumed', '2026-10-20T00:05:00Z', 'cp-sha', 'conv-sha', $1, 2, 1, 'prev-sha', 'fp-sha')",
        )
        .bind(&agent_id)
        .execute(state.db().pool())
        .await
        .unwrap();

        state.db().pool().close().await;
        drop(state);
        let state = restart(&dir).await;
        assert_eq!(
            state.db().inventory_cutover(),
            crate::cutover::InventoryCutover::Resumed
        );

        let mut raw: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        restamp_fixture(&mut raw, crate::auth::now_utc());
        let response = submit_response(&state, &agent_id, serde_json::to_vec(&raw).unwrap()).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "report_not_replayable");
    }

    #[tokio::test]
    async fn clock_skew_i64_min_is_classified_unreliable_without_overflow() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut raw: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        restamp_fixture(&mut raw, crate::auth::now_utc());
        raw["host"]["clock_skew"]["latest"] = serde_json::json!(i64::MIN);

        let receipt = submit(&state, &agent_id, serde_json::to_vec(&raw).unwrap()).await;
        assert_eq!(
            receipt.disposition,
            platpulse_core::ReceiptDisposition::Accepted
        );
        let status: (i64, String) =
            sqlx::query_as("SELECT clock_skew_ms, clock_status FROM agents WHERE agent_id=$1")
                .bind(&agent_id)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(status, (i64::MIN, "clock_unreliable".to_owned()));
    }

    #[tokio::test]
    async fn invalid_boundary_fields_return_bad_request_instead_of_503() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut base: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        restamp_fixture(&mut base, crate::auth::now_utc());

        // Invalid shutdown_state
        let mut bad_shutdown = base.clone();
        bad_shutdown["host"]["spool"]["latest"]["shutdown_state"] =
            serde_json::json!("not_a_state");
        assert_eq!(
            submit_status(
                &state,
                &agent_id,
                serde_json::to_vec(&bad_shutdown).unwrap()
            )
            .await,
            StatusCode::BAD_REQUEST
        );

        // Duplicate mount_path
        let mut dup_mount = base.clone();
        let mount = serde_json::json!({
            "mount_path": "/",
            "total_bytes": 100,
            "used_bytes": 10
        });
        dup_mount["host"]["disk"]["latest"]["mounts"] = serde_json::json!([mount.clone(), mount]);
        assert_eq!(
            submit_status(&state, &agent_id, serde_json::to_vec(&dup_mount).unwrap()).await,
            StatusCode::BAD_REQUEST
        );

        // Duplicate rpc.namespaces and rpc.methods
        let mut dup_ns = base.clone();
        let ns = dup_ns["nodes"][0]["chain"]["rpc"]["latest"]["namespaces"][0].clone();
        dup_ns["nodes"][0]["chain"]["rpc"]["latest"]["namespaces"]
            .as_array_mut()
            .unwrap()
            .push(ns);
        assert_eq!(
            submit_status(&state, &agent_id, serde_json::to_vec(&dup_ns).unwrap()).await,
            StatusCode::BAD_REQUEST
        );

        let mut dup_method = base.clone();
        let method = dup_method["nodes"][0]["chain"]["rpc"]["latest"]["methods"][0].clone();
        dup_method["nodes"][0]["chain"]["rpc"]["latest"]["methods"]
            .as_array_mut()
            .unwrap()
            .push(method);
        assert_eq!(
            submit_status(&state, &agent_id, serde_json::to_vec(&dup_method).unwrap()).await,
            StatusCode::BAD_REQUEST
        );

        // Extreme component timestamp (9999-12-31T23:59:59Z)
        let mut extreme_ts = base.clone();
        extreme_ts["host"]["cpu_percent"]["attempted_at"] =
            serde_json::json!("9999-12-31T23:59:59Z");
        assert_eq!(
            submit_status(&state, &agent_id, serde_json::to_vec(&extreme_ts).unwrap()).await,
            StatusCode::BAD_REQUEST
        );

        // block_number == i64::MAX in canonical fixture
        let mut max_block: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_canonical.json"
        ))
        .unwrap();
        restamp_fixture(&mut max_block, crate::auth::now_utc());
        max_block["block_summaries"][0]["block_number"] = serde_json::json!(i64::MAX);
        assert_eq!(
            submit_status(&state, &agent_id, serde_json::to_vec(&max_block).unwrap()).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn report_with_peers_publishes_network_invalidation_once() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let mut raw: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../../platpulse-core/tests/fixtures/report_v1_minimal.json"
        ))
        .unwrap();
        restamp_fixture(&mut raw, crate::auth::now_utc());
        let observed = raw["generated_at"].clone();
        raw["nodes"][0]["chain"]["peers"] = serde_json::json!({
            "status": "ok",
            "attempted_at": observed,
            "latest_observed_at": observed,
            "state_revision": 1,
            "value_revision": 1,
            "latest": { "peers": [] }
        });
        let before = state.public_realtime().current_id();
        let receipt = submit(&state, &agent_id, serde_json::to_vec(&raw).unwrap()).await;
        assert_eq!(receipt.disposition, ReceiptDisposition::Accepted);
        let after = state.public_realtime().current_id();
        assert_eq!(
            after - before,
            2,
            "a single-network report with peers must publish Node and Network once each, not duplicate Network"
        );
    }

    #[tokio::test]
    #[cfg_attr(storage_postgres, ignore = "SQLite-only group commit")]
    async fn sqlite_group_commit_commits_concurrent_agents_in_shared_transaction_and_isolates_failure()
     {
        let (_dir, state, first_agent) = state_with_agent().await;
        let now_text = "2026-08-12T08:00:00Z";

        let mut agent_ids = vec![first_agent];
        for i in 1..9_usize {
            let agent_id = format!("0195f2a1-2000-4000-8000-{i:012}");
            sqlx::query(
                "INSERT INTO agents (agent_id, agent_epoch, active_boot_id, last_report_sequence, last_received_at, created_at, updated_at) VALUES ($1, 1, NULL, NULL, NULL, $2, $3)",
            )
            .bind(&agent_id)
            .bind(now_text)
            .bind(now_text)
            .execute(state.db().pool())
            .await
            .unwrap();
            agent_ids.push(agent_id);
        }

        let make_body = |idx: usize, report_id_suffix: usize, boot_id: &str, sequence: u64| {
            let node_id = format!("0195f2a1-3000-4000-8000-{idx:012}");
            let endpoint = format!("ws://127.0.0.1:{}", 6800 + idx);
            let mut val: serde_json::Value = serde_json::from_slice(&v2_report_body(
                &format!("0195f2a1-4000-4000-8000-{report_id_suffix:012}"),
                sequence,
                1,
                boot_id,
                &[&endpoint],
            ))
            .unwrap();
            val["agent_id"] = serde_json::json!(agent_ids[idx]);
            val["inventory"]["nodes"][0]["node_id"] = serde_json::json!(node_id);
            val["nodes"][0]["node_id"] = serde_json::json!(node_id);
            serde_json::to_vec(&val).unwrap()
        };

        // Seed agent 8 with boot A at sequence 1 so a concurrent report on the
        // same (agent, epoch, sequence) with a different report_id triggers
        // SequenceTaken inside the shared group-commit batch.
        let conflict_agent_idx = 8;
        let seed_receipt = submit_v2(
            &state,
            &agent_ids[conflict_agent_idx],
            make_body(conflict_agent_idx, 900, V2_BOOT_ID, 1),
        )
        .await;
        assert_eq!(seed_receipt.disposition, ReceiptDisposition::Accepted);

        state.report_group_commit().reset_stats();

        // Hold an exclusive SQLite write transaction briefly so the first
        // arriving report becomes the leader waiting on BEGIN IMMEDIATE while
        // the remaining 8 reports enqueue behind leader_lock and drain into
        // one shared batch once the lock is released.
        let hold_tx = crate::database::begin(state.db().pool()).await.unwrap();

        let mut handles = Vec::with_capacity(agent_ids.len());
        for (idx, agent_id) in agent_ids.iter().enumerate() {
            let st = state.clone();
            let agent = agent_id.clone();
            let body = if idx == conflict_agent_idx {
                make_body(idx, 901, V2_BOOT_ID, 1)
            } else {
                make_body(idx, 100 + idx, V2_BOOT_ID, 1)
            };
            handles.push(tokio::spawn(async move {
                let (status, bytes) = submit_v2_raw(&st, &agent, body).await;
                (idx, status, bytes)
            }));
        }

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        hold_tx.rollback().await.unwrap();

        let mut ok_count = 0_usize;
        let mut conflict_count = 0_usize;
        for handle in handles {
            let (idx, status, bytes) = handle.await.unwrap();
            if idx == conflict_agent_idx {
                assert_eq!(
                    status,
                    StatusCode::CONFLICT,
                    "conflicting sibling must return 409: {}",
                    String::from_utf8_lossy(&bytes)
                );
                let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(json["error"]["code"], "conflicting_boot");
                conflict_count += 1;
            } else {
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "valid sibling {idx} must commit despite conflicting sibling: {}",
                    String::from_utf8_lossy(&bytes)
                );
                let resp: ReportResponseV2 = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(resp.receipt.disposition, ReceiptDisposition::Accepted);
                ok_count += 1;
            }
        }
        assert_eq!((ok_count, conflict_count), (8, 1));

        let commits = state.report_group_commit().group_commits();
        let grouped = state.report_group_commit().grouped_reports();
        assert_eq!(grouped, 8, "all 8 valid reports must be durably committed");
        assert!(
            commits < grouped,
            "expected shared group commit batching (commits={commits}, grouped={grouped})"
        );

        let security_events: i64 =
            sqlx::query_scalar("SELECT security_event_count FROM agents WHERE agent_id = $1")
                .bind(&agent_ids[conflict_agent_idx])
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(
            security_events, 1,
            "conflicting sibling must record its security event without aborting neighbors"
        );
    }

    #[tokio::test]
    async fn ingestion_state_cache_serves_steady_state_and_rolls_back_cleanly_on_failure() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let make_report = |report_id: &str, sequence: u64, peer_id: &str| {
            let mut val: serde_json::Value = serde_json::from_slice(&v2_report_body(
                report_id,
                sequence,
                1,
                V2_BOOT_ID,
                &["ws://127.0.0.1:6790"],
            ))
            .unwrap();
            val["agent_id"] = serde_json::json!(agent_id);
            let obs = val["generated_at"].clone();
            val["nodes"][0]["chain"]["peers"] = serde_json::json!({
                "status": "ok",
                "attempted_at": obs,
                "latest_observed_at": obs,
                "state_revision": sequence,
                "value_revision": sequence,
                "latest": {
                    "peers": [{
                        "peer_id": peer_id,
                        "remote_ip": "203.0.113.5",
                        "direction": "inbound",
                        "trusted": true,
                        "static_peer": false,
                        "consensus_peer": false,
                        "client_name": "PlatON/v1.4.0",
                        "caps": ["cbft/1"],
                        "cbft_protocol_version": 1,
                        "cbft_highest_qc_block": 100,
                        "cbft_locked_block": 99,
                        "cbft_commit_block": 98
                    }]
                }
            });
            serde_json::to_vec(&val).unwrap()
        };

        // 1. Accepted report populates cache.
        let r1 = submit_v2(
            &state,
            &agent_id,
            make_report("0195f2a1-5000-4000-8000-000000000001", 1, "peer-a"),
        )
        .await;
        assert_eq!(r1.disposition, ReceiptDisposition::Accepted);
        assert!(state.ingestion_cache().get_peers(V2_NODE_A).is_some());
        assert!(state.ingestion_cache().get_rpc(V2_NODE_A).is_some());

        // 2. Conflicting/rolled-back report must NOT pollute the cache.
        let (status, _) = submit_v2_raw(
            &state,
            &agent_id,
            make_report("0195f2a1-5000-4000-8000-000000000002", 1, "peer-bad"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let cached = state.ingestion_cache().get_peers(V2_NODE_A).unwrap();
        assert_eq!(cached.stored.peer_count(), 1);
        assert!(cached.stored.contains_peer("peer-a"));
        assert!(!cached.stored.contains_peer("peer-bad"));

        // 3. invalidate_node clears cache and next accepted report reloads it.
        state.ingestion_cache().invalidate_node(V2_NODE_A);
        assert!(state.ingestion_cache().get_peers(V2_NODE_A).is_none());
        let r2 = submit_v2(
            &state,
            &agent_id,
            make_report("0195f2a1-5000-4000-8000-000000000003", 2, "peer-b"),
        )
        .await;
        assert_eq!(r2.disposition, ReceiptDisposition::Accepted);
        let reloaded = state.ingestion_cache().get_peers(V2_NODE_A).unwrap();
        assert!(reloaded.stored.contains_peer("peer-b"));
        assert!(!reloaded.stored.contains_peer("peer-a"));
    }

    #[tokio::test]
    async fn phase5_metric_state_and_alert_caches_stay_consistent_across_steady_state_and_rollback()
    {
        let (_dir, state, agent_id) = state_with_agent().await;
        let make_report = |report_id: &str, sequence: u64, offset_secs: i64| {
            let mut val: serde_json::Value = serde_json::from_slice(&v2_report_body(
                report_id,
                sequence,
                1,
                V2_BOOT_ID,
                &["ws://127.0.0.1:6790"],
            ))
            .unwrap();
            restamp_fixture(
                &mut val,
                crate::auth::now_utc() + time::Duration::seconds(offset_secs),
            );
            val["agent_id"] = serde_json::json!(agent_id);
            serde_json::to_vec(&val).unwrap()
        };

        // 1. Two accepted forward reports populate host/node metrics, state history, and alert state caches.
        let r1 = submit_v2(
            &state,
            &agent_id,
            make_report("0195f2a1-6000-4000-8000-000000000001", 1, -20),
        )
        .await;
        assert_eq!(r1.disposition, ReceiptDisposition::Accepted);
        let r2 = submit_v2(
            &state,
            &agent_id,
            make_report("0195f2a1-6000-4000-8000-000000000002", 2, -10),
        )
        .await;
        assert_eq!(r2.disposition, ReceiptDisposition::Accepted);
        assert!(
            state
                .ingestion_cache()
                .get_host_metrics(&agent_id)
                .is_some()
        );
        assert!(
            state
                .ingestion_cache()
                .get_node_metrics(V2_NODE_A)
                .is_some()
        );
        assert!(
            state
                .ingestion_cache()
                .get_alert_states(V2_NODE_A)
                .is_some()
        );
        let host_hw_before = state.ingestion_cache().get_host_metrics(&agent_id).unwrap();

        // 2. Conflicting/rolled-back report leaves caches unchanged.
        let (status, _) = submit_v2_raw(
            &state,
            &agent_id,
            make_report("0195f2a1-6000-4000-8000-000000000003", 2, -5),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let host_hw_after = state.ingestion_cache().get_host_metrics(&agent_id).unwrap();
        assert!(std::sync::Arc::ptr_eq(&host_hw_before, &host_hw_after));

        // 3. clear_alert_states and invalidate_node clear cleanly and next report succeeds.
        state.ingestion_cache().clear_alert_states();
        assert!(
            state
                .ingestion_cache()
                .get_alert_states(V2_NODE_A)
                .is_none()
        );
        state.ingestion_cache().invalidate_node(V2_NODE_A);
        assert!(
            state
                .ingestion_cache()
                .get_node_metrics(V2_NODE_A)
                .is_none()
        );
        let r3 = submit_v2(
            &state,
            &agent_id,
            make_report("0195f2a1-6000-4000-8000-000000000004", 3, 0),
        )
        .await;
        assert_eq!(r3.disposition, ReceiptDisposition::Accepted);
        assert!(
            state
                .ingestion_cache()
                .get_node_metrics(V2_NODE_A)
                .is_some()
        );
        assert!(
            state
                .ingestion_cache()
                .get_alert_states(V2_NODE_A)
                .is_some()
        );
    }

    #[tokio::test]
    async fn phase6_block_and_relation_caches_invalidate_on_rollback_and_compaction() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let make_block_report = |report_id: &str, sequence: u64, height: u64, offset_secs: i64| {
            let mut val: serde_json::Value = serde_json::from_slice(&v2_report_body(
                report_id,
                sequence,
                1,
                V2_BOOT_ID,
                &["ws://127.0.0.1:6790"],
            ))
            .unwrap();
            let now = crate::auth::now_utc() + time::Duration::seconds(offset_secs);
            restamp_fixture(&mut val, now);
            val["agent_id"] = serde_json::json!(agent_id);
            val["block_summaries"] = serde_json::json!([{
                "node_id": V2_NODE_A,
                "network_identity": {
                    "genesis_hash": "0x0000000000000000000000000000000000000000000000000000000000000001",
                    "chain_id": 210425,
                    "p2p_network_id": 210425,
                    "address_hrp": "lat"
                },
                "block_number": height,
                "block_hash": format!("0x{height:064x}"),
                "parent_hash": format!("0x{:064x}", height - 1),
                "block_timestamp_ms": (now.unix_timestamp() * 1000),
                "observed_at": crate::auth::format_rfc3339(now),
                "transaction_count": 3,
                "block_interval_ms": 1000,
                "source": "subscription",
                "attribution": {
                    "coinbase": "0x1111111111111111111111111111111111111111",
                    "seal_signer_match": "other",
                    "protocol_proposer": { "kind": "unknown" },
                    "attribution_reason": "test"
                }
            }]);
            serde_json::to_vec(&val).unwrap()
        };

        // 1. Two sequential accepted block reports populate relation & block caches.
        let r1 = submit_v2(
            &state,
            &agent_id,
            make_block_report("0195f2a1-7000-4000-8000-000000000001", 1, 100, -10),
        )
        .await;
        assert_eq!(r1.disposition, ReceiptDisposition::Accepted);
        let r2 = submit_v2(
            &state,
            &agent_id,
            make_block_report("0195f2a1-7000-4000-8000-000000000002", 2, 101, -5),
        )
        .await;
        assert_eq!(r2.disposition, ReceiptDisposition::Accepted);
        assert_eq!(
            state.ingestion_cache().get_relation(V2_NODE_A),
            Some((agent_id.clone(), "platon-mainnet".to_owned()))
        );
        let block_before = state.ingestion_cache().get_block_state(V2_NODE_A).unwrap();
        assert_eq!(block_before.has_open_gaps, Some(false));
        assert_eq!(
            block_before.last_accepted_block.as_ref().map(|b| b.0),
            Some(101)
        );
        assert_eq!(
            block_before.latest_covered.map(|(_, f, l)| (f, l)),
            Some((100, 101))
        );

        // 2. Conflicting/rolled-back report must not mutate cached block state.
        let (status, _) = submit_v2_raw(
            &state,
            &agent_id,
            make_block_report("0195f2a1-7000-4000-8000-000000000003", 2, 102, -2),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let block_after = state.ingestion_cache().get_block_state(V2_NODE_A).unwrap();
        assert!(std::sync::Arc::ptr_eq(&block_before, &block_after));

        // 3. clear_block_states clears block cache while keeping relations intact.
        state.ingestion_cache().clear_block_states();
        assert!(state.ingestion_cache().get_block_state(V2_NODE_A).is_none());
        assert!(state.ingestion_cache().get_relation(V2_NODE_A).is_some());

        // 4. Subsequent contiguous report succeeds and repopulates block cache.
        let r3 = submit_v2(
            &state,
            &agent_id,
            make_block_report("0195f2a1-7000-4000-8000-000000000004", 3, 102, 0),
        )
        .await;
        assert_eq!(r3.disposition, ReceiptDisposition::Accepted);
        let block_reloaded = state.ingestion_cache().get_block_state(V2_NODE_A).unwrap();
        assert_eq!(
            block_reloaded.last_accepted_block.as_ref().map(|b| b.0),
            Some(102)
        );
        assert_eq!(
            block_reloaded.latest_covered.map(|(_, f, l)| (f, l)),
            Some((100, 102))
        );
    }

    #[tokio::test]
    async fn phase7_full_ok_component_fast_path_matches_partial_fallback() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let make_full_ok = |report_id: &str, sequence: u64, offset_secs: i64| {
            let mut val: serde_json::Value = serde_json::from_slice(&v2_report_body(
                report_id,
                sequence,
                1,
                V2_BOOT_ID,
                &["ws://127.0.0.1:6790"],
            ))
            .unwrap();
            let now = crate::auth::now_utc() + time::Duration::seconds(offset_secs);
            restamp_fixture(&mut val, now);
            let obs = crate::auth::format_rfc3339(now);
            val["agent_id"] = serde_json::json!(agent_id);
            val["nodes"][0]["data_directory_size_bytes"] = serde_json::json!({
                "status": "ok",
                "attempted_at": obs,
                "latest_observed_at": obs,
                "state_revision": sequence,
                "value_revision": sequence,
                "latest": 1000
            });
            val["nodes"][0]["data_directory_capacity_bytes"] = serde_json::json!({
                "status": "ok",
                "attempted_at": obs,
                "latest_observed_at": obs,
                "state_revision": sequence,
                "value_revision": sequence,
                "latest": 4000
            });
            val["nodes"][0]["chain"]["peers"] = serde_json::json!({
                "status": "ok",
                "attempted_at": obs,
                "latest_observed_at": obs,
                "state_revision": sequence,
                "value_revision": sequence,
                "latest": { "peers": [] }
            });
            serde_json::to_vec(&val).unwrap()
        };

        // First full-ok report seeds component_status; second exercises the
        // lightweight peers-only fast path and must keep peer presence baseline.
        let r1 = submit_v2(
            &state,
            &agent_id,
            make_full_ok("0195f2a1-8000-4000-8000-000000000001", 1, -10),
        )
        .await;
        assert_eq!(r1.disposition, ReceiptDisposition::Accepted);
        let r2 = submit_v2(
            &state,
            &agent_id,
            make_full_ok("0195f2a1-8000-4000-8000-000000000002", 2, -5),
        )
        .await;
        assert_eq!(r2.disposition, ReceiptDisposition::Accepted);

        let peers_state: String = sqlx::query_scalar(
            "SELECT state FROM component_status WHERE node_id = $1 AND component_key = 'peers'",
        )
        .bind(V2_NODE_A)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(peers_state, "ok");

        // Alert rule state for node.rpc_unreachable must stay normal/known.
        let rpc_alert: (String, String) = sqlx::query_as(
            "SELECT state, input_kind FROM alert_rule_state WHERE rule_key = 'node.rpc_unreachable' AND subject_key = $1",
        )
        .bind(V2_NODE_A)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(rpc_alert, ("normal".to_owned(), "known".to_owned()));
    }

    #[tokio::test]
    async fn phase7_block_identity_collision_and_mount_cache_stay_exact() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let make_report = |report_id: &str,
                           sequence: u64,
                           height: u64,
                           hash_char: char,
                           mounts: serde_json::Value,
                           offset_secs: i64| {
            let mut val: serde_json::Value = serde_json::from_slice(&v2_report_body(
                report_id,
                sequence,
                1,
                V2_BOOT_ID,
                &["ws://127.0.0.1:6790"],
            ))
            .unwrap();
            let now = crate::auth::now_utc() + time::Duration::seconds(offset_secs);
            restamp_fixture(&mut val, now);
            val["agent_id"] = serde_json::json!(agent_id);
            val["host"]["disk"]["latest"]["mounts"] = mounts;
            val["block_summaries"] = serde_json::json!([{
                "node_id": V2_NODE_A,
                "network_identity": {
                    "genesis_hash": "0x0000000000000000000000000000000000000000000000000000000000000001",
                    "chain_id": 210425,
                    "p2p_network_id": 210425,
                    "address_hrp": "lat"
                },
                "block_number": height,
                "block_hash": format!("0x{}", hash_char.to_string().repeat(64)),
                "parent_hash": format!("0x{:064x}", height - 1),
                "block_timestamp_ms": (now.unix_timestamp() * 1000),
                "observed_at": crate::auth::format_rfc3339(now),
                "transaction_count": 2,
                "block_interval_ms": 1000,
                "source": "subscription",
                "attribution": {
                    "coinbase": "0x1111111111111111111111111111111111111111",
                    "seal_signer_match": "other",
                    "protocol_proposer": { "kind": "unknown" },
                    "attribution_reason": "test"
                }
            }]);
            serde_json::to_vec(&val).unwrap()
        };

        // 1. Seed height 500 with hash 'a' and mount "/".
        let r1 = submit_v2(
            &state,
            &agent_id,
            make_report(
                "0195f2a1-9000-4000-8000-000000000001",
                1,
                500,
                'a',
                serde_json::json!([{ "mount_path": "/", "total_bytes": 1000, "used_bytes": 100 }]),
                -15,
            ),
        )
        .await;
        assert_eq!(r1.disposition, ReceiptDisposition::Accepted);

        // 2. Same mount path hits upsert fast path and updates used_bytes.
        let r2 = submit_v2(
            &state,
            &agent_id,
            make_report(
                "0195f2a1-9000-4000-8000-000000000002",
                2,
                501,
                'b',
                serde_json::json!([{ "mount_path": "/", "total_bytes": 1000, "used_bytes": 250 }]),
                -10,
            ),
        )
        .await;
        assert_eq!(r2.disposition, ReceiptDisposition::Accepted);
        let used: i64 = sqlx::query_scalar(
            "SELECT used_bytes FROM current_host_disk_mounts WHERE agent_id = $1 AND mount_path = '/'",
        )
        .bind(&agent_id)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(used, 250);

        // 3. Changing mount set replaces "/" with "/data" cleanly via DELETE+INSERT.
        let r3 = submit_v2(
            &state,
            &agent_id,
            make_report(
                "0195f2a1-9000-4000-8000-000000000003",
                3,
                502,
                'c',
                serde_json::json!([{ "mount_path": "/data", "total_bytes": 2000, "used_bytes": 300 }]),
                -5,
            ),
        )
        .await;
        assert_eq!(r3.disposition, ReceiptDisposition::Accepted);
        let mounts: Vec<String> = sqlx::query_scalar(
            "SELECT mount_path FROM current_host_disk_mounts WHERE agent_id = $1 ORDER BY mount_path",
        )
        .bind(&agent_id)
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert_eq!(mounts, vec!["/data".to_owned()]);

        // 4. Conflicting hash on height 500 (lowered HWM directly) still catches
        // ChainDivergence via ON CONFLICT DO NOTHING RETURNING fallback.
        sqlx::query(
            "UPDATE block_history_state SET historical_high_watermark = 499 WHERE node_id = $1",
        )
        .bind(V2_NODE_A)
        .execute(state.db().pool())
        .await
        .unwrap();
        let r4 = submit_v2(
            &state,
            &agent_id,
            make_report(
                "0195f2a1-9000-4000-8000-000000000004",
                4,
                500,
                'f',
                serde_json::json!([{ "mount_path": "/data", "total_bytes": 2000, "used_bytes": 300 }]),
                0,
            ),
        )
        .await;
        assert_eq!(
            r4.samples[0].disposition,
            SampleDispositionKind::TerminalRejected
        );
        let div_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chain_divergence_observations WHERE node_id = $1 AND height = 500",
        )
        .bind(V2_NODE_A)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(div_count, 1);
    }

    #[tokio::test]
    async fn phase8_network_head_cache_tracks_multi_agent_heads_and_invalidates_on_purge_and_retire()
     {
        let (_dir, state, agent_a) = state_with_agent().await;
        let agent_b = "0195f2a1-0022-4022-8022-000000000022".to_owned();
        sqlx::query("INSERT INTO agents (agent_id, agent_epoch, active_boot_id, last_report_sequence, last_received_at, created_at, updated_at) VALUES ($1, 1, NULL, NULL, NULL, $2, $3)")
            .bind(&agent_b)
            .bind("2026-08-12T08:00:00Z")
            .bind("2026-08-12T08:00:00Z")
            .execute(state.db().pool())
            .await
            .unwrap();
        let node_b = "0195f2a1-0000-4000-8000-0000000000b2";
        let now = crate::auth::now_utc();
        let make_single = |agent_id: &str,
                           node_id: &str,
                           report_id: &str,
                           seq: u64,
                           height: u64,
                           offset_secs: i64,
                           with_node: bool| {
            let ts = crate::auth::format_rfc3339(now + time::Duration::seconds(offset_secs));
            let inv_nodes = if with_node {
                serde_json::json!([{
                    "node_id": node_id,
                    "display_name": "Node",
                    "network_key": "platon-mainnet",
                    "rpc_endpoint": "ws://127.0.0.1:6790"
                }])
            } else {
                serde_json::json!([])
            };
            let obs_nodes = if with_node {
                serde_json::json!([{
                    "node_id": node_id,
                    "process": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                        "latest": { "pid": 1, "started_at": "2026-01-01T00:00:00Z", "cpu_percent": 1.0, "memory_bytes": 1024, "uptime_ms": 1000 } },
                    "chain": {
                        "rpc": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "client_version": "PlatON/v1.4.0", "namespaces": ["platon"], "methods": ["platon_blockNumber"] } },
                        "sync": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "syncing": false, "current_block": height, "highest_block": height, "pulled_states": 0, "known_states": 0 } },
                        "consensus": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "epoch": 1, "view_number": 1, "validator": true, "highest_qc_block": height, "highest_lock_block": height, "highest_commit_block": height } },
                        "network_identity": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": 1, "value_revision": 1,
                            "latest": { "genesis_hash": "0x0000000000000000000000000000000000000000000000000000000000000001", "chain_id": 210425, "p2p_network_id": 210425, "address_hrp": "lat" } },
                        "static_metadata": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": 1, "value_revision": 1,
                            "latest": { "node_key_fingerprint": "0x0000000000000000000000000000000000000000", "enode": "enode://00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001@127.0.0.1:16789" } }
                    }
                }])
            } else {
                serde_json::json!([])
            };
            let val = serde_json::json!({
                "protocol_version": 2,
                "agent_id": agent_id,
                "agent_epoch": 1,
                "boot_id": "0195f2a1-0000-4000-8000-000000000099",
                "boot_transition": "continuing",
                "report_sequence": seq,
                "report_id": report_id,
                "generated_at": ts,
                "agent_version": "0.2.2",
                "agent_capabilities": ["block_summary"],
                "inventory": { "nodes": inv_nodes },
                "host": {
                    "cpu_percent": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": 1.0 },
                    "memory": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "total_bytes": 1000, "used_bytes": 100 } },
                    "load": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "load1": 0.1, "load5": 0.1, "load15": 0.1 } },
                    "disk": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "mounts": [{ "mount_path": "/", "total_bytes": 1000, "used_bytes": 100 }] } },
                    "network_throughput": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "rx_bytes_per_sec": 1, "tx_bytes_per_sec": 1 } },
                    "clock_skew": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": 0 },
                    "spool": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "queued_bytes": 0, "queued_reports": 0, "oldest_queued_age_ms": 0, "dropped_reports": 0, "dropped_samples": 0 } }
                },
                "nodes": obs_nodes,
                "block_summaries": [],
                "history_gaps": []
            });
            serde_json::to_vec(&val).unwrap()
        };

        let read_ref = |state: AppState| async move {
            sqlx::query_as::<_, (Option<i64>, String, i64, Option<String>)>(
                "SELECT block_number, confidence, eligible_source_count, contributing_node_id FROM network_reference_heads WHERE network_key = 'platon-mainnet'",
            )
            .fetch_one(state.db().pool())
            .await
            .unwrap()
        };

        assert_eq!(
            submit_v2(
                &state,
                &agent_a,
                make_single(
                    &agent_a,
                    V2_NODE_A,
                    "0195f2a1-9100-4000-8000-000000000001",
                    1,
                    100,
                    -10,
                    true
                )
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        assert_eq!(
            read_ref(state.clone()).await,
            (Some(100), "low".to_owned(), 1, Some(V2_NODE_A.to_owned()))
        );

        // Agent B joins at height 150 -> overtakes Agent A and confidence becomes high.
        assert_eq!(
            submit_v2(
                &state,
                &agent_b,
                make_single(
                    &agent_b,
                    node_b,
                    "0195f2a1-9100-4000-8000-000000000002",
                    1,
                    150,
                    -8,
                    true
                )
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        assert_eq!(
            read_ref(state.clone()).await,
            (Some(150), "high".to_owned(), 2, Some(node_b.to_owned()))
        );

        // Agent A overtakes Agent B on the cached SQLite path.
        assert_eq!(
            submit_v2(
                &state,
                &agent_a,
                make_single(
                    &agent_a,
                    V2_NODE_A,
                    "0195f2a1-9100-4000-8000-000000000003",
                    2,
                    200,
                    -6,
                    true
                )
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        assert_eq!(
            read_ref(state.clone()).await,
            (Some(200), "high".to_owned(), 2, Some(V2_NODE_A.to_owned()))
        );

        // Retiring Node A (inventory change) drops it from reference head computation.
        assert_eq!(
            submit_v2(
                &state,
                &agent_a,
                make_single(
                    &agent_a,
                    V2_NODE_A,
                    "0195f2a1-9100-4000-8000-000000000004",
                    3,
                    250,
                    -4,
                    false
                )
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        assert_eq!(
            submit_v2(
                &state,
                &agent_b,
                make_single(
                    &agent_b,
                    node_b,
                    "0195f2a1-9100-4000-8000-000000000005",
                    2,
                    160,
                    -2,
                    true
                )
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        assert_eq!(
            read_ref(state.clone()).await,
            (Some(160), "low".to_owned(), 1, Some(node_b.to_owned()))
        );

        // Invalidating a purged Node clears cached network heads immediately
        // (SQLite populates the in-memory network head cache; PostgreSQL reads
        // directly from the database under its row lock).
        if !cfg!(storage_postgres) {
            assert!(
                state
                    .ingestion_cache()
                    .get_network_heads("platon-mainnet")
                    .is_some()
            );
        }
        state.ingestion_cache().invalidate_node(node_b);
        assert!(
            state
                .ingestion_cache()
                .get_network_heads("platon-mainnet")
                .is_none()
        );
    }

    #[tokio::test]
    async fn phase8_alert_rule_cache_invalidates_on_admin_rule_and_override_changes() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let now = crate::auth::now_utc();
        let make_rep = |report_id: &str, seq: u64, offset_secs: i64| {
            let ts = crate::auth::format_rfc3339(now + time::Duration::seconds(offset_secs));
            let val = serde_json::json!({
                "protocol_version": 2,
                "agent_id": agent_id,
                "agent_epoch": 1,
                "boot_id": "0195f2a1-0000-4000-8000-000000000088",
                "boot_transition": "continuing",
                "report_sequence": seq,
                "report_id": report_id,
                "generated_at": ts,
                "agent_version": "0.2.2",
                "agent_capabilities": ["block_summary"],
                "inventory": { "nodes": [{
                    "node_id": V2_NODE_A,
                    "display_name": "Node A",
                    "network_key": "platon-mainnet",
                    "rpc_endpoint": "ws://127.0.0.1:6790"
                }] },
                "host": {
                    "cpu_percent": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": 1.0 },
                    "memory": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "total_bytes": 1000, "used_bytes": 100 } },
                    "load": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "load1": 0.1, "load5": 0.1, "load15": 0.1 } },
                    "disk": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "mounts": [{ "mount_path": "/", "total_bytes": 1000, "used_bytes": 100 }] } },
                    "network_throughput": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "rx_bytes_per_sec": 1, "tx_bytes_per_sec": 1 } },
                    "clock_skew": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": 0 },
                    "spool": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "queued_bytes": 0, "queued_reports": 0, "oldest_queued_age_ms": 0, "dropped_reports": 0, "dropped_samples": 0 } }
                },
                "nodes": [{
                    "node_id": V2_NODE_A,
                    "process": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                        "latest": { "pid": 1, "started_at": "2026-01-01T00:00:00Z", "cpu_percent": 1.0, "memory_bytes": 1024, "uptime_ms": 1000 } },
                    "chain": {
                        "rpc": { "status": "error", "attempted_at": ts, "error": { "code": "timeout", "message": "boom" }, "state_revision": seq, "value_revision": 0 },
                        "sync": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "syncing": false, "current_block": 100, "highest_block": 100, "pulled_states": 0, "known_states": 0 } },
                        "consensus": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "epoch": 1, "view_number": 1, "validator": true, "highest_qc_block": 100, "highest_lock_block": 100, "highest_commit_block": 100 } },
                        "network_identity": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": 1, "value_revision": 1,
                            "latest": { "genesis_hash": "0x0000000000000000000000000000000000000000000000000000000000000001", "chain_id": 210425, "p2p_network_id": 210425, "address_hrp": "lat" } },
                        "static_metadata": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": 1, "value_revision": 1,
                            "latest": { "node_key_fingerprint": "0x0000000000000000000000000000000000000000", "enode": "enode://00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001@127.0.0.1:16789" } }
                    }
                }],
                "block_summaries": [],
                "history_gaps": []
            });
            serde_json::to_vec(&val).unwrap()
        };

        assert_eq!(
            submit_v2(
                &state,
                &agent_id,
                make_rep("0195f2a1-9200-4000-8000-000000000001", 1, -10)
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        assert!(state.ingestion_cache().get_alert_rules().is_some());
        assert!(state.ingestion_cache().get_alert_overrides().is_some());

        // Disable rule via DB and clear cache via clear_alert_states (same hook as alerts_admin).
        let before_eval: String = sqlx::query_scalar(
            "SELECT last_evaluated_at FROM alert_rule_state WHERE rule_key = 'node.rpc_unreachable' AND subject_key = $1",
        )
        .bind(V2_NODE_A)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        sqlx::query("UPDATE alert_rules SET enabled = 0 WHERE rule_key = 'node.rpc_unreachable'")
            .execute(state.db().pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO alert_rule_overrides (rule_key, scope_kind, scope_value, enabled, severity, condition_json, created_at, updated_at) VALUES ('node.rpc_unreachable', 'node', $1, 0, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(V2_NODE_A)
        .execute(state.db().pool())
        .await
        .unwrap();
        state.ingestion_cache().clear_alert_states();
        assert!(state.ingestion_cache().get_alert_rules().is_none());
        assert!(state.ingestion_cache().get_alert_overrides().is_none());

        assert_eq!(
            submit_v2(
                &state,
                &agent_id,
                make_rep("0195f2a1-9200-4000-8000-000000000002", 2, -2)
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        let after_eval: String = sqlx::query_scalar(
            "SELECT last_evaluated_at FROM alert_rule_state WHERE rule_key = 'node.rpc_unreachable' AND subject_key = $1",
        )
        .bind(V2_NODE_A)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!(after_eval, before_eval);
        assert!(state.ingestion_cache().get_alert_rules().is_some());
        assert_eq!(
            state.ingestion_cache().get_alert_overrides().unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn phase9_unified_peer_projection_and_cached_peers_baseline_stay_exact() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let now = crate::auth::now_utc();
        let make_peer = |id: &str, direction: &str, qc: u64, caps: &[&str]| {
            serde_json::json!({
                "peer_id": id,
                "remote_ip": "203.0.113.4",
                "direction": direction,
                "trusted": true,
                "static_peer": false,
                "consensus_peer": true,
                "client_name": "PlatON/v1.5.1",
                "caps": caps,
                "cbft_protocol_version": 1,
                "cbft_highest_qc_block": qc,
                "cbft_locked_block": qc.saturating_sub(1),
                "cbft_commit_block": qc.saturating_sub(2)
            })
        };
        let make_rep = |report_id: &str, seq: u64, offset_secs: i64, peers: serde_json::Value| {
            let ts = crate::auth::format_rfc3339(now + time::Duration::seconds(offset_secs));
            let val = serde_json::json!({
                "protocol_version": 2,
                "agent_id": agent_id,
                "agent_epoch": 1,
                "boot_id": "0195f2a1-0000-4000-8000-000000000099",
                "boot_transition": "continuing",
                "report_sequence": seq,
                "report_id": report_id,
                "generated_at": ts,
                "agent_version": "0.2.2",
                "agent_capabilities": ["block_summary"],
                "inventory": { "nodes": [{
                    "node_id": V2_NODE_A,
                    "display_name": "Node A",
                    "network_key": "platon-mainnet",
                    "rpc_endpoint": "ws://127.0.0.1:6790"
                }] },
                "host": {
                    "cpu_percent": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": 1.0 },
                    "memory": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "total_bytes": 1000, "used_bytes": 100 } },
                    "load": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "load1": 0.1, "load5": 0.1, "load15": 0.1 } },
                    "disk": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "mounts": [{ "mount_path": "/", "total_bytes": 1000, "used_bytes": 100 }] } },
                    "network_throughput": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "rx_bytes_per_sec": 1, "tx_bytes_per_sec": 1 } },
                    "clock_skew": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": 0 },
                    "spool": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "queued_bytes": 0, "queued_reports": 0, "oldest_queued_age_ms": 0, "dropped_reports": 0, "dropped_samples": 0 } }
                },
                "nodes": [{
                    "node_id": V2_NODE_A,
                    "process": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                        "latest": { "pid": 1, "started_at": "2026-01-01T00:00:00Z", "cpu_percent": 1.0, "memory_bytes": 1024, "uptime_ms": 1000 } },
                    "chain": {
                        "rpc": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "client_version": "PlatON/v1.5.1", "namespaces": ["eth"], "methods": ["eth_blockNumber"] } },
                        "sync": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "syncing": false, "current_block": 100 + seq, "highest_block": 100 + seq, "pulled_states": 0, "known_states": 0 } },
                        "consensus": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "epoch": 1, "view_number": seq, "validator": true, "highest_qc_block": 100 + seq, "highest_lock_block": 99 + seq, "highest_commit_block": 98 + seq } },
                        "network_identity": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": 1, "value_revision": 1,
                            "latest": { "genesis_hash": "0x0000000000000000000000000000000000000000000000000000000000000001", "chain_id": 210425, "p2p_network_id": 210425, "address_hrp": "lat" } },
                        "static_metadata": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": 1, "value_revision": 1,
                            "latest": { "node_key_fingerprint": "0x0000000000000000000000000000000000000000", "enode": "enode://00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001@127.0.0.1:16789" } },
                        "peers": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "peers": peers } }
                    }
                }],
                "block_summaries": [],
                "history_gaps": []
            });
            serde_json::to_vec(&val).unwrap()
        };

        // 1. Baseline snapshot: 2 peers with capabilities.
        assert_eq!(
            submit_v2(
                &state,
                &agent_id,
                make_rep(
                    "0195f2a1-9300-4000-8000-000000000001",
                    1,
                    -20,
                    serde_json::json!([
                        make_peer("peer-1", "inbound", 100, &["cbft/1", "eth/65"]),
                        make_peer("peer-2", "outbound", 100, &["cbft/1"])
                    ])
                )
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        let cached = state.ingestion_cache().get_peers(V2_NODE_A).unwrap();
        assert!(cached.had_previous_successful_snapshot);
        assert_eq!(cached.stored.peer_count(), 2);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM peer_presence_intervals WHERE node_id = $1"
            )
            .bind(V2_NODE_A)
            .fetch_one(state.db().pool())
            .await
            .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM current_node_peer_capabilities WHERE node_id = $1"
            )
            .bind(V2_NODE_A)
            .fetch_one(state.db().pool())
            .await
            .unwrap(),
            3
        );

        // 2. Same 2 peers with updated CBFT head on peer-1 (no arrivals/departures/cap changes).
        assert_eq!(
            submit_v2(
                &state,
                &agent_id,
                make_rep(
                    "0195f2a1-9300-4000-8000-000000000002",
                    2,
                    -10,
                    serde_json::json!([
                        make_peer("peer-1", "inbound", 120, &["cbft/1", "eth/65"]),
                        make_peer("peer-2", "outbound", 100, &["cbft/1"])
                    ])
                )
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        assert_eq!(
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT cbft_highest_qc_block FROM current_node_peers WHERE node_id = $1 AND peer_id = 'peer-1'"
            )
            .bind(V2_NODE_A)
            .fetch_one(state.db().pool())
            .await
            .unwrap(),
            Some(120)
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM peer_presence_intervals WHERE node_id = $1"
            )
            .bind(V2_NODE_A)
            .fetch_one(state.db().pool())
            .await
            .unwrap(),
            0
        );

        // 3. 1 arrival (peer-3) + 1 departure (peer-2) + 1 cap change on peer-1 (eth/65 -> snap/1).
        assert_eq!(
            submit_v2(
                &state,
                &agent_id,
                make_rep(
                    "0195f2a1-9300-4000-8000-000000000003",
                    3,
                    -4,
                    serde_json::json!([
                        make_peer("peer-1", "inbound", 120, &["cbft/1", "snap/1"]),
                        make_peer("peer-3", "outbound", 120, &["cbft/1"])
                    ])
                )
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        let current_ids: Vec<String> = sqlx::query_scalar(
            "SELECT peer_id FROM current_node_peers WHERE node_id = $1 ORDER BY peer_id",
        )
        .bind(V2_NODE_A)
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert_eq!(current_ids, vec!["peer-1", "peer-3"]);
        let caps: Vec<(String, String)> = sqlx::query_as(
            "SELECT peer_id, capability FROM current_node_peer_capabilities WHERE node_id = $1 ORDER BY peer_id, capability",
        )
        .bind(V2_NODE_A)
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert_eq!(
            caps,
            vec![
                ("peer-1".to_owned(), "cbft/1".to_owned()),
                ("peer-1".to_owned(), "snap/1".to_owned()),
                ("peer-3".to_owned(), "cbft/1".to_owned()),
            ]
        );
        let open_intervals: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT peer_id, closed_at FROM peer_presence_intervals WHERE node_id = $1 ORDER BY peer_id",
        )
        .bind(V2_NODE_A)
        .fetch_all(state.db().pool())
        .await
        .unwrap();
        assert_eq!(open_intervals, vec![("peer-3".to_owned(), None)]);
        let (arrivals, departures): (i64, i64) = sqlx::query_as(
            "SELECT CAST(SUM(arrivals) AS BIGINT), CAST(SUM(departures) AS BIGINT) FROM peer_aggregate_5m WHERE node_id = $1",
        )
        .bind(V2_NODE_A)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!((arrivals, departures), (1, 1));

        // 4. Depart peer-3 to confirm its open presence interval closes cleanly.
        assert_eq!(
            submit_v2(
                &state,
                &agent_id,
                make_rep(
                    "0195f2a1-9300-4000-8000-000000000004",
                    4,
                    -2,
                    serde_json::json!([make_peer("peer-1", "inbound", 120, &["cbft/1", "snap/1"])])
                )
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        let closed_at: Option<String> = sqlx::query_scalar(
            "SELECT closed_at FROM peer_presence_intervals WHERE node_id = $1 AND peer_id = 'peer-3'",
        )
        .bind(V2_NODE_A)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert!(closed_at.is_some());
        let (arrivals2, departures2): (i64, i64) = sqlx::query_as(
            "SELECT CAST(SUM(arrivals) AS BIGINT), CAST(SUM(departures) AS BIGINT) FROM peer_aggregate_5m WHERE node_id = $1",
        )
        .bind(V2_NODE_A)
        .fetch_one(state.db().pool())
        .await
        .unwrap();
        assert_eq!((arrivals2, departures2), (1, 2));
    }

    #[tokio::test]
    async fn phase10_network_and_active_node_caches_invalidate_on_admin_mutations_and_retire() {
        let (_dir, state, agent_id) = state_with_agent().await;
        let now = crate::auth::now_utc();
        let make_rep = |report_id: &str, seq: u64, offset_secs: i64, include_b: bool| {
            let ts = crate::auth::format_rfc3339(now + time::Duration::seconds(offset_secs));
            let mut inv_nodes = vec![serde_json::json!({
                "node_id": V2_NODE_A,
                "display_name": "Node A",
                "network_key": "platon-mainnet",
                "rpc_endpoint": "ws://127.0.0.1:6790"
            })];
            let mut obs_nodes = vec![serde_json::json!({
                "node_id": V2_NODE_A,
                "process": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                    "latest": { "pid": 1, "started_at": "2026-01-01T00:00:00Z", "cpu_percent": 1.0, "memory_bytes": 1024, "uptime_ms": 1000 } },
                "chain": {
                    "rpc": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                        "latest": { "client_version": "PlatON/v1.5.1", "namespaces": ["eth"], "methods": ["eth_blockNumber"] } },
                    "sync": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                        "latest": { "syncing": false, "current_block": 100 + seq, "highest_block": 100 + seq, "pulled_states": 0, "known_states": 0 } },
                    "consensus": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                        "latest": { "epoch": 1, "view_number": seq, "validator": true, "highest_qc_block": 100 + seq, "highest_lock_block": 99 + seq, "highest_commit_block": 98 + seq } },
                    "network_identity": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": 1, "value_revision": 1,
                        "latest": { "genesis_hash": "0x0000000000000000000000000000000000000000000000000000000000000001", "chain_id": 210425, "p2p_network_id": 210425, "address_hrp": "lat" } },
                    "static_metadata": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": 1, "value_revision": 1,
                        "latest": { "node_key_fingerprint": "0x0000000000000000000000000000000000000000", "enode": "enode://00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001@127.0.0.1:16789" } },
                    "peers": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                        "latest": { "peers": [{
                            "peer_id": "0000000000000000000000000000000000000000000000000000000000000001",
                            "remote_ip": "203.0.113.4",
                            "direction": "inbound",
                            "trusted": true,
                            "static_peer": false,
                            "consensus_peer": true,
                            "client_name": "PlatON/v1.5.1",
                            "caps": ["cbft/1"],
                            "cbft_protocol_version": 1,
                            "cbft_highest_qc_block": 100 + seq,
                            "cbft_locked_block": 99 + seq,
                            "cbft_commit_block": 98 + seq
                        }] } }
                }
            })];
            if include_b {
                inv_nodes.push(serde_json::json!({
                    "node_id": V2_NODE_B,
                    "display_name": "Node B",
                    "network_key": "platon-mainnet",
                    "rpc_endpoint": "ws://127.0.0.1:6791"
                }));
                obs_nodes.push(serde_json::json!({
                    "node_id": V2_NODE_B,
                    "process": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                        "latest": { "pid": 2, "started_at": "2026-01-01T00:00:00Z", "cpu_percent": 1.0, "memory_bytes": 1024, "uptime_ms": 1000 } },
                    "chain": {
                        "rpc": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "client_version": "PlatON/v1.5.1", "namespaces": ["eth"], "methods": ["eth_blockNumber"] } },
                        "sync": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "syncing": false, "current_block": 100 + seq, "highest_block": 100 + seq, "pulled_states": 0, "known_states": 0 } },
                        "consensus": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq,
                            "latest": { "epoch": 1, "view_number": seq, "validator": true, "highest_qc_block": 100 + seq, "highest_lock_block": 99 + seq, "highest_commit_block": 98 + seq } },
                        "network_identity": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": 1, "value_revision": 1,
                            "latest": { "genesis_hash": "0x0000000000000000000000000000000000000000000000000000000000000001", "chain_id": 210425, "p2p_network_id": 210425, "address_hrp": "lat" } },
                        "static_metadata": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": 1, "value_revision": 1,
                            "latest": { "node_key_fingerprint": "0x0000000000000000000000000000000000000000", "enode": "enode://00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000002@127.0.0.1:16790" } }
                    }
                }));
            }
            let val = serde_json::json!({
                "protocol_version": 2,
                "agent_id": agent_id,
                "agent_epoch": 1,
                "boot_id": "0195f2a1-0000-4000-8000-000000000100",
                "boot_transition": "continuing",
                "report_sequence": seq,
                "report_id": report_id,
                "generated_at": ts,
                "agent_version": "0.2.2",
                "agent_capabilities": ["block_summary"],
                "inventory": { "nodes": inv_nodes },
                "host": {
                    "cpu_percent": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": 1.0 },
                    "memory": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "total_bytes": 1000, "used_bytes": 100 } },
                    "load": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "load1": 0.1, "load5": 0.1, "load15": 0.1 } },
                    "disk": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "mounts": [{ "mount_path": "/", "total_bytes": 1000, "used_bytes": 100 }] } },
                    "network_throughput": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "rx_bytes_per_sec": 1, "tx_bytes_per_sec": 1 } },
                    "clock_skew": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": 0 },
                    "spool": { "status": "ok", "attempted_at": ts, "latest_observed_at": ts, "state_revision": seq, "value_revision": seq, "latest": { "queued_bytes": 0, "queued_reports": 0, "oldest_queued_age_ms": 0, "dropped_reports": 0, "dropped_samples": 0 } }
                },
                "nodes": obs_nodes,
                "block_summaries": [],
                "history_gaps": []
            });
            serde_json::to_vec(&val).unwrap()
        };

        // 1. First report populates network cache and both active-node relation caches.
        assert_eq!(
            submit_v2(
                &state,
                &agent_id,
                make_rep("0195f2a1-9400-4000-8000-000000000001", 1, -20, true)
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        assert!(
            state
                .ingestion_cache()
                .get_network("platon-mainnet")
                .is_some()
        );
        assert_eq!(
            state.ingestion_cache().get_relation(V2_NODE_A),
            Some((agent_id.clone(), "platon-mainnet".to_owned()))
        );
        assert_eq!(
            state.ingestion_cache().get_relation(V2_NODE_B),
            Some((agent_id.clone(), "platon-mainnet".to_owned()))
        );

        // 2. Second report with unchanged inventory hits both caches cleanly.
        assert_eq!(
            submit_v2(
                &state,
                &agent_id,
                make_rep("0195f2a1-9400-4000-8000-000000000002", 2, -10, true)
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );

        // 3. Clearing network cache (admin mutation hook) forces reload on next report.
        state.ingestion_cache().clear_networks();
        assert!(
            state
                .ingestion_cache()
                .get_network("platon-mainnet")
                .is_none()
        );
        assert_eq!(
            submit_v2(
                &state,
                &agent_id,
                make_rep("0195f2a1-9400-4000-8000-000000000003", 3, -6, true)
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        assert!(
            state
                .ingestion_cache()
                .get_network("platon-mainnet")
                .is_some()
        );

        // 4. Retiring Node B evicts its active_relation cache entry while keeping Node A.
        assert_eq!(
            submit_v2(
                &state,
                &agent_id,
                make_rep("0195f2a1-9400-4000-8000-000000000004", 4, -2, false)
            )
            .await
            .disposition,
            ReceiptDisposition::Accepted
        );
        assert_eq!(
            state.ingestion_cache().get_relation(V2_NODE_A),
            Some((agent_id.clone(), "platon-mainnet".to_owned()))
        );
        assert!(state.ingestion_cache().get_relation(V2_NODE_B).is_none());
        let lifecycle_b: String =
            sqlx::query_scalar("SELECT lifecycle FROM nodes WHERE node_id = $1")
                .bind(V2_NODE_B)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
        assert_eq!(lifecycle_b, "retired");
    }
}
