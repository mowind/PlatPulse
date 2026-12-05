//! Admin Block History (`GET /api/admin/v1/nodes/{node_id}/history`) merges
//! retained Block Summaries, History Gaps, and Chain Divergence Observations
//! for one Node across both SQLite and PostgreSQL Storage Backends.

#![allow(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions unwrap test fixtures"
)]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::Value;
use sqlx::AnyPool;
use tempfile::TempDir;
use tower::ServiceExt;

use platpulse_server::{AppState, auth, http, network, secrets};

const NETWORK_KEY: &str = "platon-mainnet";
const NETWORK_GENESIS: &str = "0x0000000000000000000000000000000000000000000000000000000000000001";
const DEVELOPMENT_ORIGIN: &str = "http://127.0.0.1:8080";
const OWNER_LOGIN_BODY: &str = r#"{"username":"admin","password":"correct horse battery"}"#;
const AGENT_ID: &str = "agent-history-test";
const NODE_ID: &str = "node-history-primary";
const OTHER_NODE_ID: &str = "node-history-other";

struct Harness {
    _dir: TempDir,
    state: AppState,
    app: Router,
}

impl Harness {
    async fn boot() -> Self {
        let dir = TempDir::new().unwrap();
        let database = platpulse_server::test_support::test_database_in(dir.path()).await;
        let pepper_path = dir.path().join("server-pepper");
        secrets::create_pepper_file(&pepper_path).unwrap();
        let auth = auth::AuthConfig::development(
            secrets::load_pepper_file(&pepper_path).unwrap(),
            DEVELOPMENT_ORIGIN.to_owned(),
        );
        let state = AppState::new(database, None, auth);
        let owner_hash = auth::hash_password(b"correct horse battery").unwrap();
        auth::create_owner(state.db(), "admin", &owner_hash)
            .await
            .unwrap();
        network::create_network(
            state.db(),
            NETWORK_KEY,
            "PlatON Mainnet",
            NETWORK_GENESIS,
            210425,
            210425,
            "lat",
        )
        .await
        .unwrap();
        let fixed = "2026-01-01T00:00:00Z";
        sqlx::query(
            "INSERT INTO agents (agent_id, agent_epoch, created_at, updated_at) VALUES ($1, 1, $2, $3)",
        )
        .bind(AGENT_ID)
        .bind(fixed)
        .bind(fixed)
        .execute(state.db().pool())
        .await
        .unwrap();
        for node_id in [NODE_ID, OTHER_NODE_ID] {
            sqlx::query(
                "INSERT INTO nodes (node_id, agent_id, network_key, display_name, rpc_endpoint, lifecycle, visibility, inventory_revision, first_seen_at, updated_at) VALUES ($1, $2, $3, $4, 'ws://127.0.0.1:6790', 'active', 'private', 1, $5, $6)",
            )
            .bind(node_id)
            .bind(AGENT_ID)
            .bind(NETWORK_KEY)
            .bind(node_id)
            .bind(fixed)
            .bind(fixed)
            .execute(state.db().pool())
            .await
            .unwrap();
        }
        let app = http::build_app(state.clone());
        Self {
            _dir: dir,
            state,
            app,
        }
    }

    fn pool(&self) -> &AnyPool {
        self.state.db().pool()
    }

    async fn send(&self, request: Request<Body>) -> axum::response::Response {
        self.app.clone().oneshot(request).await.unwrap()
    }
}

async fn login_owner_cookie(harness: &Harness) -> String {
    let request = Request::builder()
        .method("POST")
        .uri("/api/public/v1/login")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ORIGIN, DEVELOPMENT_ORIGIN)
        .body(Body::from(OWNER_LOGIN_BODY))
        .unwrap();
    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .to_owned()
}

