//! Network Identity evidence on stamped Block Summaries: the diagnosis of a
//! stamp that contradicts the Registry, and the per-height block hash window
//! that detects chain divergence.

use sqlx::{Any, Transaction};

use platpulse_core::component::ComponentStatus;
use platpulse_core::{AgentReport, ReportInventory, Rfc3339};

/// One Network Identity field whose stamped value contradicted the Registry
/// tuple. Both sides are kept so a rejection can name what actually differed
/// instead of only asserting that something did (ADR 0011 decision 4).
#[derive(Debug, Clone, PartialEq, Eq)]
struct StampedIdentityField {
    field: &'static str,
    stamped: String,
    registered: String,
}

/// Why a Node's stamped samples contradicted the Registry, as far as the
/// Server can tell from the fresh component observation carried by the same
/// Report. The mismatch stays terminal and unrecoverable in every case; this
/// only chooses the remedy the rejection points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StampDivergence {
    /// The Node's current Network Identity observation matches the Registry
    /// while its stamped samples do not: the Agent stamps samples with an
    /// identity it cached before the Node's build changed (issue #235).
    StaleStamp,
    /// The current observation contradicts the Registry too: the Node serves a
    /// different Network, and no Agent restart can reconcile that.
    NetworkConflict,
    /// The Report carried no complete successful identity observation, so a
    /// stale stamp cannot yet be told apart from a cross-Network conflict.
    Unobserved,
}

/// A Node's rejected samples with the diagnosed cause, used for both the
/// Receipt rejection and the History Gap the Server records for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockIdentityRejection {
    fields: Vec<StampedIdentityField>,
    divergence: StampDivergence,
}

