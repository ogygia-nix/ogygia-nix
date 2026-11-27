//! HTTP request handlers for Nix binary cache protocol

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::Path;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::http::header::CACHE_CONTROL;
use axum::response::IntoResponse;
use axum::response::Response;
use ogygia_nixutils::NarHash;
use ogygia_nixutils::NarInfo;
use ogygia_nixutils::PathInfo;
use ogygia_nixutils::StoreHash;
use serde::Deserialize;
use serde::Serialize;
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;

use super::AppState;
use super::peer_nar;

/// GET /nix-cache-info
pub async fn nix_cache_info(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let info = format!(
        "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: {}\n",
        state.config.server.priority,
    );

    (
        StatusCode::OK,
        [("content-type", "text/x-nix-cache-info")],
        info,
    )
}

/// GET /bloom — return serialized local bloom filter
pub async fn get_bloom(State(state): State<Arc<AppState>>) -> Response {
    match state.local_bloom.serialize() {
        Ok(Some(data)) => (
            StatusCode::OK,
            [("content-type", "application/octet-stream")],
            data,
        )
            .into_response(),
        Ok(None) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [("retry-after", "300")],
            "Store indexing in progress",
        )
            .into_response(),
        Err(e) => {
            tracing::error!("Failed to serialize bloom: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to serialize bloom",
            )
                .into_response()
        }
    }
}

/// GET /{hash}.narinfo
pub async fn get_narinfo(
    State(state): State<Arc<AppState>>,
    Path(narinfo_path): Path<String>,
) -> Response {
    let hash = match narinfo_path.strip_suffix(".narinfo") {
        Some(h) => h,
        None => {
            return (StatusCode::NOT_FOUND, "Not found").into_response();
        }
    };

    // 1. Try the local cache and store first
    if let Some(narinfo) = try_local_narinfo(&state, hash).await {
        return (
            StatusCode::OK,
            [("content-type", "text/x-nix-narinfo")],
            narinfo.to_string(),
        )
            .into_response();
    }

    // 2. Try peers via bloom lookup
    if let Some((mut narinfo, _)) = state.try_peer_narinfo(hash).await {
        // Rewrite the URL to use our format with the NarHash encoded as hex,
        // so the NAR request will be self-describing regardless of the peer's format.
        let filename = narinfo.url.rsplit('/').next().unwrap_or(&narinfo.url);
        narinfo.url = format!("nar/{}/{}", narinfo.nar_hash.to_hex(), filename);
        return (
            StatusCode::OK,
            [("content-type", "text/x-nix-narinfo")],
            narinfo.to_string(),
        )
            .into_response();
    }

    (StatusCode::NOT_FOUND, "Not found").into_response()
}

