//! Block-series aggregate tiers (issue #248, ADR 0012, webui.md
//! §15.38).
//!
//! Block interval and Transactions / block are derived from `block_summaries`,
//! which has no tier of its own and holds roughly 600,000 rows per Node over
//! seven days. Bucketing those rows for each anonymous Public request would
//! derive a grain at read time and let the request choose its own cost, so the
//! Server keeps write-time tiers instead (migration 0075): the 1-minute and
//! 5-minute buckets of `node_block_aggregates`, advanced inside the receipt
//! transaction that accepted the block.
//!
//! The module has two halves. [`record_accepted_block`] is called by Report
//! Ingestion right after a Block Summary row was inserted - and only then - so
//! the tiers inherit Block history dedup instead of re-implementing it: a plain
//! resync replay, a repeated height and a Replay never reach it, and an
//! `OpenRecoverableGap` backfill reaches it exactly once per height.
//! [`load_block_window`] answers one fixed Public Metric Window from exactly one
//! tier and judges its silences with the same long-history rule the sample
//! series use (`metric_history::judge_fixed_window`).

use sqlx::{Any, AnyPool, Transaction};
use time::OffsetDateTime;

use crate::auth::format_rfc3339;
use crate::metric_history::{
    self, AGGREGATE_GRAINS, GRAIN_RAW, MetricRange, MetricRangePoint, MetricRangeSegment,
    MetricSample, SOURCE_AGGREGATE, SOURCE_RAW, WindowTier,
};

/// One Block Summary the Server has just accepted as new.
#[derive(Debug, Clone, Copy)]
pub struct AcceptedBlock<'a> {
    pub node_id: &'a str,
    pub block_number: i64,
    pub block_timestamp_ms: i64,
    /// The Agent's observation instant: the instant the Live chart plots the
    /// block at, and so the instant its bucket is chosen by.
    pub observed_at: &'a str,
    pub transaction_count: i64,
}

/// The block timestamp and observation instant of one held height of a Node.
const HEIGHT_TIMESTAMP_SQL: &str = "SELECT block_timestamp_ms, observed_at FROM block_summaries WHERE node_id = $1 AND block_number = $2";

/// What a bucket already knows about its own continuity.
const BUCKET_GAP_STATE_SQL: &str = "SELECT first_observed_at, last_observed_at, max_gap_seconds FROM node_block_aggregates WHERE node_id = $1 AND grain_seconds = $2 AND bucket_start = $3";

/// The bucket upsert: one accepted block, with its interval when its parent is
/// already held. Each extreme is folded with a `CASE` comparison (SQL both
/// Storage Backends accept, ADR 0013), and a comparison with a NULL side is
/// never true, so the interval extremes fold through COALESCE: a bucket that held
/// no interval yet takes the arriving one, and an arriving block without one
/// leaves the bucket's as they were.
const BLOCK_UPSERT_SQL: &str = "INSERT INTO node_block_aggregates (node_id, grain_seconds, bucket_start, block_count, transaction_total, transaction_min, transaction_max, last_transaction_count, interval_count, interval_min_ms, interval_max_ms, last_interval_ms, last_interval_observed_at, first_observed_at, last_observed_at, last_received_at, max_gap_seconds, updated_at) VALUES ($1, $2, $3, 1, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17) ON CONFLICT (node_id, grain_seconds, bucket_start) DO UPDATE SET block_count = node_block_aggregates.block_count + 1, transaction_total = node_block_aggregates.transaction_total + excluded.transaction_total, transaction_min = CASE WHEN node_block_aggregates.transaction_min <= excluded.transaction_min THEN node_block_aggregates.transaction_min ELSE excluded.transaction_min END, transaction_max = CASE WHEN node_block_aggregates.transaction_max >= excluded.transaction_max THEN node_block_aggregates.transaction_max ELSE excluded.transaction_max END, last_transaction_count = CASE WHEN excluded.last_observed_at >= node_block_aggregates.last_observed_at THEN excluded.last_transaction_count ELSE node_block_aggregates.last_transaction_count END, interval_count = node_block_aggregates.interval_count + excluded.interval_count, interval_min_ms = CASE WHEN COALESCE(node_block_aggregates.interval_min_ms, excluded.interval_min_ms) <= COALESCE(excluded.interval_min_ms, node_block_aggregates.interval_min_ms) THEN COALESCE(node_block_aggregates.interval_min_ms, excluded.interval_min_ms) ELSE COALESCE(excluded.interval_min_ms, node_block_aggregates.interval_min_ms) END, interval_max_ms = CASE WHEN COALESCE(node_block_aggregates.interval_max_ms, excluded.interval_max_ms) >= COALESCE(excluded.interval_max_ms, node_block_aggregates.interval_max_ms) THEN COALESCE(node_block_aggregates.interval_max_ms, excluded.interval_max_ms) ELSE COALESCE(excluded.interval_max_ms, node_block_aggregates.interval_max_ms) END, last_interval_ms = CASE WHEN excluded.last_interval_observed_at IS NOT NULL AND (node_block_aggregates.last_interval_observed_at IS NULL OR excluded.last_interval_observed_at >= node_block_aggregates.last_interval_observed_at) THEN excluded.last_interval_ms ELSE node_block_aggregates.last_interval_ms END, last_interval_observed_at = CASE WHEN excluded.last_interval_observed_at IS NOT NULL AND (node_block_aggregates.last_interval_observed_at IS NULL OR excluded.last_interval_observed_at >= node_block_aggregates.last_interval_observed_at) THEN excluded.last_interval_observed_at ELSE node_block_aggregates.last_interval_observed_at END, first_observed_at = CASE WHEN node_block_aggregates.first_observed_at <= excluded.first_observed_at THEN node_block_aggregates.first_observed_at ELSE excluded.first_observed_at END, last_observed_at = CASE WHEN node_block_aggregates.last_observed_at >= excluded.last_observed_at THEN node_block_aggregates.last_observed_at ELSE excluded.last_observed_at END, last_received_at = CASE WHEN excluded.last_observed_at >= node_block_aggregates.last_observed_at THEN excluded.last_received_at ELSE node_block_aggregates.last_received_at END, max_gap_seconds = CASE WHEN node_block_aggregates.max_gap_seconds >= excluded.max_gap_seconds THEN node_block_aggregates.max_gap_seconds ELSE excluded.max_gap_seconds END, updated_at = excluded.updated_at";