impl BlockIdentityRejection {
    /// Operator-facing reason: every differing field with its stamped and
    /// registered value, the side that was found stale, and the remedy for
    /// that side. Field names avoid the redaction keyword list and values are
    /// stated without a separator so the sanctioned diagnostics survive
    /// redaction intact.
    pub(crate) fn reason(&self) -> String {
        let differences = self
            .fields
            .iter()
            .map(|field| {
                format!(
                    "{} stamped {} registered {}",
                    field.field, field.stamped, field.registered
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let (diagnosis, disposition) = match self.divergence {
            StampDivergence::StaleStamp => (
                "the Node's current Network Identity observation matches the registered Network, \
                 so this Agent stamps samples with an identity it cached before the Node's build \
                 changed and restarting the Agent on that Host is the only remedy",
                "The rejected heights stay a History Gap and are never backfilled; the Registry tuple is never edited to match a stamped sample",
            ),
            StampDivergence::NetworkConflict => (
                "the Node's current Network Identity observation contradicts the registered Network \
                 as well, so this is a genuine cross-Network conflict that restarting the Agent \
                 cannot reconcile",
                "The rejected heights are never merged into block history and are never backfilled; the Registry tuple is never edited to match a stamped sample",
            ),
            StampDivergence::Unobserved => (
                "this Report carried no complete successful Network Identity observation, so a \
                 stale stamp cannot yet be told apart from a genuine cross-Network conflict",
                "Confirm the Node's current identity and then restart the Agent on that Host; the rejected heights stay a History Gap and are never backfilled",
            ),
        };
        format!(
            "Block network identity does not match the registered Network ({differences}). Because {diagnosis}. {disposition}."
        )
    }
}

/// The Registry identity tuple a Node's Network is registered under.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct RegisteredNetworkIdentity {
    pub(crate) genesis_hash: String,
    pub(crate) chain_id: i64,
    pub(crate) p2p_network_id: i64,
    pub(crate) address_hrp: String,
}

impl RegisteredNetworkIdentity {
    pub(crate) fn new(
        genesis_hash: String,
        chain_id: i64,
        p2p_network_id: i64,
        address_hrp: String,
    ) -> Self {
        Self {
            genesis_hash,
            chain_id,
            p2p_network_id,
            address_hrp,
        }
    }

    /// Load the identity tuples of multiple Networks in one query.
    pub(super) async fn load_batch(
        tx: &mut Transaction<'_, Any>,
        network_keys: &[&str],
    ) -> Result<std::collections::HashMap<String, Self>, sqlx::Error> {
        #[derive(sqlx::FromRow)]
        struct NetworkIdentityRow {
            network_key: String,
            #[sqlx(flatten)]
            identity: RegisteredNetworkIdentity,
        }
        let mut map = std::collections::HashMap::with_capacity(network_keys.len());
        for chunk in network_keys.chunks(500) {
            let ph = crate::database::placeholder_list(chunk.len());
            let sql = crate::database::bind_placeholders_owned(
                tx,
                format!(
                    "SELECT network_key, genesis_hash, chain_id, p2p_network_id, address_hrp FROM networks WHERE network_key IN ({ph})"
                ),
            );
            let mut query = sqlx::query_as::<_, NetworkIdentityRow>(&sql);
            for key in chunk {
                query = query.bind(*key);
            }
            for row in query.fetch_all(&mut **tx).await? {
                map.insert(row.network_key, row.identity);
            }
        }
        Ok(map)
    }

    /// The tuple of the Network registered under `network_key`.
    pub(super) async fn load(
        tx: &mut Transaction<'_, Any>,
        network_key: &str,
    ) -> Result<Self, sqlx::Error> {
        sqlx::query_as::<_, Self>(
            "SELECT genesis_hash, chain_id, p2p_network_id, address_hrp FROM networks WHERE network_key = $1",
        )
        .bind(network_key)
        .fetch_one(&mut **tx)
        .await
    }

    /// The diagnosis of a sample whose stamp contradicts this tuple, or
    /// `None` when the stamp matches it. Every sample is judged on the stamp it
    /// actually carries, so the Receipt and the History Gap name the fields that
    /// differed for that sample (ADR 0011 decision 4); the remedy is chosen from
    /// the Node's own identity observation in the same Report.
    pub(super) fn contradiction<I: ReportInventory>(
        &self,
        report: &AgentReport<I>,
        sample: &platpulse_core::block::BlockSummary,
    ) -> Option<BlockIdentityRejection> {
        let fields = self.differing_fields(&sample.network_identity);
        if fields.is_empty() {
            return None;
        }
        let divergence = match fresh_network_identity(report, sample.node_id) {
            None => StampDivergence::Unobserved,
            Some(observed) if self.matches(observed) => StampDivergence::StaleStamp,
            Some(_) => StampDivergence::NetworkConflict,
        };
        Some(BlockIdentityRejection { fields, divergence })
    }

    fn matches(&self, observed: &platpulse_core::network::NetworkIdentity) -> bool {
        observed.genesis_hash.to_string() == self.genesis_hash
            && observed.chain_id == self.chain_id as u64
            && observed.p2p_network_id == self.p2p_network_id as u64
            && observed.address_hrp.as_deref().unwrap_or("") == self.address_hrp
    }

    fn differing_fields(
        &self,
        stamped: &platpulse_core::network::NetworkIdentity,
    ) -> Vec<StampedIdentityField> {
        let mut fields = Vec::new();
        let genesis_hash = stamped.genesis_hash.to_string();
        if genesis_hash != self.genesis_hash {
            fields.push(StampedIdentityField {
                field: "genesis_hash",
                stamped: genesis_hash,
                registered: self.genesis_hash.clone(),
            });
        }
        if stamped.chain_id != self.chain_id as u64 {
            fields.push(StampedIdentityField {
                field: "chain_id",
                stamped: stamped.chain_id.to_string(),
                registered: self.chain_id.to_string(),
            });
        }
        if stamped.p2p_network_id != self.p2p_network_id as u64 {
            fields.push(StampedIdentityField {
                field: "p2p_network_id",
                stamped: stamped.p2p_network_id.to_string(),
                registered: self.p2p_network_id.to_string(),
            });
        }
        if stamped.address_hrp.as_deref().unwrap_or("") != self.address_hrp {
            fields.push(StampedIdentityField {
                field: "address_hrp",
                // A sample's stamp need not carry an HRP. Say so in words
                // that can never be a registered value: a Network's address
                // HRP must not contain whitespace (crates/platpulse-server/src/network.rs),
                // so "not reported" stays unambiguous next to a registered
                // HRP that literally reads "unset".
                stamped: stamped
                    .address_hrp
                    .clone()
                    .unwrap_or_else(|| "not reported".to_owned()),
                registered: self.address_hrp.clone(),
            });
        }
        fields
    }
}

/// The Node's own Network Identity as observed in this very Report. This is
/// what lets the Server separate an Agent's stale stamp from a Node that
/// really serves another Network (ADR 0011 decision 4); a Node whose identity
/// was not observed completely yields nothing rather than a guess.
fn fresh_network_identity<I: ReportInventory>(
    report: &AgentReport<I>,
    node_id: platpulse_core::identity::NodeId,
) -> Option<&platpulse_core::network::NetworkIdentity> {
    report
        .nodes
        .iter()
        .find(|observation| observation.node_id == node_id)
        .filter(|observation| observation.chain.network_identity.status == ComponentStatus::Ok)
        .and_then(|observation| observation.chain.network_identity.latest.as_ref())
        .filter(|identity| identity.address_hrp.is_some())
}

/// Maximum retained heights per Node in `block_identity_window`.
pub(crate) const MAX_WINDOW_HEIGHTS: i64 = 2_048;

/// Result of recording one Block Summary's identity evidence into its Node's
/// retained window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentityObservation {
    Diverged,
    Inserted,
    Refreshed,
}

/// Remove expired rows from one Node's block identity window.
///
/// Identity evidence has its own retention independent of raw Block Summary
/// retention, and pruning runs once per Node per Report before judging samples.
pub(crate) async fn prune_expired_block_identity(
    tx: &mut Transaction<'_, Any>,
    node_id: &str,
    received_at: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM block_identity_window WHERE node_id=$1 AND retained_until IS NOT NULL AND retained_until < $2",
    )
    .bind(node_id)
    .bind(received_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Remove expired rows from multiple Nodes' block identity windows in one pass.
pub(crate) async fn prune_expired_block_identity_batch(
    tx: &mut Transaction<'_, Any>,
    node_ids: &[&str],
    received_at: &str,
) -> Result<(), sqlx::Error> {
    for chunk in node_ids.chunks(500) {
        let ph = crate::database::placeholder_list(chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "DELETE FROM block_identity_window WHERE node_id IN ({ph}) AND retained_until IS NOT NULL AND retained_until < ?"
            ),
        );
        let mut query = sqlx::query(&sql);
        for node_id in chunk {
            query = query.bind(*node_id);
        }
        query.bind(received_at).execute(&mut **tx).await?;
    }
    Ok(())
}

/// Load existing block hashes for a batch of `(node_id, height)` keys.
pub(crate) async fn load_block_identity_batch(
    tx: &mut Transaction<'_, Any>,
    keys: &[(&str, i64)],
) -> Result<std::collections::HashMap<(String, i64), String>, sqlx::Error> {
    let mut map = std::collections::HashMap::new();
    for chunk in keys.chunks(200) {
        let predicates = std::iter::repeat_n("(node_id=? AND height=?)", chunk.len())
            .collect::<Vec<_>>()
            .join(" OR ");
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "SELECT node_id, height, block_hash FROM block_identity_window WHERE {predicates}"
            ),
        );
        let mut query = sqlx::query_as::<_, (String, i64, String)>(&sql);
        for (node_id, height) in chunk {
            query = query.bind(*node_id).bind(*height);
        }
        for (node_id, height, block_hash) in query.fetch_all(&mut **tx).await? {
            map.insert((node_id, height), block_hash);
        }
    }
    Ok(map)
}

