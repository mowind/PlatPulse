//! Single-flight pre-serialized snapshot caches for hot Public Projection
//! reads (`GET /api/public/v1/networks` and `GET /api/public/v1/nodes/{id}/metrics`).
//!
//! Each entry stores raw JSON bytes, pre-compressed gzip bytes, and a strong
//! content-hash `ETag`. Concurrent misses collapse behind a single-flight lock;
//! errors (`Unavailable`) and missing resources (`None`) are never cached.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use axum::body::{Body, Bytes};
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use flate2::Compression;
use flate2::write::GzEncoder;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::geo::{GeoProvider, GeoStatus};
use crate::http::public::PublicMetricWindow;
use crate::public_projection::Unavailable;

const METRICS_CACHE_MAX_ENTRIES: usize = 256;
const METRICS_LOCK_STRIPES: usize = 16;

/// Pre-serialized and pre-compressed JSON payload with a strong content-hash ETag.
pub(crate) struct PreRenderedJson {
    raw_json: Bytes,
    gzip_json: Bytes,
    etag: HeaderValue,
}

impl PreRenderedJson {
    /// Serialize `value` once, pre-compress with gzip at fast level, and derive
    /// a strong quoted ETag from the first 16 bytes of its SHA-256 digest.
    pub(crate) fn from_serializable<T: Serialize>(value: &T) -> Result<Self, Unavailable> {
        let raw = serde_json::to_vec(value).map_err(|_| Unavailable)?;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&raw).map_err(|_| Unavailable)?;
        let gzip = encoder.finish().map_err(|_| Unavailable)?;
        let etag = compute_etag(&raw)?;
        Ok(Self {
            raw_json: Bytes::from(raw),
            gzip_json: Bytes::from(gzip),
            etag,
        })
    }
}

fn compute_etag(raw: &[u8]) -> Result<HeaderValue, Unavailable> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(raw);
    let mut buf = [0u8; 34];
    buf[0] = b'"';
    for (idx, byte) in digest[..16].iter().enumerate() {
        buf[1 + idx * 2] = HEX[(byte >> 4) as usize];
        buf[2 + idx * 2] = HEX[(byte & 0x0f) as usize];
    }
    buf[33] = b'"';
    HeaderValue::from_bytes(&buf).map_err(|_| Unavailable)
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for item in raw.split(',') {
            let mut parts = item.split(';');
            let Some(encoding) = parts.next().map(str::trim) else {
                continue;
            };
            if !encoding.eq_ignore_ascii_case("gzip") {
                continue;
            }
            let mut q = 1.0_f32;
            for param in parts {
                let param = param.trim();
                if let Some((name, val)) = param.split_once('=')
                    && name.trim().eq_ignore_ascii_case("q")
                {
                    q = val.trim().parse::<f32>().unwrap_or(0.0);
                }
            }
            if q > 0.0 {
                return true;
            }
        }
    }
    false
}

fn strip_weak_prefix(tag: &str) -> &str {
    tag.strip_prefix("W/")
        .or_else(|| tag.strip_prefix("w/"))
        .unwrap_or(tag)
}

fn if_none_match_matches(headers: &HeaderMap, etag: &HeaderValue) -> bool {
    let Ok(target) = etag.to_str() else {
        return false;
    };
    let target = strip_weak_prefix(target.trim());
    for value in headers.get_all(header::IF_NONE_MATCH) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for candidate in raw.split(',') {
            let candidate = candidate.trim();
            if candidate == "*" || strip_weak_prefix(candidate) == target {
                return true;
            }
        }
    }
    false
}

/// Serve a [`PreRenderedJson`] snapshot, honoring `If-None-Match` (`304`) and
/// serving pre-compressed gzip bytes zero-copy when accepted.
///
/// Setting `Content-Encoding: gzip` causes `tower_http::compression::CompressionLayer`
/// to skip re-compressing the response body.
pub(crate) fn respond_with_cached_json(
    headers: &HeaderMap,
    rendered: &PreRenderedJson,
) -> Response {
    let vary = HeaderValue::from_static("accept-encoding");
    if if_none_match_matches(headers, &rendered.etag) {
        return (
            StatusCode::NOT_MODIFIED,
            [(header::ETAG, rendered.etag.clone()), (header::VARY, vary)],
            Body::empty(),
        )
            .into_response();
    }
    if accepts_gzip(headers) {
        (
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                ),
                (header::CONTENT_ENCODING, HeaderValue::from_static("gzip")),
                (header::ETAG, rendered.etag.clone()),
                (header::VARY, vary),
            ],
            Body::from(rendered.gzip_json.clone()),
        )
            .into_response()
    } else {
        (
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                ),
                (header::ETAG, rendered.etag.clone()),
                (header::VARY, vary),
            ],
            Body::from(rendered.raw_json.clone()),
        )
            .into_response()
    }
}