/// Credit the interval of a block that was accepted before its parent, once
/// the parent arrives. Only an existing bucket is updated: a bucket retention
/// has already released is never re-created holding an interval and no block,
/// and the `interval_count < block_count` guard keeps the bucket from claiming
/// more intervals than the blocks it counted.
const CHILD_INTERVAL_SQL: &str = "UPDATE node_block_aggregates SET interval_count = interval_count + 1, interval_min_ms = CASE WHEN COALESCE(interval_min_ms, $1) <= $2 THEN COALESCE(interval_min_ms, $1) ELSE $2 END, interval_max_ms = CASE WHEN COALESCE(interval_max_ms, $3) >= $4 THEN COALESCE(interval_max_ms, $3) ELSE $4 END, last_interval_ms = CASE WHEN last_interval_observed_at IS NULL OR $5 >= last_interval_observed_at THEN $6 ELSE last_interval_ms END, last_interval_observed_at = CASE WHEN last_interval_observed_at IS NULL OR $7 >= last_interval_observed_at THEN $8 ELSE last_interval_observed_at END, updated_at = $9 WHERE node_id = $10 AND grain_seconds = $11 AND bucket_start = $12 AND interval_count < block_count";

/// The interval between a block and its parent, by the Live rule: only a
/// strictly older parent timestamp gives one.
fn interval_ms(block_timestamp_ms: i64, parent_timestamp_ms: i64) -> Option<i64> {
    (block_timestamp_ms > parent_timestamp_ms).then(|| block_timestamp_ms - parent_timestamp_ms)
}

async fn held_block_times(
    tx: &mut Transaction<'_, Any>,
    node_id: &str,
    block_number: i64,
) -> Result<Option<(i64, String)>, sqlx::Error> {
    sqlx::query_as::<_, (i64, String)>(HEIGHT_TIMESTAMP_SQL)
        .bind(node_id)
        .bind(block_number)
        .fetch_optional(&mut **tx)
        .await
}