fn admin_get(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap()
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

struct BlockSummaryFixture<'a> {
    node_id: &'a str,
    block_number: i64,
    block_timestamp_ms: i64,
    transaction_count: i64,
    observed_at: &'a str,
    accepted_at: &'a str,
    coinbase: &'a str,
    seal_signer_match: &'a str,
    seal_signer_key_fingerprint: Option<&'a str>,
    node_key_fingerprint: Option<&'a str>,
    node_key_valid_from: Option<&'a str>,
    node_key_valid_until: Option<&'a str>,
    seal_recovery_rule: Option<&'a str>,
    seal_evidence: Option<&'a str>,
    protocol_proposer_kind: &'a str,
    protocol_proposer_identity: Option<&'a str>,
    attribution_reason: &'a str,
}

impl<'a> BlockSummaryFixture<'a> {
    fn minimal(
        node_id: &'a str,
        block_number: i64,
        observed_at: &'a str,
        accepted_at: &'a str,
    ) -> Self {
        Self {
            node_id,
            block_number,
            block_timestamp_ms: 1_767_225_500_000 + block_number,
            transaction_count: 1,
            observed_at,
            accepted_at,
            coinbase: "lat1coinbase",
            seal_signer_match: "unknown",
            seal_signer_key_fingerprint: None,
            node_key_fingerprint: None,
            node_key_valid_from: None,
            node_key_valid_until: None,
            seal_recovery_rule: None,
            seal_evidence: None,
            protocol_proposer_kind: "unknown",
            protocol_proposer_identity: None,
            attribution_reason: "unknown",
        }
    }
}