/// Cache key for the Public Networks snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NetworksSnapshotKey {
    pub(crate) realtime_cursor: u64,
    pub(crate) second_bucket: i64,
    pub(crate) geo_provider: GeoProvider,
    pub(crate) geo_status: GeoStatus,
    pub(crate) validator_freshness_seconds: i64,
}

struct NetworksSnapshotEntry {
    key: NetworksSnapshotKey,
    rendered: Arc<PreRenderedJson>,
}

/// Single-slot, single-flight snapshot cache for `GET /api/public/v1/networks`.
pub(crate) struct PublicNetworksCache {
    slot: RwLock<Option<Arc<NetworksSnapshotEntry>>>,
    rebuild_lock: tokio::sync::Mutex<()>,
    #[cfg(test)]
    rebuilds: AtomicU64,
}

impl Default for PublicNetworksCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PublicNetworksCache {
    pub(crate) fn new() -> Self {
        Self {
            slot: RwLock::new(None),
            rebuild_lock: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            rebuilds: AtomicU64::new(0),
        }
    }

    pub(crate) async fn get_or_build<T, F, Fut>(
        &self,
        key: NetworksSnapshotKey,
        current_cursor: impl Fn() -> u64,
        build: F,
    ) -> Result<Arc<PreRenderedJson>, Unavailable>
    where
        T: Serialize,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, Unavailable>>,
    {
        if let Some(hit) = self.get_if_matching(&key) {
            return Ok(hit);
        }
        let _guard = self.rebuild_lock.lock().await;
        if let Some(hit) = self.get_if_matching(&key) {
            return Ok(hit);
        }
        let build_cursor = current_cursor();
        let value = build().await?;
        let rendered = Arc::new(PreRenderedJson::from_serializable(&value)?);
        let entry = Arc::new(NetworksSnapshotEntry {
            key: NetworksSnapshotKey {
                realtime_cursor: build_cursor,
                ..key
            },
            rendered: Arc::clone(&rendered),
        });
        let mut slot = self
            .slot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Some(entry);
        #[cfg(test)]
        self.rebuilds.fetch_add(1, Ordering::AcqRel);
        Ok(rendered)
    }

    fn get_if_matching(&self, key: &NetworksSnapshotKey) -> Option<Arc<PreRenderedJson>> {
        let slot = self
            .slot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.as_ref()
            .filter(|entry| {
                entry.key.realtime_cursor >= key.realtime_cursor
                    && entry.key.second_bucket == key.second_bucket
                    && entry.key.geo_provider == key.geo_provider
                    && entry.key.geo_status == key.geo_status
                    && entry.key.validator_freshness_seconds == key.validator_freshness_seconds
            })
            .map(|entry| Arc::clone(&entry.rendered))
    }