/// Insert new block identity window entries in batched multi-row statements,
/// returning the exact set of `(node_id, height)` rows newly inserted.
/// Caller ensures `(node_id, height)` pairs are unique within `rows`.
pub(crate) async fn insert_block_identity_batch(
    tx: &mut Transaction<'_, Any>,
    rows: &[(&str, i64, &str, Option<&str>, &str)],
) -> Result<std::collections::HashSet<(String, i64)>, sqlx::Error> {
    let mut inserted = std::collections::HashSet::with_capacity(rows.len());
    for chunk in rows.chunks(100) {
        let values = crate::database::row_placeholders(5, chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "INSERT INTO block_identity_window (node_id, height, block_hash, retained_until, observed_at) VALUES {values} ON CONFLICT DO NOTHING RETURNING node_id, height"
            ),
        );
        let mut query = sqlx::query_as::<_, (String, i64)>(&sql);
        for (node_id, height, block_hash, retained_until, observed_at) in chunk {
            query = query
                .bind(*node_id)
                .bind(*height)
                .bind(*block_hash)
                .bind(*retained_until)
                .bind(*observed_at);
        }
        for (nid, h) in query.fetch_all(&mut **tx).await? {
            inserted.insert((nid, h));
        }
    }
    Ok(inserted)
}