/// Accumulate one accepted block into both tiers.
///
/// The caller has just inserted the block's Block Summary in the same receipt
/// transaction and calls this only when that insert added a row, so a block the
/// dedup rules refused - a resync replay at or below the high-water mark, a
/// height already held, a Replay of a whole Report - never reaches the tiers,
/// and a rolled-back transaction leaves no bucket behind.
///
/// The block's interval comes from its parent's held timestamp. A block whose
/// child is already held (it arrived out of order, typically through an
/// `OpenRecoverableGap` backfill) also completes the child's interval, which is
/// credited to the bucket the child was counted in; whichever of the two
/// arrived second counts the interval, so it is counted once.
///
/// An observation instant that is not canonical contributes no bucket (the
/// alignment refuses it); stored instants are canonical by construction.
pub async fn record_accepted_block(
    tx: &mut Transaction<'_, Any>,
    block: AcceptedBlock<'_>,
    received_at: &str,
) -> Result<(), sqlx::Error> {
    let parent = match block.block_number.checked_sub(1) {
        Some(height) if height >= 0 => held_block_times(tx, block.node_id, height).await?,
        _ => None,
    };
    let interval =
        parent.and_then(|(parent_ms, _)| interval_ms(block.block_timestamp_ms, parent_ms));
    for grain_seconds in AGGREGATE_GRAINS {
        let Some(bucket_start) =
            metric_history::aligned_bucket_start(block.observed_at, grain_seconds)
        else {
            continue;
        };
        let stored = sqlx::query_as::<_, (String, String, i64)>(BUCKET_GAP_STATE_SQL)
            .bind(block.node_id)
            .bind(grain_seconds)
            .bind(&bucket_start)
            .fetch_optional(&mut **tx)
            .await?;
        let max_gap_seconds = stored.map_or(0, |(first, last, recorded)| {
            recorded.max(metric_history::candidate_gap_seconds(
                &first,
                &last,
                block.observed_at,
            ))
        });
        sqlx::query(BLOCK_UPSERT_SQL)
            .bind(block.node_id)
            .bind(grain_seconds)
            .bind(&bucket_start)
            .bind(block.transaction_count)
            .bind(block.transaction_count)
            .bind(block.transaction_count)
            .bind(block.transaction_count)
            .bind(i64::from(interval.is_some()))
            .bind(interval)
            .bind(interval)
            .bind(interval)
            .bind(interval.map(|_| block.observed_at))
            .bind(block.observed_at)
            .bind(block.observed_at)
            .bind(received_at)
            .bind(max_gap_seconds)
            .bind(received_at)
            .execute(&mut **tx)
            .await?;
    }
    let Some(child_height) = block.block_number.checked_add(1) else {
        return Ok(());
    };
    let Some((child_ms, child_observed_at)) =
        held_block_times(tx, block.node_id, child_height).await?
    else {
        return Ok(());
    };
    let Some(child_interval) = interval_ms(child_ms, block.block_timestamp_ms) else {
        return Ok(());
    };
    for grain_seconds in AGGREGATE_GRAINS {
        let Some(bucket_start) =
            metric_history::aligned_bucket_start(&child_observed_at, grain_seconds)
        else {
            continue;
        };
        sqlx::query(CHILD_INTERVAL_SQL)
            .bind(child_interval)
            .bind(child_interval)
            .bind(child_interval)
            .bind(child_interval)
            .bind(&child_observed_at)
            .bind(child_interval)
            .bind(&child_observed_at)
            .bind(&child_observed_at)
            .bind(received_at)
            .bind(block.node_id)
            .bind(grain_seconds)
            .bind(&bucket_start)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Owned form of [`AcceptedBlock`] for batched write-time tier accumulation.
#[derive(Debug, Clone)]
pub struct AcceptedBlockOwned {
    pub node_id: String,
    pub block_number: i64,
    pub block_timestamp_ms: i64,
    pub observed_at: String,
    pub transaction_count: i64,
}

#[cfg(test)]
pub async fn record_accepted_blocks_batch(
    tx: &mut Transaction<'_, Any>,
    blocks: &[AcceptedBlockOwned],
    received_at: &str,
) -> Result<(), sqlx::Error> {
    let empty_neighbors = std::collections::HashMap::new();
    let empty_buckets = std::collections::HashMap::new();
    let _ = record_accepted_blocks_batch_with_cache(
        tx,
        blocks,
        received_at,
        false,
        &empty_neighbors,
        &empty_buckets,
    )
    .await?;
    Ok(())
}

/// Cached `(first_observed_at, last_observed_at, max_gap_seconds)` summary for one bucket.
pub(crate) type BlockAggBucketSummary = (String, String, i64);
/// Cached block aggregate bucket gap summaries keyed by `(grain_seconds, bucket_start)`.
pub(crate) type BlockAggBucketMap = std::collections::HashMap<(i64, String), BlockAggBucketSummary>;

/// Output of [`record_accepted_blocks_batch_with_cache`] for post-commit cache apply.
#[derive(Debug, Default)]
pub(crate) struct BlockAggregateCacheOutput {
    pub(crate) last_accepted: std::collections::HashMap<String, (i64, i64, String)>,
    pub(crate) updated_buckets: std::collections::HashMap<String, BlockAggBucketMap>,
}

/// Accumulate a batch of newly inserted blocks into both aggregate tiers inside
/// the caller's receipt transaction, folding identical buckets in Rust and
/// reusing cached last-accepted neighbor & bucket gap summaries when present.
pub(crate) async fn record_accepted_blocks_batch_with_cache(
    tx: &mut Transaction<'_, Any>,
    blocks: &[AcceptedBlockOwned],
    received_at: &str,
    strictly_above_hwm: bool,
    cached_last_accepted: &std::collections::HashMap<String, (i64, i64, String)>,
    cached_buckets: &std::collections::HashMap<String, BlockAggBucketMap>,
) -> Result<BlockAggregateCacheOutput, sqlx::Error> {
    let mut cache_out = BlockAggregateCacheOutput::default();
    if blocks.is_empty() {
        return Ok(cache_out);
    }

    // 1. Index blocks present in this batch for intra-batch parent intervals.
    let mut batch_times: std::collections::HashMap<(&str, i64), (i64, &str)> =
        std::collections::HashMap::with_capacity(blocks.len());
    let mut db_neighbors: std::collections::HashMap<(String, i64), (i64, String)> =
        std::collections::HashMap::new();
    for (nid, (h, ts_ms, obs)) in cached_last_accepted {
        db_neighbors.insert((nid.clone(), *h), (*ts_ms, obs.clone()));
    }
    for block in blocks {
        batch_times.insert(
            (block.node_id.as_str(), block.block_number),
            (block.block_timestamp_ms, block.observed_at.as_str()),
        );
        cache_out
            .last_accepted
            .entry(block.node_id.clone())
            .and_modify(|cur| {
                if block.block_number > cur.0 {
                    *cur = (
                        block.block_number,
                        block.block_timestamp_ms,
                        block.observed_at.clone(),
                    );
                }
            })
            .or_insert_with(|| {
                (
                    block.block_number,
                    block.block_timestamp_ms,
                    block.observed_at.clone(),
                )
            });
    }

    // 2. Collect missing parent (h - 1) and child (h + 1) heights from DB.
    let mut missing_neighbors: std::collections::BTreeSet<(&str, i64)> =
        std::collections::BTreeSet::new();
    for block in blocks {
        if let Some(parent_h) = block.block_number.checked_sub(1)
            && parent_h >= 0
            && !batch_times.contains_key(&(block.node_id.as_str(), parent_h))
            && !db_neighbors.contains_key(&(block.node_id.clone(), parent_h))
        {
            missing_neighbors.insert((block.node_id.as_str(), parent_h));
        }
        if !strictly_above_hwm
            && let Some(child_h) = block.block_number.checked_add(1)
            && !batch_times.contains_key(&(block.node_id.as_str(), child_h))
            && !db_neighbors.contains_key(&(block.node_id.clone(), child_h))
        {
            missing_neighbors.insert((block.node_id.as_str(), child_h));
        }
    }

    let neighbor_list: Vec<(&str, i64)> = missing_neighbors.into_iter().collect();
    for chunk in neighbor_list.chunks(200) {
        let clauses = std::iter::repeat_n("(node_id = ? AND block_number = ?)", chunk.len())
            .collect::<Vec<_>>()
            .join(" OR ");
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "SELECT node_id, block_number, block_timestamp_ms, observed_at FROM block_summaries WHERE {clauses}"
            ),
        );
        let mut query = sqlx::query_as::<_, (String, i64, i64, String)>(&sql);
        for (node_id, height) in chunk {
            query = query.bind(*node_id).bind(*height);
        }
        for (node_id, height, ts_ms, observed_at) in query.fetch_all(&mut **tx).await? {
            db_neighbors.insert((node_id, height), (ts_ms, observed_at));
        }
    }

    // 3. Batch-load existing bucket gap state for every distinct (node, grain, bucket_start).
    let mut bucket_keys: std::collections::BTreeSet<(&str, i64, String)> =
        std::collections::BTreeSet::new();
    let mut block_intervals: Vec<Option<i64>> = Vec::with_capacity(blocks.len());
    let mut aligned: Vec<(usize, i64, String)> =
        Vec::with_capacity(blocks.len() * AGGREGATE_GRAINS.len());
    for (idx, block) in blocks.iter().enumerate() {
        let parent_ms = block.block_number.checked_sub(1).and_then(|parent_h| {
            if parent_h < 0 {
                return None;
            }
            batch_times
                .get(&(block.node_id.as_str(), parent_h))
                .map(|(ts_ms, _)| *ts_ms)
                .or_else(|| {
                    db_neighbors
                        .get(&(block.node_id.clone(), parent_h))
                        .map(|(ts_ms, _)| *ts_ms)
                })
        });
        block_intervals.push(parent_ms.and_then(|pm| interval_ms(block.block_timestamp_ms, pm)));
        for grain_seconds in AGGREGATE_GRAINS {
            if let Some(bucket_start) =
                metric_history::aligned_bucket_start(&block.observed_at, grain_seconds)
            {
                bucket_keys.insert((block.node_id.as_str(), grain_seconds, bucket_start.clone()));
                aligned.push((idx, grain_seconds, bucket_start));
            }
        }
    }

    let mut bucket_state: std::collections::HashMap<(String, i64, String), (String, String, i64)> =
        std::collections::HashMap::new();
    let mut missing_keys: Vec<(&str, i64, String)> = Vec::new();
    for (node_id, grain, start) in bucket_keys {
        if let Some(node_map) = cached_buckets.get(node_id)
            && let Some(entry) = node_map.get(&(grain, start.clone()))
        {
            bucket_state.insert((node_id.to_owned(), grain, start), entry.clone());
        } else {
            missing_keys.push((node_id, grain, start));
        }
    }
    for chunk in missing_keys.chunks(150) {
        let clauses = std::iter::repeat_n(
            "(node_id = ? AND grain_seconds = ? AND bucket_start = ?)",
            chunk.len(),
        )
        .collect::<Vec<_>>()
        .join(" OR ");
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "SELECT node_id, grain_seconds, bucket_start, first_observed_at, last_observed_at, max_gap_seconds FROM node_block_aggregates WHERE {clauses}"
            ),
        );
        let mut query = sqlx::query_as::<_, (String, i64, String, String, String, i64)>(&sql);
        for (node_id, grain, start) in chunk {
            query = query.bind(*node_id).bind(*grain).bind(start);
        }
        for (node_id, grain, start, first, last, max_gap) in query.fetch_all(&mut **tx).await? {
            bucket_state.insert((node_id, grain, start), (first, last, max_gap));
        }
    }

    // 4. Fold per unique bucket in Rust and flush multi-row upserts.
    struct BlockAggDelta<'a> {
        node_id: &'a str,
        grain_seconds: i64,
        bucket_start: String,
        block_count: i64,
        transaction_total: i64,
        transaction_min: i64,
        transaction_max: i64,
        last_transaction_count: i64,
        interval_count: i64,
        interval_min_ms: Option<i64>,
        interval_max_ms: Option<i64>,
        last_interval_ms: Option<i64>,
        last_interval_observed_at: Option<&'a str>,
        first_observed_at: &'a str,
        last_observed_at: &'a str,
        max_gap_seconds: i64,
        gap_first: String,
        gap_last: String,
    }
    let mut deltas: std::collections::BTreeMap<(&str, i64, String), BlockAggDelta<'_>> =
        std::collections::BTreeMap::new();
    for (idx, grain_seconds, bucket_start) in aligned {
        let block = &blocks[idx];
        let interval = block_intervals[idx];
        let key = (block.node_id.as_str(), grain_seconds, bucket_start);
        if let Some(delta) = deltas.get_mut(&key) {
            let gap = metric_history::candidate_gap_seconds(
                &delta.gap_first,
                &delta.gap_last,
                &block.observed_at,
            );
            delta.max_gap_seconds = delta.max_gap_seconds.max(gap);
            if block.observed_at < delta.gap_first {
                delta.gap_first.clone_from(&block.observed_at);
            }
            if block.observed_at > delta.gap_last {
                delta.gap_last.clone_from(&block.observed_at);
            }
            delta.block_count += 1;
            delta.transaction_total += block.transaction_count;
            delta.transaction_min = delta.transaction_min.min(block.transaction_count);
            delta.transaction_max = delta.transaction_max.max(block.transaction_count);
            if block.observed_at.as_str() >= delta.last_observed_at {
                delta.last_observed_at = block.observed_at.as_str();
                delta.last_transaction_count = block.transaction_count;
            }
            if block.observed_at.as_str() < delta.first_observed_at {
                delta.first_observed_at = block.observed_at.as_str();
            }
            if let Some(iv) = interval {
                delta.interval_count += 1;
                delta.interval_min_ms = Some(delta.interval_min_ms.map_or(iv, |m| m.min(iv)));
                delta.interval_max_ms = Some(delta.interval_max_ms.map_or(iv, |m| m.max(iv)));
                if delta
                    .last_interval_observed_at
                    .is_none_or(|prev| block.observed_at.as_str() >= prev)
                {
                    delta.last_interval_ms = Some(iv);
                    delta.last_interval_observed_at = Some(block.observed_at.as_str());
                }
            }
        } else {
            let (max_gap_seconds, gap_first, gap_last) =
                match bucket_state.get(&(block.node_id.clone(), grain_seconds, key.2.clone())) {
                    Some((db_first, db_last, recorded)) => {
                        let gap = (*recorded).max(metric_history::candidate_gap_seconds(
                            db_first,
                            db_last,
                            &block.observed_at,
                        ));
                        let gf = if block.observed_at < *db_first {
                            block.observed_at.clone()
                        } else {
                            db_first.clone()
                        };
                        let gl = if block.observed_at > *db_last {
                            block.observed_at.clone()
                        } else {
                            db_last.clone()
                        };
                        (gap, gf, gl)
                    }
                    None => (0, block.observed_at.clone(), block.observed_at.clone()),
                };
            deltas.insert(
                key.clone(),
                BlockAggDelta {
                    node_id: block.node_id.as_str(),
                    grain_seconds,
                    bucket_start: key.2,
                    block_count: 1,
                    transaction_total: block.transaction_count,
                    transaction_min: block.transaction_count,
                    transaction_max: block.transaction_count,
                    last_transaction_count: block.transaction_count,
                    interval_count: i64::from(interval.is_some()),
                    interval_min_ms: interval,
                    interval_max_ms: interval,
                    last_interval_ms: interval,
                    last_interval_observed_at: interval.map(|_| block.observed_at.as_str()),
                    first_observed_at: block.observed_at.as_str(),
                    last_observed_at: block.observed_at.as_str(),
                    max_gap_seconds,
                    gap_first,
                    gap_last,
                },
            );
        }
    }

    let delta_list: Vec<BlockAggDelta<'_>> = deltas.into_values().collect();
    for chunk in delta_list.chunks(40) {
        let values = crate::database::row_placeholders(18, chunk.len());
        let sql = crate::database::bind_placeholders_owned(
            tx,
            format!(
                "INSERT INTO node_block_aggregates (node_id, grain_seconds, bucket_start, block_count, transaction_total, transaction_min, transaction_max, last_transaction_count, interval_count, interval_min_ms, interval_max_ms, last_interval_ms, last_interval_observed_at, first_observed_at, last_observed_at, last_received_at, max_gap_seconds, updated_at) VALUES {values} ON CONFLICT (node_id, grain_seconds, bucket_start) DO UPDATE SET block_count = node_block_aggregates.block_count + excluded.block_count, transaction_total = node_block_aggregates.transaction_total + excluded.transaction_total, transaction_min = CASE WHEN node_block_aggregates.transaction_min <= excluded.transaction_min THEN node_block_aggregates.transaction_min ELSE excluded.transaction_min END, transaction_max = CASE WHEN node_block_aggregates.transaction_max >= excluded.transaction_max THEN node_block_aggregates.transaction_max ELSE excluded.transaction_max END, last_transaction_count = CASE WHEN excluded.last_observed_at >= node_block_aggregates.last_observed_at THEN excluded.last_transaction_count ELSE node_block_aggregates.last_transaction_count END, interval_count = node_block_aggregates.interval_count + excluded.interval_count, interval_min_ms = CASE WHEN COALESCE(node_block_aggregates.interval_min_ms, excluded.interval_min_ms) <= COALESCE(excluded.interval_min_ms, node_block_aggregates.interval_min_ms) THEN COALESCE(node_block_aggregates.interval_min_ms, excluded.interval_min_ms) ELSE COALESCE(excluded.interval_min_ms, node_block_aggregates.interval_min_ms) END, interval_max_ms = CASE WHEN COALESCE(node_block_aggregates.interval_max_ms, excluded.interval_max_ms) >= COALESCE(excluded.interval_max_ms, node_block_aggregates.interval_max_ms) THEN COALESCE(node_block_aggregates.interval_max_ms, excluded.interval_max_ms) ELSE COALESCE(excluded.interval_max_ms, node_block_aggregates.interval_max_ms) END, last_interval_ms = CASE WHEN excluded.last_interval_observed_at IS NOT NULL AND (node_block_aggregates.last_interval_observed_at IS NULL OR excluded.last_interval_observed_at >= node_block_aggregates.last_interval_observed_at) THEN excluded.last_interval_ms ELSE node_block_aggregates.last_interval_ms END, last_interval_observed_at = CASE WHEN excluded.last_interval_observed_at IS NOT NULL AND (node_block_aggregates.last_interval_observed_at IS NULL OR excluded.last_interval_observed_at >= node_block_aggregates.last_interval_observed_at) THEN excluded.last_interval_observed_at ELSE node_block_aggregates.last_interval_observed_at END, first_observed_at = CASE WHEN node_block_aggregates.first_observed_at <= excluded.first_observed_at THEN node_block_aggregates.first_observed_at ELSE excluded.first_observed_at END, last_observed_at = CASE WHEN node_block_aggregates.last_observed_at >= excluded.last_observed_at THEN node_block_aggregates.last_observed_at ELSE excluded.last_observed_at END, last_received_at = CASE WHEN excluded.last_observed_at >= node_block_aggregates.last_observed_at THEN excluded.last_received_at ELSE node_block_aggregates.last_received_at END, max_gap_seconds = CASE WHEN node_block_aggregates.max_gap_seconds >= excluded.max_gap_seconds THEN node_block_aggregates.max_gap_seconds ELSE excluded.max_gap_seconds END, updated_at = excluded.updated_at"
            ),
        );
        let mut query = sqlx::query(&sql);
        for d in chunk {
            query = query
                .bind(d.node_id)
                .bind(d.grain_seconds)
                .bind(&d.bucket_start)
                .bind(d.block_count)
                .bind(d.transaction_total)
                .bind(d.transaction_min)
                .bind(d.transaction_max)
                .bind(d.last_transaction_count)
                .bind(d.interval_count)
                .bind(d.interval_min_ms)
                .bind(d.interval_max_ms)
                .bind(d.last_interval_ms)
                .bind(d.last_interval_observed_at)
                .bind(d.first_observed_at)
                .bind(d.last_observed_at)
                .bind(received_at)
                .bind(d.max_gap_seconds)
                .bind(received_at);
        }
        query.execute(&mut **tx).await?;
    }

    for d in &delta_list {
        let entry = cache_out
            .updated_buckets
            .entry(d.node_id.to_owned())
            .or_default();
        entry.insert(
            (d.grain_seconds, d.bucket_start.clone()),
            (d.gap_first.clone(), d.gap_last.clone(), d.max_gap_seconds),
        );
    }

    // 5. Credit any already-stored DB child whose parent arrived out of order.
    if !strictly_above_hwm {
        for block in blocks {
            let Some(child_height) = block.block_number.checked_add(1) else {
                continue;
            };
            if batch_times.contains_key(&(block.node_id.as_str(), child_height)) {
                continue;
            }
            let Some((child_ms, child_observed_at)) =
                db_neighbors.get(&(block.node_id.clone(), child_height))
            else {
                continue;
            };
            let Some(child_interval) = interval_ms(*child_ms, block.block_timestamp_ms) else {
                continue;
            };
            for grain_seconds in AGGREGATE_GRAINS {
                let Some(bucket_start) =
                    metric_history::aligned_bucket_start(child_observed_at, grain_seconds)
                else {
                    continue;
                };
                sqlx::query(CHILD_INTERVAL_SQL)
                    .bind(child_interval)
                    .bind(child_interval)
                    .bind(child_interval)
                    .bind(child_interval)
                    .bind(child_observed_at)
                    .bind(child_interval)
                    .bind(child_observed_at)
                    .bind(child_observed_at)
                    .bind(received_at)
                    .bind(&block.node_id)
                    .bind(grain_seconds)
                    .bind(&bucket_start)
                    .execute(&mut **tx)
                    .await?;
            }
        }
    }
    Ok(cache_out)
}