async fn insert_block_summary(pool: &AnyPool, fixture: BlockSummaryFixture<'_>) {
    let block_hash = format!("0x{:064x}", fixture.block_number);
    let parent_hash = format!("0x{:064x}", fixture.block_number.saturating_sub(1));
    sqlx::query(
        "INSERT INTO block_summaries (node_id, block_number, block_hash, parent_hash, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp, block_timestamp_ms, observed_at, transaction_count, source, coinbase, seal_signer_key_fingerprint, seal_signer_match, protocol_proposer_kind, protocol_proposer_identity, attribution_reason, accepted_at, node_key_fingerprint, node_key_valid_from, node_key_valid_until, node_key_history_complete, seal_recovery_rule, seal_evidence) VALUES ($1, $2, $3, $4, $5, 210425, 210425, 'lat', $6, $7, $8, 'subscription', $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, 1, $19, $20)",
    )
    .bind(fixture.node_id)
    .bind(fixture.block_number)
    .bind(block_hash)
    .bind(parent_hash)
    .bind(NETWORK_GENESIS)
    .bind(fixture.block_timestamp_ms)
    .bind(fixture.observed_at)
    .bind(fixture.transaction_count)
    .bind(fixture.coinbase)
    .bind(fixture.seal_signer_key_fingerprint)
    .bind(fixture.seal_signer_match)
    .bind(fixture.protocol_proposer_kind)
    .bind(fixture.protocol_proposer_identity)
    .bind(fixture.attribution_reason)
    .bind(fixture.accepted_at)
    .bind(fixture.node_key_fingerprint)
    .bind(fixture.node_key_valid_from)
    .bind(fixture.node_key_valid_until)
    .bind(fixture.seal_recovery_rule)
    .bind(fixture.seal_evidence)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_history_gap(
    pool: &AnyPool,
    node_id: &str,
    from_height: i64,
    to_height: i64,
    kind: &str,
    reason: &str,
    created_at: &str,
) {
    sqlx::query(
        "INSERT INTO block_history_gaps (node_id, from_height, to_height, kind, created_at, reason) VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(node_id)
    .bind(from_height)
    .bind(to_height)
    .bind(kind)
    .bind(created_at)
    .bind(reason)
    .execute(pool)
    .await
    .unwrap();
}

struct ChainDivergenceFixture<'a> {
    node_id: &'a str,
    height: i64,
    retained_block_hash: &'a str,
    observed_block_hash: &'a str,
    observed_at: &'a str,
    retained_observed_at: &'a str,
    reason: &'a str,
}

async fn insert_chain_divergence(pool: &AnyPool, fixture: ChainDivergenceFixture<'_>) {
    sqlx::query(
        "INSERT INTO chain_divergence_observations (node_id, height, retained_block_hash, observed_block_hash, observed_at, reason, retained_observed_at) VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(fixture.node_id)
    .bind(fixture.height)
    .bind(fixture.retained_block_hash)
    .bind(fixture.observed_block_hash)
    .bind(fixture.observed_at)
    .bind(fixture.reason)
    .bind(fixture.retained_observed_at)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn mixed_summaries_gaps_and_divergences_decode_in_descending_height_order() {
    let harness = Harness::boot().await;
    let cookie = login_owner_cookie(&harness).await;
    let now = auth::now_utc();
    let accepted_at = auth::format_rfc3339(now);
    let summary_120_observed = auth::format_rfc3339(now - time::Duration::seconds(10));
    let divergence_retained_at = auth::format_rfc3339(now - time::Duration::seconds(20));
    let divergence_observed_at = auth::format_rfc3339(now - time::Duration::seconds(15));
    let gap_created_at = auth::format_rfc3339(now - time::Duration::seconds(30));
    let summary_100_observed = auth::format_rfc3339(now - time::Duration::seconds(40));

    insert_block_summary(
        harness.pool(),
        BlockSummaryFixture {
            node_id: NODE_ID,
            block_number: 120,
            block_timestamp_ms: 1_767_225_600_120,
            transaction_count: 7,
            observed_at: &summary_120_observed,
            accepted_at: &accepted_at,
            coinbase: "lat1coinbase120",
            seal_signer_match: "self",
            seal_signer_key_fingerprint: Some("fp-seal-120"),
            node_key_fingerprint: Some("fp-node-120"),
            node_key_valid_from: Some("2026-01-01T00:00:00Z"),
            node_key_valid_until: Some("2026-06-01T00:00:00Z"),
            seal_recovery_rule: Some("cbft_extra_seal_ecrecover"),
            seal_evidence: Some("recovered seal signer matches node identity"),
            protocol_proposer_kind: "verified",
            protocol_proposer_identity: Some("lat1proposerverified"),
            attribution_reason: "consensus proof verified",
        },
    )
    .await;
    insert_chain_divergence(
        harness.pool(),
        ChainDivergenceFixture {
            node_id: NODE_ID,
            height: 115,
            retained_block_hash: "0xretained115",
            observed_block_hash: "0xobserved115",
            observed_at: &divergence_observed_at,
            retained_observed_at: &divergence_retained_at,
            reason: "hash mismatch at height 115",
        },
    )
    .await;
    insert_history_gap(
        harness.pool(),
        NODE_ID,
        105,
        110,
        "unrecoverable_backfill",
        "backfill window exceeded",
        &gap_created_at,
    )
    .await;
    insert_block_summary(
        harness.pool(),
        BlockSummaryFixture {
            block_timestamp_ms: 1_767_225_500_100,
            transaction_count: 2,
            coinbase: "lat1coinbase100",
            seal_signer_match: "other",
            seal_signer_key_fingerprint: Some("fp-seal-100"),
            node_key_fingerprint: Some("fp-node-120"),
            node_key_valid_from: Some("2026-01-01T00:00:00Z"),
            seal_recovery_rule: Some("cbft_extra_seal_ecrecover"),
            attribution_reason: "proposer evidence unavailable",
            ..BlockSummaryFixture::minimal(NODE_ID, 100, &summary_100_observed, &accepted_at)
        },
    )
    .await;
    // Unrelated Node data must not appear in NODE_ID's response.
    insert_block_summary(
        harness.pool(),
        BlockSummaryFixture {
            coinbase: "lat1other",
            attribution_reason: "other node",
            ..BlockSummaryFixture::minimal(OTHER_NODE_ID, 999, &summary_120_observed, &accepted_at)
        },
    )
    .await;

    let response = harness
        .send(admin_get(
            &format!("/api/admin/v1/nodes/{NODE_ID}/history"),
            &cookie,
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["availability"], Value::Null);
    assert_eq!(body["aggregateSupported"], Value::Bool(false));
    assert!(body["rawRetentionDays"].as_i64().unwrap() > 0);

    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);

    // 1. Block Summary at height 120 with verified Protocol Proposer
    assert_eq!(items[0]["nodeId"], NODE_ID);
    assert_eq!(items[0]["height"], 120);
    assert_eq!(items[0]["blockTimeMs"], 1_767_225_600_120_i64);
    assert_eq!(items[0]["transactionCount"], 7);
    assert_eq!(items[0]["coinbase"], "lat1coinbase120");
    assert_eq!(items[0]["sealSignerMatch"], "self");
    assert_eq!(items[0]["sealSignerKeyFingerprint"], "fp-seal-120");
    assert_eq!(items[0]["nodeKeyFingerprint"], "fp-node-120");
    assert_eq!(items[0]["nodeKeyValidFrom"], "2026-01-01T00:00:00Z");
    assert_eq!(items[0]["nodeKeyValidUntil"], "2026-06-01T00:00:00Z");
    assert_eq!(items[0]["sealRecoveryRule"], "cbft_extra_seal_ecrecover");
    assert_eq!(
        items[0]["sealEvidence"],
        "recovered seal signer matches node identity"
    );
    assert_eq!(items[0]["protocolProposer"], "lat1proposerverified");
    assert_eq!(items[0]["attributionReason"], "consensus proof verified");
    assert_eq!(items[0]["observedAt"], summary_120_observed);
    assert_eq!(items[0]["freshness"], summary_120_observed);
    assert_eq!(items[0]["gapFromHeight"], Value::Null);
    assert_eq!(items[0]["gapToHeight"], Value::Null);
    assert_eq!(items[0]["gapKind"], Value::Null);
    assert_eq!(items[0]["gapReason"], Value::Null);
    assert_eq!(items[0]["divergenceKind"], Value::Null);
    assert_eq!(items[0]["divergenceReason"], Value::Null);
    assert_eq!(items[0]["divergenceRetainedHash"], Value::Null);
    assert_eq!(items[0]["divergenceObservedHash"], Value::Null);
    assert_eq!(items[0]["divergenceObservedAt"], Value::Null);

    // 2. Chain Divergence Observation at height 115
    assert_eq!(items[1]["nodeId"], NODE_ID);
    assert_eq!(items[1]["height"], Value::Null);
    assert_eq!(items[1]["coinbase"], Value::Null);
    assert_eq!(items[1]["protocolProposer"], Value::Null);
    assert_eq!(items[1]["attributionReason"], Value::Null);
    assert_eq!(items[1]["observedAt"], divergence_retained_at);
    assert_eq!(items[1]["freshness"], divergence_retained_at);
    assert_eq!(items[1]["gapFromHeight"], 115);
    assert_eq!(items[1]["gapToHeight"], 115);
    assert_eq!(items[1]["gapKind"], Value::Null);
    assert_eq!(items[1]["gapReason"], Value::Null);
    assert_eq!(items[1]["divergenceKind"], "chain_divergence");
    assert_eq!(items[1]["divergenceReason"], "hash mismatch at height 115");
    assert_eq!(items[1]["divergenceRetainedHash"], "0xretained115");
    assert_eq!(items[1]["divergenceObservedHash"], "0xobserved115");
    assert_eq!(items[1]["divergenceObservedAt"], divergence_observed_at);

    // 3. History Gap covering heights 105..=110
    assert_eq!(items[2]["nodeId"], NODE_ID);
    assert_eq!(items[2]["height"], Value::Null);
    assert_eq!(items[2]["coinbase"], Value::Null);
    assert_eq!(items[2]["protocolProposer"], Value::Null);
    assert_eq!(items[2]["attributionReason"], Value::Null);
    assert_eq!(items[2]["observedAt"], gap_created_at);
    assert_eq!(items[2]["freshness"], gap_created_at);
    assert_eq!(items[2]["gapFromHeight"], 105);
    assert_eq!(items[2]["gapToHeight"], 110);
    assert_eq!(items[2]["gapKind"], "unrecoverable_backfill");
    assert_eq!(items[2]["gapReason"], "backfill window exceeded");
    assert_eq!(items[2]["divergenceKind"], Value::Null);
    assert_eq!(items[2]["divergenceReason"], Value::Null);
    assert_eq!(items[2]["divergenceRetainedHash"], Value::Null);
    assert_eq!(items[2]["divergenceObservedHash"], Value::Null);
    assert_eq!(items[2]["divergenceObservedAt"], Value::Null);

    // 4. Block Summary at height 100 with unknown Protocol Proposer
    assert_eq!(items[3]["nodeId"], NODE_ID);
    assert_eq!(items[3]["height"], 100);
    assert_eq!(items[3]["blockTimeMs"], 1_767_225_500_100_i64);
    assert_eq!(items[3]["transactionCount"], 2);
    assert_eq!(items[3]["coinbase"], "lat1coinbase100");
    assert_eq!(items[3]["sealSignerMatch"], "other");
    assert_eq!(items[3]["protocolProposer"], Value::Null);
    assert_eq!(
        items[3]["attributionReason"],
        "proposer evidence unavailable"
    );
    assert_eq!(items[3]["observedAt"], summary_100_observed);
    assert_eq!(items[3]["freshness"], summary_100_observed);
}

#[tokio::test]
async fn range_bounds_and_limit_filter_mixed_history_across_bound_shapes() {
    let harness = Harness::boot().await;
    let cookie = login_owner_cookie(&harness).await;
    let now = auth::now_utc();
    let accepted_at = auth::format_rfc3339(now);
    let observed_at = auth::format_rfc3339(now - time::Duration::seconds(10));

    insert_block_summary(
        harness.pool(),
        BlockSummaryFixture {
            transaction_count: 5,
            coinbase: "lat1coinbase120",
            seal_signer_match: "self",
            protocol_proposer_kind: "verified",
            protocol_proposer_identity: Some("lat1proposer120"),
            attribution_reason: "verified",
            ..BlockSummaryFixture::minimal(NODE_ID, 120, &observed_at, &accepted_at)
        },
    )
    .await;
    insert_chain_divergence(
        harness.pool(),
        ChainDivergenceFixture {
            node_id: NODE_ID,
            height: 115,
            retained_block_hash: "0xretained115",
            observed_block_hash: "0xobserved115",
            observed_at: &observed_at,
            retained_observed_at: &observed_at,
            reason: "divergence at 115",
        },
    )
    .await;
    insert_history_gap(
        harness.pool(),
        NODE_ID,
        105,
        110,
        "spool_overflow",
        "spool dropped old reports",
        &observed_at,
    )
    .await;
    insert_block_summary(
        harness.pool(),
        BlockSummaryFixture {
            coinbase: "lat1coinbase100",
            seal_signer_match: "other",
            ..BlockSummaryFixture::minimal(NODE_ID, 100, &observed_at, &accepted_at)
        },
    )
    .await;

    // 1. Unbounded read first (binds None for both bounds)
    let unbounded = harness
        .send(admin_get(
            &format!("/api/admin/v1/nodes/{NODE_ID}/history"),
            &cookie,
        ))
        .await;
    assert_eq!(unbounded.status(), StatusCode::OK);
    assert_eq!(
        body_json(unbounded).await["items"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    // 2. Bounded read overlapping the gap [105, 110] and divergence 115
    let bounded = harness
        .send(admin_get(
            &format!("/api/admin/v1/nodes/{NODE_ID}/history?from=108&to=116"),
            &cookie,
        ))
        .await;
    assert_eq!(bounded.status(), StatusCode::OK);
    let bounded_body = body_json(bounded).await;
    let bounded_items = bounded_body["items"].as_array().unwrap();
    assert_eq!(bounded_items.len(), 2);
    assert_eq!(bounded_items[0]["divergenceKind"], "chain_divergence");
    assert_eq!(bounded_items[0]["gapFromHeight"], 115);
    assert_eq!(bounded_items[1]["gapKind"], "spool_overflow");
    assert_eq!(bounded_items[1]["gapFromHeight"], 105);
    assert_eq!(bounded_items[1]["gapToHeight"], 110);

    // 3. Lower bound only (`from=Some, to=None`)
    let lower_only = harness
        .send(admin_get(
            &format!("/api/admin/v1/nodes/{NODE_ID}/history?from=115"),
            &cookie,
        ))
        .await;
    assert_eq!(lower_only.status(), StatusCode::OK);
    let lower_items = body_json(lower_only).await["items"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(lower_items.len(), 2);
    assert_eq!(lower_items[0]["height"], 120);
    assert_eq!(lower_items[1]["gapFromHeight"], 115);

    // 4. Upper bound + limit (`from=None, to=Some`)
    let limited = harness
        .send(admin_get(
            &format!("/api/admin/v1/nodes/{NODE_ID}/history?to=115&limit=2"),
            &cookie,
        ))
        .await;
    assert_eq!(limited.status(), StatusCode::OK);
    let limited_items = body_json(limited).await["items"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(limited_items.len(), 2);
    assert_eq!(limited_items[0]["divergenceKind"], "chain_divergence");
    assert_eq!(limited_items[1]["gapKind"], "spool_overflow");

    // 5. Invalid range returns 400
    let invalid = harness
        .send(admin_get(
            &format!("/api/admin/v1/nodes/{NODE_ID}/history?from=120&to=100"),
            &cookie,
        ))
        .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(invalid).await["error"]["code"],
        "invalid_history_range"
    );

    // 6. Unknown Node returns 404
    let missing = harness
        .send(admin_get(
            "/api/admin/v1/nodes/node-does-not-exist/history",
            &cookie,
        ))
        .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(missing).await["error"]["code"], "not_found");
}

#[tokio::test]
async fn expired_raw_summaries_are_excluded_and_mark_availability_unavailable() {
    let harness = Harness::boot().await;
    let cookie = login_owner_cookie(&harness).await;
    let raw_retention_days =
        platpulse_server::retention::raw_block_summary_retention_days(harness.pool())
            .await
            .unwrap();
    let now = auth::now_utc();
    let fresh_at = auth::format_rfc3339(now);
    let expired_at = auth::format_rfc3339(now - time::Duration::days(raw_retention_days + 2));

    insert_block_summary(
        harness.pool(),
        BlockSummaryFixture {
            coinbase: "lat1expired",
            attribution_reason: "expired summary",
            ..BlockSummaryFixture::minimal(NODE_ID, 50, &expired_at, &expired_at)
        },
    )
    .await;
    insert_block_summary(
        harness.pool(),
        BlockSummaryFixture {
            transaction_count: 3,
            coinbase: "lat1fresh",
            seal_signer_match: "self",
            protocol_proposer_kind: "verified",
            protocol_proposer_identity: Some("lat1proposerfresh"),
            attribution_reason: "fresh summary",
            ..BlockSummaryFixture::minimal(NODE_ID, 120, &fresh_at, &fresh_at)
        },
    )
    .await;
    insert_history_gap(
        harness.pool(),
        NODE_ID,
        80,
        85,
        "server_rejected",
        "network identity mismatch",
        &fresh_at,
    )
    .await;

    let response = harness
        .send(admin_get(
            &format!("/api/admin/v1/nodes/{NODE_ID}/history"),
            &cookie,
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["availability"], "unavailable");
    assert_eq!(body["rawRetentionDays"], raw_retention_days);

    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["height"], 120);
    assert_eq!(items[0]["protocolProposer"], "lat1proposerfresh");
    assert_eq!(items[1]["gapKind"], "server_rejected");
    assert_eq!(items[1]["gapFromHeight"], 80);
    assert_eq!(items[1]["gapToHeight"], 85);
}