/// Load `(MIN(retained_until), COUNT(*))` per Node for `block_identity_window`.
pub(crate) async fn load_identity_window_stats_batch(
    tx: &mut Transaction<'_, Any>,
    node_ids: &[&str],
) -> Result<std::collections::HashMap<String, (Option<String>, usize)>, sqlx::Error> {
    let mut map = std::collections::HashMap::with_capacity(node_ids.len());
    for chunk in node_ids.chunks(500) {
        let ph = crate::database::placeholder_list(chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "SELECT node_id, MIN(retained_until), COUNT(*) FROM block_identity_window WHERE node_id IN ({ph}) GROUP BY node_id"
            ),
        );
        let mut query = sqlx::query_as::<_, (String, Option<String>, i64)>(&sql);
        for nid in chunk {
            query = query.bind(*nid);
        }
        for (nid, min_ru, count) in query.fetch_all(&mut **tx).await? {
            map.insert(nid, (min_ru, count.max(0) as usize));
        }
    }
    Ok(map)
}

/// Return only the Nodes whose block identity window exceeds [`MAX_WINDOW_HEIGHTS`].
pub(crate) async fn nodes_needing_identity_trim(
    tx: &mut Transaction<'_, Any>,
    node_ids: &[&str],
) -> Result<Vec<String>, sqlx::Error> {
    let mut needing = Vec::new();
    for chunk in node_ids.chunks(500) {
        let ph = crate::database::placeholder_list(chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "SELECT node_id FROM block_identity_window WHERE node_id IN ({ph}) GROUP BY node_id HAVING COUNT(*) > ?"
            ),
        );
        let mut query = sqlx::query_scalar::<_, String>(&sql);
        for node_id in chunk {
            query = query.bind(*node_id);
        }
        let rows = query.bind(MAX_WINDOW_HEIGHTS).fetch_all(&mut **tx).await?;
        needing.extend(rows);
    }
    needing.sort();
    Ok(needing)
}

/// Record one Block Summary's identity evidence into its Node's window without
/// running expiry pruning or window-cap trimming.
///
/// `observed_at` is the skew-corrected observation instant of the sample
/// ([ReportStamp::history_at], ADR 0014), never the receipt instant: this history
/// remembers when the Node's chain said something, not when its Report arrived.
pub(crate) async fn observe_block_identity_sample(
    tx: &mut Transaction<'_, Any>,
    sample: &platpulse_core::block::BlockSummary,
    observed_at: Rfc3339,
    received_at: &str,
) -> Result<IdentityObservation, sqlx::Error> {
    let node_id = sample.node_id.to_string();
    let existing = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT block_hash, retained_until FROM block_identity_window WHERE node_id=$1 AND height=$2",
    )
    .bind(&node_id)
    .bind(sample.block_number as i64)
    .fetch_optional(&mut **tx)
    .await?;
    let retention_until = crate::auth::parse_rfc3339(received_at)
        .and_then(|value| value.checked_add(time::Duration::days(180)))
        .map(crate::auth::format_rfc3339);
    let observed_hash = sample.block_hash.to_string();
    if let Some((retained_hash, _)) = existing {
        if retained_hash != observed_hash {
            sqlx::query("INSERT INTO chain_divergence_observations (node_id, height, retained_block_hash, observed_block_hash, observed_at, reason, retained_observed_at) SELECT $1, $2, block_hash, $3, $4, 'chain_divergence', observed_at FROM block_identity_window WHERE node_id=$5 AND height=$6 ON CONFLICT DO NOTHING")
                .bind(&node_id)
                .bind(sample.block_number as i64)
                .bind(&observed_hash)
                .bind(observed_at.to_string())
                .bind(&node_id)
                .bind(sample.block_number as i64)
                .execute(&mut **tx)
                .await?;
            return Ok(IdentityObservation::Diverged);
        }
        sqlx::query("UPDATE block_identity_window SET observed_at=$1, retained_until=$2 WHERE node_id=$3 AND height=$4")
            .bind(observed_at.to_string())
            .bind(retention_until)
            .bind(&node_id)
            .bind(sample.block_number as i64)
            .execute(&mut **tx)
            .await?;
        return Ok(IdentityObservation::Refreshed);
    }
    sqlx::query("INSERT INTO block_identity_window (node_id, height, block_hash, retained_until, observed_at) VALUES ($1, $2, $3, $4, $5)")
        .bind(&node_id)
        .bind(sample.block_number as i64)
        .bind(&observed_hash)
        .bind(retention_until)
        .bind(observed_at.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(IdentityObservation::Inserted)
}