/// One fixed Public window of the two block series.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockWindow {
    /// Block interval, in milliseconds: raw blocks with a known parent, or the
    /// buckets that counted at least one interval.
    pub block_interval_ms: MetricRange,
    /// Transactions per block: raw blocks, or every bucket.
    pub transaction_count: MetricRange,
    /// The transaction total of each `transaction_count` point, in the same
    /// order: `Some` for a bucket, `None` for a raw block, whose own count is
    /// its value.
    pub transaction_totals: Vec<Option<i64>>,
}

/// Everything the block window reader needs.
#[derive(Debug, Clone, Copy)]
pub struct BlockWindowQuery<'a> {
    pub node_id: &'a str,
    /// The window's older end, inclusive; a bucket boundary for a bucket tier.
    pub from: OffsetDateTime,
    /// The window's newer end, inclusive.
    pub to: OffsetDateTime,
    pub tier: WindowTier,
    /// The largest number of points a series may carry; the newest are kept.
    pub limit: i64,
}

/// The held Block Summaries one Node observed inside the window, newest first so
/// the limit is spent on the newest evidence, with their Live-rule interval to
/// the held parent.
///
/// The range is read through `block_summaries_observed_idx` (migration 0075),
/// so it is bounded by the window itself: a block backfilled at a low height is
/// found by the instant it was observed, and a quiet Node is never scanned.
///
/// The index is left to the planner: `INDEXED BY` is SQLite-only, and the
/// portable SQL the two Storage Backends share cannot name an index (ADR 0013).
const RAW_BLOCK_SQL: &str = "SELECT current.observed_at, current.accepted_at, CASE WHEN previous.block_timestamp_ms IS NOT NULL AND current.block_timestamp_ms > previous.block_timestamp_ms THEN current.block_timestamp_ms - previous.block_timestamp_ms ELSE NULL END, current.transaction_count FROM block_summaries AS current LEFT JOIN block_summaries AS previous ON previous.node_id = current.node_id AND previous.block_number = current.block_number - 1 WHERE current.node_id = $1 AND current.observed_at >= $2 AND current.observed_at <= $3 ORDER BY current.observed_at DESC, current.block_number DESC LIMIT $4";