    pub(crate) fn clear(&self) {
        *self
            .slot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    #[cfg(test)]
    pub(crate) fn rebuilds(&self) -> u64 {
        self.rebuilds.load(Ordering::Acquire)
    }
}

struct MetricsSnapshotEntry {
    realtime_cursor: u64,
    second_bucket: i64,
    rendered: Arc<PreRenderedJson>,
    last_used_seq: AtomicU64,
}

/// Bounded striped single-flight snapshot cache for
/// `GET /api/public/v1/nodes/{node_id}/metrics`.
pub(crate) struct PublicMetricsCache {
    entries: RwLock<HashMap<(String, PublicMetricWindow), MetricsSnapshotEntry>>,
    stripes: [tokio::sync::Mutex<()>; METRICS_LOCK_STRIPES],
    access_seq: AtomicU64,
    #[cfg(test)]
    rebuilds: AtomicU64,
}

impl Default for PublicMetricsCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PublicMetricsCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            stripes: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            access_seq: AtomicU64::new(0),
            #[cfg(test)]
            rebuilds: AtomicU64::new(0),
        }
    }

    pub(crate) async fn get_or_build<T, F, Fut>(
        &self,
        node_id: &str,
        window: PublicMetricWindow,
        realtime_cursor: u64,
        second_bucket: i64,
        current_cursor: impl Fn() -> u64,
        build: F,
    ) -> Result<Option<Arc<PreRenderedJson>>, Unavailable>
    where
        T: Serialize,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Option<T>, Unavailable>>,
    {
        if let Some(hit) = self.get_if_matching(node_id, window, realtime_cursor, second_bucket) {
            return Ok(Some(hit));
        }
        let stripe_idx = stripe_for(node_id, window);
        let _guard = self.stripes[stripe_idx].lock().await;
        if let Some(hit) = self.get_if_matching(node_id, window, realtime_cursor, second_bucket) {
            return Ok(Some(hit));
        }
        let build_cursor = current_cursor();
        let Some(value) = build().await? else {
            return Ok(None);
        };
        let rendered = Arc::new(PreRenderedJson::from_serializable(&value)?);
        let seq = self.access_seq.fetch_add(1, Ordering::Relaxed);
        let key = (node_id.to_owned(), window);
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !entries.contains_key(&key)
            && entries.len() >= METRICS_CACHE_MAX_ENTRIES
            && let Some(evict_key) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_seq.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone())
        {
            entries.remove(&evict_key);
        }
        entries.insert(
            key,
            MetricsSnapshotEntry {
                realtime_cursor: build_cursor,
                second_bucket,
                rendered: Arc::clone(&rendered),
                last_used_seq: AtomicU64::new(seq),
            },
        );
        #[cfg(test)]
        self.rebuilds.fetch_add(1, Ordering::AcqRel);
        Ok(Some(rendered))
    }

    fn get_if_matching(
        &self,
        node_id: &str,
        window: PublicMetricWindow,
        realtime_cursor: u64,
        second_bucket: i64,
    ) -> Option<Arc<PreRenderedJson>> {
        let entries = self
            .entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = entries.get(&(node_id.to_owned(), window))?;
        if entry.realtime_cursor < realtime_cursor || entry.second_bucket != second_bucket {
            return None;
        }
        entry.last_used_seq.store(
            self.access_seq.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
        Some(Arc::clone(&entry.rendered))
    }

    pub(crate) fn clear(&self) {
        self.entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    #[cfg(test)]
    pub(crate) fn rebuilds(&self) -> u64 {
        self.rebuilds.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

fn stripe_for(node_id: &str, window: PublicMetricWindow) -> usize {
    let mut hasher = DefaultHasher::new();
    node_id.hash(&mut hasher);
    window.hash(&mut hasher);
    (hasher.finish() as usize) % METRICS_LOCK_STRIPES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_encoding_parses_gzip_quality_values() {
        let mut headers = HeaderMap::new();
        assert!(!accepts_gzip(&headers));

        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br, deflate"),
        );
        assert!(!accepts_gzip(&headers));

        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip;q=0"),
        );
        assert!(!accepts_gzip(&headers));

        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip; q=0.00"),
        );
        assert!(!accepts_gzip(&headers));

        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br, gzip;q=0.8"),
        );
        assert!(accepts_gzip(&headers));

        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("GZIP"));
        assert!(accepts_gzip(&headers));
    }

    #[test]
    fn if_none_match_handles_strong_weak_lists_and_wildcard() {
        let etag = HeaderValue::from_static("\"0123456789abcdef0123456789abcdef\"");
        let mut headers = HeaderMap::new();
        assert!(!if_none_match_matches(&headers, &etag));

        headers.insert(header::IF_NONE_MATCH, etag.clone());
        assert!(if_none_match_matches(&headers, &etag));

        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("W/\"0123456789abcdef0123456789abcdef\""),
        );
        assert!(if_none_match_matches(&headers, &etag));

        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"other\", \"0123456789abcdef0123456789abcdef\""),
        );
        assert!(if_none_match_matches(&headers, &etag));

        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(if_none_match_matches(&headers, &etag));

        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"miss\""));
        assert!(!if_none_match_matches(&headers, &etag));
    }

    #[tokio::test]
    async fn public_networks_cache_coalesces_linearizably_across_cursor_advance() {
        let cache = PublicNetworksCache::new();
        let cursor = AtomicU64::new(10);
        let key_at = |c: u64| NetworksSnapshotKey {
            realtime_cursor: c,
            second_bucket: 1_700_000_000,
            geo_provider: GeoProvider::Disabled,
            geo_status: crate::geo::GeoLoader::disabled().status(),
            validator_freshness_seconds: 300,
        };

        // Caller enters at cursor 10, while the cursor advances to 12 just
        // before the build runs.
        cursor.store(12, Ordering::Release);
        let first = cache
            .get_or_build(
                key_at(10),
                || cursor.load(Ordering::Acquire),
                || async { Ok(serde_json::json!({ "cursor": 12 })) },
            )
            .await
            .unwrap();
        assert_eq!(cache.rebuilds(), 1);

        // Both cursor 10 and cursor 12 reuse the snapshot built at 12.
        let hit_10 = cache
            .get_or_build(
                key_at(10),
                || cursor.load(Ordering::Acquire),
                || async { Ok(serde_json::json!({ "cursor": 999 })) },
            )
            .await
            .unwrap();
        let hit_12 = cache
            .get_or_build(
                key_at(12),
                || cursor.load(Ordering::Acquire),
                || async { Ok(serde_json::json!({ "cursor": 999 })) },
            )
            .await
            .unwrap();
        assert_eq!(cache.rebuilds(), 1);
        assert!(Arc::ptr_eq(&first, &hit_10));
        assert!(Arc::ptr_eq(&first, &hit_12));

        // Cursor 13 is newer than the cached snapshot and must rebuild.
        cursor.store(13, Ordering::Release);
        let next = cache
            .get_or_build(
                key_at(13),
                || cursor.load(Ordering::Acquire),
                || async { Ok(serde_json::json!({ "cursor": 13 })) },
            )
            .await
            .unwrap();
        assert_eq!(cache.rebuilds(), 2);
        assert!(!Arc::ptr_eq(&first, &next));
    }
}