/// Trim a Node's block identity window back to [`MAX_WINDOW_HEIGHTS`] if it
/// grew past the bound. Returns `true` when rows were trimmed.
pub(crate) async fn trim_block_identity_window(
    tx: &mut Transaction<'_, Any>,
    node_id: &str,
) -> Result<bool, sqlx::Error> {
    let cutoff: Option<i64> = sqlx::query_scalar(
        "SELECT height FROM block_identity_window WHERE node_id=$1 ORDER BY height DESC LIMIT 1 OFFSET $2",
    )
    .bind(node_id)
    .bind(MAX_WINDOW_HEIGHTS)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(cutoff_height) = cutoff else {
        return Ok(false);
    };
    sqlx::query("DELETE FROM block_identity_window WHERE node_id=$1 AND height <= $2")
        .bind(node_id)
        .bind(cutoff_height)
        .execute(&mut **tx)
        .await?;
    Ok(true)
}

/// Record the identity evidence one Block Summary adds to its Node's window,
/// pruning expired rows and trimming the window in one call.
#[cfg(test)]
pub(crate) async fn observe_block_identity(
    tx: &mut Transaction<'_, Any>,
    sample: &platpulse_core::block::BlockSummary,
    observed_at: Rfc3339,
    received_at: &str,
) -> Result<bool, sqlx::Error> {
    let node_id = sample.node_id.to_string();
    prune_expired_block_identity(tx, &node_id, received_at).await?;
    let observation = observe_block_identity_sample(tx, sample, observed_at, received_at).await?;
    if observation == IdentityObservation::Inserted {
        trim_block_identity_window(tx, &node_id).await?;
    }
    Ok(observation == IdentityObservation::Diverged)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The widest reason this can render is four differing fields with 32-byte
    /// hashes on both sides. It must stay inside the bounded diagnostic budget
    /// the Receipt contract validates against, in every classification and
    /// after redaction.
    #[test]
    pub(super) fn identity_rejection_reason_stays_inside_the_diagnostic_budget() {
        let hex = |lead: char| format!("0x{}", lead.to_string().repeat(64));
        let field =
            |name: &'static str, stamped: String, registered: String| StampedIdentityField {
                field: name,
                stamped,
                registered,
            };
        for divergence in [
            StampDivergence::StaleStamp,
            StampDivergence::NetworkConflict,
            StampDivergence::Unobserved,
        ] {
            let rejection = BlockIdentityRejection {
                fields: vec![
                    field("genesis_hash", hex('a'), hex('b')),
                    field(
                        "chain_id",
                        "18446744073709551615".to_owned(),
                        "210425".to_owned(),
                    ),
                    field(
                        "p2p_network_id",
                        "18446744073709551615".to_owned(),
                        "210425".to_owned(),
                    ),
                    field("address_hrp", hex('c'), hex('d')),
                ],
                divergence,
            };
            let reason = crate::redaction::redact_sensitive(&rejection.reason());
            assert!(
                reason.len() <= platpulse_core::protocol::MAX_ERROR_MESSAGE_BYTES,
                "{:?}: {} bytes",
                divergence,
                reason.len()
            );
        }
    }
}