/// The buckets of one tier over one stretch, newest first so the limit is spent
/// on the newest evidence. Served by the primary key.
const RANGE_BUCKET_SQL: &str = "SELECT bucket_start, block_count, transaction_total, transaction_min, transaction_max, last_transaction_count, interval_count, interval_min_ms, interval_max_ms, last_interval_ms, first_observed_at, last_observed_at, last_received_at, max_gap_seconds FROM node_block_aggregates WHERE node_id = $1 AND grain_seconds = $2 AND bucket_start >= $3 AND bucket_start < $4 ORDER BY bucket_start DESC LIMIT $5";

type BucketRow = (
    String,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    String,
    String,
    String,
    i64,
);

fn raw_point(
    observed_at: &str,
    received_at: &str,
    value: f64,
    cadence_seconds: i64,
) -> MetricRangePoint {
    MetricRangePoint {
        instant: observed_at.to_owned(),
        grain: GRAIN_RAW,
        source: SOURCE_RAW,
        value,
        min_value: value,
        max_value: value,
        sample_count: 1,
        last_observed_at: observed_at.to_owned(),
        received_at: received_at.to_owned(),
        first_observed_at: observed_at.to_owned(),
        max_gap_seconds: 0,
        cadence_seconds,
        judged_cadence_seconds: 0,
    }
}