/// GET /local/{hash}.narinfo — local-only narinfo (no peer fan-out)
///
/// Used by peers to query this node's local store without triggering
/// cascading fan-out across the cluster.
pub async fn get_local_narinfo(
    State(state): State<Arc<AppState>>,
    Path(narinfo_path): Path<String>,
) -> Response {
    let hash = match narinfo_path.strip_suffix(".narinfo") {
        Some(h) => h,
        None => {
            return (StatusCode::NOT_FOUND, "Not found").into_response();
        }
    };

    match try_local_narinfo(&state, hash).await {
        Some(narinfo) => (
            StatusCode::OK,
            [("content-type", "text/x-nix-narinfo")],
            narinfo.to_string(),
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

/// Narinfo for a path in the NAR cache or, failing that, the Nix store.
///
/// A path found only in the store has its NAR compressed and cached first,
/// so the narinfo carries the real FileHash and FileSize.
async fn try_local_narinfo(state: &AppState, hash: &str) -> Option<NarInfo> {
    let store_hash = hash.parse::<StoreHash>().ok()?;
    if let Some(cached) = state.nar_cache.get(hash).await {
        match state.nar_cache.narinfo(&cached).await {
            Ok(Some(narinfo)) => return Some(narinfo),
            Ok(None) => {}
            Err(e) => tracing::warn!("Failed to read cached narinfo for {}: {:#}", hash, e),
        }
    }
    let path_info = match state.nix.find_path_info(&store_hash).await {
        Ok(Some(info)) => info,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!("Failed to query Nix database for {}: {}", hash, e);
            return None;
        }
    };

    match state.nar_cache.ensure(&path_info).await {
        Ok(cached) => match state.nar_cache.narinfo(&cached).await {
            Ok(narinfo) => {
                tracing::info!("Generated narinfo for {} from local store", hash);
                narinfo
            }
            Err(e) => {
                tracing::error!("Failed to read cached narinfo for {}: {:#}", hash, e);
                None
            }
        },
        Err(e) => {
            tracing::error!("Failed to generate NAR for {}: {:#}", path_info.path, e);
            None
        }
    }
}

/// GET /nar/{path}
///
/// Path format: `nar/{nar_hash}/{store_hash}-{name}.nar.zst`
/// The NarHash in the URL makes requests self-describing so we don't need
/// server-side state to match narinfo responses to NAR content. Supports
/// `Range` requests when the NAR is served from the NAR cache, the local
/// store or a peer download already running.
pub async fn get_nar(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Response {
    let Some((nar_hash, hash)) = parse_nar_path(&path) else {
        tracing::warn!("Invalid NAR path format: {}", path);
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };

    let range = parse_byte_range(&headers);
    let local = try_local_nar(&state, hash, nar_hash, range, false).await;
    if local.status() != StatusCode::NOT_FOUND {
        return local;
    }

    // Try peers via bloom lookup
    peer_nar::serve(&state, hash, nar_hash, &path, range).await
}

/// GET /local/nar/{path} — local-only NAR download (no peer fan-out)
///
/// Used by peers to fetch NARs from this node's local store without
/// triggering cascading fan-out across the cluster. Supports `Range`
/// requests for resumable downloads. With `Cache-Control: only-if-cached`,
/// answers only if the compressed NAR is already cached and returns
/// `504 Gateway Timeout` otherwise.
pub async fn get_local_nar(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Response {
    let Some((nar_hash, hash)) = parse_nar_path(&path) else {
        tracing::warn!("Invalid NAR path format: {}", path);
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };

    let range = parse_byte_range(&headers);
    let only_if_cached = headers
        .get_all(CACHE_CONTROL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|directive| directive.trim().eq_ignore_ascii_case("only-if-cached"));
    try_local_nar(&state, hash, nar_hash, range, only_if_cached).await
}

/// Parse a NAR path into `(nar_hash, store_hash)`.
///
/// Expected format: `{nar_hash}/{store_hash}-{name}.nar.{compression}`
fn parse_nar_path(path: &str) -> Option<(&str, &str)> {
    let (nar_hash, filename) = path.split_once('/')?;
    let hash = filename.split('-').next()?;
    (hash.len() == 32).then_some((nar_hash, hash))
}

/// Parse a `Range` header into `(start, Option<end>)`.
///
/// Supports `bytes=start-` (open-ended) and `bytes=start-end` (closed).
/// Multi-range (comma-separated) and suffix ranges (`bytes=-N`) return `None`.
fn parse_byte_range(headers: &HeaderMap) -> Option<(u64, Option<u64>)> {
    let value = headers.get("range")?.to_str().ok()?;
    let suffix = value.strip_prefix("bytes=")?;
    // Reject multi-range
    if suffix.contains(',') {
        return None;
    }
    let (start_str, end_str) = suffix.split_once('-')?;
    // Reject suffix ranges (empty start)
    if start_str.is_empty() {
        return None;
    }
    let start = start_str.parse::<u64>().ok()?;
    let end = if end_str.is_empty() {
        None
    } else {
        Some(end_str.parse::<u64>().ok()?)
    };
    Some((start, end))
}

/// Try to serve a NAR from the NAR cache, filling it from the Nix store on a
/// miss.
///
/// Only an entry whose NarHash is `expected_nar_hash` is served. When
/// `range` is `Some`, returns a `206 Partial Content` response for the
/// requested byte range. Supports open-ended `(start, None)` and closed
/// `(start, Some(end))` ranges. When `only_if_cached` is set, a NAR that is
/// not already cached gets `504 Gateway Timeout` instead of being generated.
async fn try_local_nar(
    state: &AppState,
    hash: &str,
    expected_nar_hash: &str,
    range: Option<(u64, Option<u64>)>,
    only_if_cached: bool,
) -> Response {
    let store_hash = match hash.parse::<StoreHash>() {
        Ok(h) => h,
        Err(_) => return (StatusCode::NOT_FOUND, "Not found").into_response(),
    };

    let hit = match state.nar_cache.get(hash).await {
        Some(cached) => match state.nar_cache.open(&cached).await {
            Ok(opened) => {
                opened.filter(|(narinfo, _)| narinfo.nar_hash.to_hex() == expected_nar_hash)
            }
            Err(e) => {
                tracing::error!("Failed to open cached NAR for {}: {:#}", hash, e);
                return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to open NAR").into_response();
            }
        },
        None => None,
    };
    let (narinfo, file) = match hit {
        Some(opened) => opened,
        None => {
            let path_info = match state.nix.find_path_info(&store_hash).await {
                Ok(Some(info)) => info,
                Ok(None) => return (StatusCode::NOT_FOUND, "Not found").into_response(),
                Err(e) => {
                    tracing::warn!("Failed to query Nix database for {}: {}", hash, e);
                    return (StatusCode::NOT_FOUND, "Not found").into_response();
                }
            };
            if path_info.nar_hash.to_hex() != expected_nar_hash {
                tracing::debug!(
                    "Local NarHash mismatch for {}: expected {}, got {}",
                    hash,
                    expected_nar_hash,
                    path_info.nar_hash.to_hex()
                );
                return (StatusCode::NOT_FOUND, "Not found").into_response();
            }
            if only_if_cached {
                return (StatusCode::GATEWAY_TIMEOUT, "Not cached").into_response();
            }
            let cached = match state.nar_cache.ensure(&path_info).await {
                Ok(cached) => cached,
                Err(e) => {
                    tracing::error!("Failed to generate NAR for {}: {:#}", path_info.path, e);
                    return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to generate NAR")
                        .into_response();
                }
            };
            match state.nar_cache.open(&cached).await {
                Ok(Some(opened)) => opened,
                Ok(None) => {
                    tracing::debug!("Cached NAR for {} evicted during open", hash);
                    return (StatusCode::NOT_FOUND, "Not found").into_response();
                }
                Err(e) => {
                    tracing::error!("Failed to open cached NAR for {}: {:#}", hash, e);
                    return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to open NAR")
                        .into_response();
                }
            }
        }
    };
    serve_cached_nar(hash, &narinfo, file, range).await
}

/// Serve the cached NAR `file`, which `narinfo` describes, or the byte
/// range `range` of it.
async fn serve_cached_nar(
    hash: &str,
    narinfo: &NarInfo,
    mut file: tokio::fs::File,
    range: Option<(u64, Option<u64>)>,
) -> Response {
    let store_path = &narinfo.store_path;
    let range = match byte_range(range, narinfo.file_size) {
        Ok(range) => range,
        Err(e) => return e.into_response(),
    };
    let body = match &range {
        Some(range) => {
            if range.start > 0 {
                use tokio::io::AsyncSeekExt;
                if let Err(e) = file.seek(std::io::SeekFrom::Start(range.start)).await {
                    tracing::error!("Failed to seek to {} for {}: {}", range.start, hash, e);
                    return (StatusCode::INTERNAL_SERVER_ERROR, "Seek failed").into_response();
                }
            }
            tracing::info!(
                "Serving cached NAR for {} (range {}-{})",
                store_path,
                range.start,
                range.end - 1,
            );
            Body::from_stream(ReaderStream::new(file.take(range.end - range.start)))
        }
        None => {
            tracing::info!("Serving cached NAR for {}", store_path);
            Body::from_stream(ReaderStream::new(file))
        }
    };
    nar_response(narinfo.file_size, narinfo.file_hash, range, body)
}

/// The part of a `file_size`-byte file that a parsed `Range` header asks
/// for: `None` for the whole file.
pub(super) fn byte_range(
    range: Option<(u64, Option<u64>)>,
    file_size: u64,
) -> Result<Option<Range<u64>>, RangeNotSatisfiable> {
    let Some((start, end)) = range else {
        return Ok(None);
    };
    // Clamp end to file boundary
    let end = end.map(|e| e.min(file_size - 1)).unwrap_or(file_size - 1);

    if start >= file_size || (end < start) {
        return Err(RangeNotSatisfiable(file_size));
    }
    Ok(Some(start..end + 1))
}

/// A `Range` outside a file of this size; responds `416`.
pub(super) struct RangeNotSatisfiable(u64);

impl IntoResponse for RangeNotSatisfiable {
    fn into_response(self) -> Response {
        let content_range = format!("bytes */{}", self.0);
        (
            StatusCode::RANGE_NOT_SATISFIABLE,
            [("content-range", content_range.as_str())],
        )
            .into_response()
    }
}

/// A NAR response whose `body` is `range` of the file, or all of it.
pub(super) fn nar_response(
    file_size: u64,
    file_hash: NarHash,
    range: Option<Range<u64>>,
    body: Body,
) -> Response {
    let file_hash = file_hash.to_sri();
    match range {
        Some(range) => {
            let content_length = (range.end - range.start).to_string();
            let content_range = format!("bytes {}-{}/{}", range.start, range.end - 1, file_size);
            (
                StatusCode::PARTIAL_CONTENT,
                [
                    ("content-type", "application/zstd"),
                    ("content-length", content_length.as_str()),
                    ("content-range", content_range.as_str()),
                    ("accept-ranges", "bytes"),
                    ("x-ogygia-nar-file-hash", file_hash.as_str()),
                ],
                body,
            )
                .into_response()
        }
        None => {
            let content_length = file_size.to_string();
            (
                StatusCode::OK,
                [
                    ("content-type", "application/zstd"),
                    ("content-length", content_length.as_str()),
                    ("accept-ranges", "bytes"),
                    ("x-ogygia-nar-file-hash", file_hash.as_str()),
                ],
                body,
            )
                .into_response()
        }
    }
}

/// Query parameters for GET /providers/{hash}
#[derive(Debug, Deserialize)]
pub struct ProvidersQuery {
    #[serde(default)]
    pub verbose: bool,
}

/// Response body for GET /providers/{hash}
#[derive(Debug, Serialize)]
pub struct ProvidersResponse {
    pub hash: String,
    pub providers: Vec<String>,
    pub local: bool,
    /// Bloom filter candidates (only present when verbose=true)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bloom_candidates: Option<Vec<String>>,
}

/// GET /providers/{hash} — find which peers have a store path
pub async fn get_providers(
    State(state): State<Arc<AppState>>,
    Path(hash): Path<String>,
    axum::extract::Query(query): axum::extract::Query<ProvidersQuery>,
) -> Response {
    // Check local store
    let local = match hash.parse::<StoreHash>() {
        Ok(store_hash) => state
            .nix
            .find_store_path(&store_hash)
            .await
            .ok()
            .flatten()
            .is_some(),
        Err(_) => false,
    };

    // Check peers via bloom lookup
    let peer_urls = &state.config.peers.urls;
    let mut providers = Vec::new();
    let mut bloom_candidates = Vec::new();

    if !peer_urls.is_empty() {
        state
            .peer_blooms
            .ensure_fresh(peer_urls, &state.http_client)
            .await;

        let candidates = state.peer_blooms.lookup(&hash).await;
        bloom_candidates = candidates.clone();

        for peer_url in &candidates {
            let url = format!("{}/local/{}.narinfo", peer_url.trim_end_matches('/'), hash);
            match state.http_client.get(&url).send().await {
                Ok(response) if response.status().is_success() => {
                    providers.push(peer_url.clone());
                }
                _ => {}
            }
        }
    }

    (
        StatusCode::OK,
        Json(ProvidersResponse {
            hash,
            providers,
            local,
            bloom_candidates: if query.verbose {
                Some(bloom_candidates)
            } else {
                None
            },
        }),
    )
        .into_response()
}

/// Request body for POST /rescan
#[derive(Debug, Deserialize)]
pub struct RescanRequest {
    pub paths: Vec<PathBuf>,
}

/// Response body for POST /rescan
#[derive(Debug, Serialize)]
pub struct RescanResponse {
    pub rescanned: usize,
    pub errors: usize,
}

/// POST /rescan - rescan store paths and insert hashes into bloom
///
/// This endpoint is called by `ogygia iris push` after signing paths.
/// Cached narinfo for the paths takes on their current signatures.
/// Only indexes paths that are serveable (signed or content-addressed).
pub async fn rescan(
    State(state): State<Arc<AppState>>,
    Json(request): Json<RescanRequest>,
) -> Response {
    let mut rescanned = 0;
    let mut errors = 0;

    for path in &request.paths {
        let path_str = path.to_string_lossy();

        // Extract and validate the store-path hash (also validates the format).
        let hash = match StoreHash::from_store_path(&path_str) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("rescan: invalid path {}: {}", path_str, e);
                errors += 1;
                continue;
            }
        };

        let path_info = match state.nix.find_path_info(&hash).await {
            Ok(info) => info.filter(|info| info.path == path_str),
            Err(e) => {
                tracing::warn!(
                    "rescan: failed to query Nix database for {}: {}",
                    path_str,
                    e
                );
                errors += 1;
                continue;
            }
        };

        if let Some(path_info) = &path_info
            && let Err(e) = state.nar_cache.refresh_signatures(path_info).await
        {
            tracing::warn!(
                "rescan: failed to refresh cached signatures of {}: {:#}",
                path_str,
                e
            );
            errors += 1;
            continue;
        }

        if !path_info.as_ref().is_some_and(PathInfo::is_serveable) {
            tracing::warn!(
                "rescan: path is not serveable (neither signed nor content-addressed): {}",
                path_str
            );
            errors += 1;
            continue;
        }

        state.local_bloom.insert(hash.as_str());
        rescanned += 1;

        tracing::info!("rescan: indexed {}", path_str);
    }

    tracing::info!(
        "rescan complete: {} rescanned, {} errors",
        rescanned,
        errors
    );

    (StatusCode::OK, Json(RescanResponse { rescanned, errors })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with_range(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("range", value.parse().unwrap());
        headers
    }

    #[test]
    fn test_parse_byte_range_open_ended() {
        assert_eq!(
            parse_byte_range(&headers_with_range("bytes=0-")),
            Some((0, None))
        );
        assert_eq!(
            parse_byte_range(&headers_with_range("bytes=100-")),
            Some((100, None))
        );
        assert_eq!(
            parse_byte_range(&headers_with_range("bytes=999999-")),
            Some((999999, None)),
        );
    }

    #[test]
    fn test_parse_byte_range_closed() {
        assert_eq!(
            parse_byte_range(&headers_with_range("bytes=0-499")),
            Some((0, Some(499))),
        );
        assert_eq!(
            parse_byte_range(&headers_with_range("bytes=100-200")),
            Some((100, Some(200))),
        );
    }

    #[test]
    fn test_parse_byte_range_missing() {
        assert_eq!(parse_byte_range(&HeaderMap::new()), None);
    }

    #[test]
    fn test_parse_byte_range_suffix_range() {
        // bytes=-500 (suffix range) is not supported
        assert_eq!(parse_byte_range(&headers_with_range("bytes=-500")), None);
    }

    #[test]
    fn test_parse_byte_range_multi_range() {
        assert_eq!(
            parse_byte_range(&headers_with_range("bytes=0-100,200-300")),
            None,
        );
    }

    #[test]
    fn test_parse_byte_range_invalid() {
        assert_eq!(parse_byte_range(&headers_with_range("invalid")), None);
        assert_eq!(parse_byte_range(&headers_with_range("bytes=abc-")), None);
        assert_eq!(parse_byte_range(&headers_with_range("bytes=0-abc")), None);
    }

    mod bloom_readiness {
        use std::time::Duration;

        use super::*;
        use crate::bloom::local::LocalBloom;
        use crate::bloom::peers::PeerBlooms;
        use crate::config::CacheConfig;
        use crate::nix::cache::NarCache;

        async fn make_state(bloom_ready: bool) -> Arc<AppState> {
            let config = crate::config::Config {
                server: crate::config::ServerConfig {
                    listen: vec!["127.0.0.1:0".to_string()],
                    priority: 30,
                },
                bloom: Default::default(),
                peers: Default::default(),
                trust: Default::default(),
                cache: CacheConfig {
                    dir: tempfile::tempdir().unwrap().path().to_path_buf(),
                    time_to_idle_secs: 0,
                    max_size_bytes: 0,
                },
            };
            let nix = ogygia_nixutils::Nix::in_memory(&[]).await.unwrap();
            let local_bloom = Arc::new(LocalBloom::new(0.01, 0.1));
            if bloom_ready {
                local_bloom.finish_rebuild();
            }
            let nar_cache = Arc::new(
                NarCache::new(
                    &config.cache,
                    nix.clone(),
                    Arc::clone(&local_bloom),
                    tokio::sync::mpsc::channel(1).0,
                )
                .await
                .unwrap(),
            );
            Arc::new(AppState {
                config: Arc::new(config),
                local_bloom,
                peer_blooms: Arc::new(PeerBlooms::new(
                    Duration::from_secs(300),
                    Duration::from_secs(600),
                    0,
                    0,
                )),
                http_client: reqwest::Client::new(),
                chunk_client: reqwest::Client::new(),
                nar_cache,
                nix,
                peer_nars: Default::default(),
            })
        }

        #[tokio::test]
        async fn test_get_bloom_503_before_ready() {
            let state = make_state(false).await;
            let response = get_bloom(State(state)).await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let retry_after = response
                .headers()
                .get("retry-after")
                .expect("retry-after header");
            assert_eq!(retry_after, "300");
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(body.contains("indexing in progress"));
        }

        #[tokio::test]
        async fn test_get_bloom_200_after_ready() {
            let state = make_state(true).await;
            let response = get_bloom(State(state)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let content_type = response
                .headers()
                .get("content-type")
                .expect("content-type");
            assert_eq!(content_type, "application/octet-stream");
        }
    }

    mod local_cache {
        use std::time::Duration;

        use ogygia_nixutils::NarHash;
        use ogygia_nixutils::PathInfo;

        use super::*;
        use crate::bloom::peers::PeerBlooms;
        use crate::config::CacheConfig;
        use crate::nix::cache::testing::nar_cache;
        use crate::nix::cache::testing::path_info;
        use crate::nix::cache::testing::write_entry;
        use crate::server::create_router;

        const STORE_NAME: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-test";
        const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const NAR: &[u8] = b"a NAR, as far as the cache can tell";

        struct Node {
            state: Arc<AppState>,
            url: String,
            narinfo: Option<NarInfo>,
            cache_dir: tempfile::TempDir,
        }

        /// Serve a node whose store holds `store` and whose cache holds the
        /// NAR `NAR` of `STORE_NAME` with `cached`'s metadata, if given.
        async fn serve_node(store: &[PathInfo], cached: Option<&PathInfo>) -> Node {
            let cache_dir = tempfile::tempdir().unwrap();
            let narinfo = match cached {
                Some(info) => Some(write_entry(cache_dir.path(), info, NAR, true).await),
                None => None,
            };
            let (nar_cache, local_bloom) = nar_cache(cache_dir.path(), store).await;
            nar_cache.recover().await.unwrap();
            let config = crate::config::Config {
                server: crate::config::ServerConfig {
                    listen: vec!["127.0.0.1:0".to_string()],
                    priority: 30,
                },
                bloom: Default::default(),
                peers: Default::default(),
                trust: Default::default(),
                cache: CacheConfig {
                    dir: cache_dir.path().to_path_buf(),
                    ..Default::default()
                },
            };
            let state = Arc::new(AppState {
                config: Arc::new(config),
                local_bloom,
                peer_blooms: Arc::new(PeerBlooms::new(
                    Duration::from_secs(300),
                    Duration::from_secs(600),
                    0,
                    0,
                )),
                http_client: reqwest::Client::new(),
                chunk_client: reqwest::Client::new(),
                nar_cache: Arc::new(nar_cache),
                nix: ogygia_nixutils::Nix::in_memory(store).await.unwrap(),
                peer_nars: Default::default(),
            });

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let router = create_router(Arc::clone(&state));
            tokio::spawn(async move { axum::serve(listener, router).await });
            Node {
                state,
                url,
                narinfo,
                cache_dir,
            }
        }

        fn client() -> reqwest::Client {
            reqwest::Client::builder().no_proxy().build().unwrap()
        }

        fn nar_path(nar_hash: NarHash) -> String {
            format!("{}/{STORE_NAME}.nar.zst", nar_hash.to_hex())
        }

        async fn compressed(node: &Node) -> Vec<u8> {
            std::fs::read(node.cache_dir.path().join(format!("{STORE_NAME}.nar.zst"))).unwrap()
        }

        /// Narinfo and NARs, whole and ranged, are served from the cache
        /// once the path has left the Nix store.
        #[tokio::test]
        async fn test_serves_cached_path_not_in_store() {
            let node = serve_node(&[], Some(&path_info(STORE_NAME, NAR, true))).await;
            let narinfo = node.narinfo.as_ref().unwrap();
            let compressed = compressed(&node).await;

            for route in ["", "local/"] {
                let response = client()
                    .get(format!("{}/{route}{HASH}.narinfo", node.url))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.text().await.unwrap(), narinfo.to_string());

                let url = format!("{}/{route}nar/{}", node.url, nar_path(narinfo.nar_hash));
                let response = client().get(&url).send().await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.bytes().await.unwrap(), compressed);

                let response = client()
                    .get(&url)
                    .header("range", "bytes=2-5")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
                assert_eq!(response.bytes().await.unwrap(), compressed[2..=5]);
            }
        }

        #[tokio::test]
        async fn test_cached_nar_with_other_nar_hash_is_not_served() {
            let node = serve_node(&[], Some(&path_info(STORE_NAME, NAR, true))).await;
            let path = nar_path(path_info(STORE_NAME, b"another NAR", true).nar_hash);

            let response = client()
                .get(format!("{}/local/nar/{path}", node.url))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let response = client()
                .get(format!("{}/nar/{path}", node.url))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn test_rescan_refreshes_cached_signatures() {
            let signed = path_info(STORE_NAME, NAR, true);
            let node = serve_node(
                std::slice::from_ref(&signed),
                Some(&path_info(STORE_NAME, NAR, false)),
            )
            .await;
            assert!(node.narinfo.as_ref().unwrap().signatures.is_empty());

            let response = client()
                .post(format!("{}/rescan", node.url))
                .header("content-type", "application/json")
                .body(format!(r#"{{"paths":["{}"]}}"#, signed.path))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let narinfo = client()
                .get(format!("{}/{HASH}.narinfo", node.url))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(narinfo.contains(&format!("Sig: {}", signed.signatures[0])));
            let written = std::fs::read_to_string(
                node.cache_dir.path().join(format!("{STORE_NAME}.narinfo")),
            )
            .unwrap();
            assert_eq!(written, narinfo);
        }

        async fn head_only_if_cached(url: &str) -> reqwest::Response {
            client()
                .head(url)
                .header("cache-control", "only-if-cached")
                .send()
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn test_head_only_if_cached_hit() {
            let node = serve_node(&[], Some(&path_info(STORE_NAME, NAR, true))).await;
            let narinfo = node.narinfo.as_ref().unwrap();
            let url = format!("{}/local/nar/{}", node.url, nar_path(narinfo.nar_hash));
            let response = head_only_if_cached(&url).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()["x-ogygia-nar-file-hash"],
                narinfo.file_hash.to_sri().as_str()
            );
            assert_eq!(
                response.headers()["content-length"],
                narinfo.file_size.to_string().as_str()
            );
        }

        #[tokio::test]
        async fn test_head_only_if_cached_miss_does_not_cache() {
            let info = path_info(STORE_NAME, NAR, true);
            let node = serve_node(std::slice::from_ref(&info), None).await;
            let url = format!("{}/local/nar/{}", node.url, nar_path(info.nar_hash));
            let response = head_only_if_cached(&url).await;
            assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
            assert!(node.state.nar_cache.get(HASH).await.is_none());
            assert_eq!(std::fs::read_dir(node.cache_dir.path()).unwrap().count(), 0);
        }
    }
}