fn judged_range(
    mut points: Vec<MetricRangePoint>,
    tier: WindowTier,
    from: &str,
    to: &str,
    truncated: bool,
) -> MetricRange {
    // Low-space protection never pauses Block Summaries (it pauses optional
    // metric history), so no protection pause can explain a block silence:
    // every silence is a collection gap.
    let continuity = metric_history::judge_fixed_window(&mut points, &[], from, to);
    let grain_seconds = tier.grain_seconds();
    let segments = vec![MetricRangeSegment {
        grain: tier.grain_label(),
        source: if grain_seconds == 0 {
            SOURCE_RAW
        } else {
            SOURCE_AGGREGATE
        },
        from: from.to_owned(),
        to: to.to_owned(),
        point_count: points.len() as i64,
        truncated,
    }];
    MetricRange {
        points,
        segments,
        // The block series have no value-less ledger: block_summaries is
        // their only record (see `public_projection::metrics::metric_series_has_ledger`).
        ledger: None,
        gaps: continuity.gaps,
        coverage_seconds: continuity.coverage_seconds,
        truncated,
        continuation: None,
    }
}

/// Answer one fixed window of both block series from exactly one tier
/// (ADR 0012, issue #248).
///
/// Raw (the 1-hour preset) reads the newest held Block Summaries of the Node,
/// with the interval derived from the parent row as the Live answer does. A
/// bucket tier reads only what the Server wrote while the blocks arrived: a
/// bucket's interval point is drawn by its maximum interval, its transaction
/// point by the most transactions one block of the bucket carried, and a
/// stretch the tier holds nothing for - including everything from before
/// migration 0075, which backfilled nothing - is answered as unobserved.
pub async fn load_block_window(
    pool: &AnyPool,
    query: BlockWindowQuery<'_>,
) -> Result<BlockWindow, sqlx::Error> {
    let limit = query.limit.max(0);
    let from = format_rfc3339(query.from);
    let to = format_rfc3339(query.to);
    if from > to {
        return Ok(BlockWindow {
            block_interval_ms: judged_range(Vec::new(), query.tier, &from, &to, false),
            transaction_count: judged_range(Vec::new(), query.tier, &from, &to, false),
            transaction_totals: Vec::new(),
        });
    }
    let grain_seconds = query.tier.grain_seconds();
    if grain_seconds == 0 {
        let mut rows = sqlx::query_as::<_, (String, String, Option<i64>, i64)>(RAW_BLOCK_SQL)
            .bind(query.node_id)
            .bind(&from)
            .bind(&to)
            .bind(limit + 1)
            .fetch_all(pool)
            .await?;
        // More blocks inside the window than the answer may carry: the oldest
        // fall away, which the segment states.
        let truncated = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        rows.reverse();
        let samples = |values: Vec<(&String, &String, f64)>| -> Vec<MetricSample> {
            values
                .into_iter()
                .map(|(observed_at, received_at, value)| MetricSample {
                    observed_at: observed_at.clone(),
                    received_at: received_at.clone(),
                    value,
                })
                .collect()
        };
        let intervals = samples(
            rows.iter()
                .filter_map(|(observed, accepted, interval, _)| {
                    interval.map(|value| (observed, accepted, value as f64))
                })
                .collect(),
        );
        let transactions = samples(
            rows.iter()
                .map(|(observed, accepted, _, count)| (observed, accepted, *count as f64))
                .collect(),
        );
        let points = |samples: Vec<MetricSample>| -> Vec<MetricRangePoint> {
            let cadence = metric_history::observed_cadence_seconds(&samples);
            samples
                .iter()
                .map(|sample| {
                    raw_point(
                        &sample.observed_at,
                        &sample.received_at,
                        sample.value,
                        cadence,
                    )
                })
                .collect()
        };
        let interval_points = points(intervals);
        let transaction_points = points(transactions);
        let totals = vec![None; transaction_points.len()];
        return Ok(BlockWindow {
            block_interval_ms: judged_range(interval_points, query.tier, &from, &to, truncated),
            transaction_count: judged_range(transaction_points, query.tier, &from, &to, truncated),
            transaction_totals: totals,
        });
    }
    // The bucket table bounds a tier by bucket start with an exclusive ceiling;
    // the window's own end is inclusive, so a bucket that opened exactly at
    // `to` is answered.
    let ceiling = format_rfc3339(query.to + time::Duration::seconds(1));
    let mut rows = sqlx::query_as::<_, BucketRow>(RANGE_BUCKET_SQL)
        .bind(query.node_id)
        .bind(grain_seconds)
        .bind(&from)
        .bind(&ceiling)
        .bind(limit + 1)
        .fetch_all(pool)
        .await?;
    let truncated = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    rows.reverse();
    let mut interval_points = Vec::new();
    let mut transaction_points = Vec::with_capacity(rows.len());
    let mut totals = Vec::with_capacity(rows.len());
    for (
        bucket_start,
        block_count,
        transaction_total,
        transaction_min,
        transaction_max,
        last_transaction_count,
        interval_count,
        interval_min_ms,
        interval_max_ms,
        last_interval_ms,
        first_observed_at,
        last_observed_at,
        last_received_at,
        max_gap_seconds,
    ) in rows
    {
        let bucket_point = |value: i64, min: i64, max: i64, count: i64| MetricRangePoint {
            instant: bucket_start.clone(),
            grain: query.tier.grain_label(),
            source: SOURCE_AGGREGATE,
            value: value as f64,
            min_value: min as f64,
            max_value: max as f64,
            sample_count: count,
            last_observed_at: last_observed_at.clone(),
            received_at: last_received_at.clone(),
            first_observed_at: first_observed_at.clone(),
            max_gap_seconds,
            cadence_seconds: grain_seconds,
            judged_cadence_seconds: 0,
        };
        if let (true, Some(min), Some(max), Some(last)) = (
            interval_count > 0,
            interval_min_ms,
            interval_max_ms,
            last_interval_ms,
        ) {
            interval_points.push(bucket_point(last, min, max, interval_count));
        }
        transaction_points.push(bucket_point(
            last_transaction_count,
            transaction_min,
            transaction_max,
            block_count,
        ));
        totals.push(Some(transaction_total));
    }
    Ok(BlockWindow {
        block_interval_ms: judged_range(interval_points, query.tier, &from, &to, truncated),
        transaction_count: judged_range(transaction_points, query.tier, &from, &to, truncated),
        transaction_totals: totals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn record_accepted_blocks_batch_folds_intra_batch_and_credits_db_child() {
        let (_dir, db) = crate::test_support::test_database().await;
        let pool = db.pool();
        sqlx::query("INSERT INTO agents (agent_id, agent_epoch, created_at, updated_at) VALUES ('a1', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO networks (network_key, display_name, genesis_hash, chain_id, p2p_network_id, address_hrp, created_at, updated_at) VALUES ('mainnet', 'Main', '0xgenesis', 1, 1, 'lat', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO nodes (node_id, agent_id, network_key, rpc_endpoint, lifecycle, visibility, inventory_revision, first_seen_at, updated_at) VALUES ('n1', 'a1', 'mainnet', 'ws://127.0.0.1:1', 'active', 'private', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(pool)
            .await
            .unwrap();

        // Pre-seed height 103 in block_summaries and node_block_aggregates so
        // backfilling 102 in the batch credits 103's interval once.
        sqlx::query("INSERT INTO block_summaries (node_id, block_number, block_hash, parent_hash, network_genesis_hash, network_chain_id, network_p2p_network_id, network_address_hrp, block_timestamp_ms, observed_at, transaction_count, source, coinbase, seal_signer_match, protocol_proposer_kind, attribution_reason, accepted_at) VALUES ('n1', 103, '0xh103', '0xh102', '0xgenesis', 1, 1, 'lat', 4000, '2026-12-30T10:00:04Z', 10, 'subscription', '0x0000000000000000000000000000000000000000', 'unknown', 'unknown', 't', '2026-12-30T10:00:04Z')")
            .execute(pool)
            .await
            .unwrap();
        let mut tx = crate::database::begin(pool).await.unwrap();
        record_accepted_block(
            &mut tx,
            AcceptedBlock {
                node_id: "n1",
                block_number: 103,
                block_timestamp_ms: 4000,
                observed_at: "2026-12-30T10:00:04Z",
                transaction_count: 10,
            },
            "2026-12-30T10:00:04Z",
        )
        .await
        .unwrap();
        let batch = vec![
            AcceptedBlockOwned {
                node_id: "n1".to_owned(),
                block_number: 100,
                block_timestamp_ms: 1000,
                observed_at: "2026-12-30T10:00:01Z".to_owned(),
                transaction_count: 2,
            },
            AcceptedBlockOwned {
                node_id: "n1".to_owned(),
                block_number: 101,
                block_timestamp_ms: 2100,
                observed_at: "2026-12-30T10:00:02Z".to_owned(),
                transaction_count: 4,
            },
            AcceptedBlockOwned {
                node_id: "n1".to_owned(),
                block_number: 102,
                block_timestamp_ms: 3000,
                observed_at: "2026-12-30T10:00:03Z".to_owned(),
                transaction_count: 6,
            },
        ];
        record_accepted_blocks_batch(&mut tx, &batch, "2026-12-30T10:00:05Z")
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let (block_count, tx_total, tx_min, tx_max, iv_count, iv_min, iv_max): (
            i64,
            i64,
            i64,
            i64,
            i64,
            Option<i64>,
            Option<i64>,
        ) = sqlx::query_as(
            "SELECT block_count, transaction_total, transaction_min, transaction_max, interval_count, interval_min_ms, interval_max_ms FROM node_block_aggregates WHERE node_id = 'n1' AND grain_seconds = 60 AND bucket_start = '2026-12-30T10:00:00Z'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(block_count, 4);
        assert_eq!(tx_total, 22);
        assert_eq!(tx_min, 2);
        assert_eq!(tx_max, 10);
        // Intervals: 101-100=1100, 102-101=900, 103-102=1000.
        assert_eq!(iv_count, 3);
        assert_eq!(iv_min, Some(900));
        assert_eq!(iv_max, Some(1100));
    }
}
