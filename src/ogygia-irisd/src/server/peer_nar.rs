//! The NAR stage for paths only peers hold.
//!
//! Peers are probed for the NAR in two tiers: a cache-only `HEAD` to every
//! bloom candidate, then plain `HEAD`s, which may make a peer compress the
//! NAR, one at a time as suppliers are needed. Peers serving the same
//! compressed file form a group that [`multifetch`] downloads from.

use std::collections::HashSet;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use anyhow::Context as _;
use async_compression::tokio::write::ZstdDecoder;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use bytes::Bytes;
use futures::Stream;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use ogygia_nixutils::NarHash;
use reqwest::header::CACHE_CONTROL;
use reqwest::header::CONTENT_LENGTH;
use reqwest::header::CONTENT_RANGE;
use reqwest::header::RANGE;
use sha2::Digest;
use sha2::Sha256;
use tempfile::NamedTempFile;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::AppState;
use crate::multifetch;
use crate::multifetch::ByteStream;
use crate::multifetch::ChunkStore;
use crate::multifetch::Download;
use crate::multifetch::Fault;
use crate::multifetch::RangeSource;
use crate::multifetch::SparseFile;
use crate::multifetch::Verifier;

/// Plain-tier suppliers kept probed ahead of the downloader.
const LOOKAHEAD: usize = 1;

const FILE_HASH_HEADER: &str = "x-ogygia-nar-file-hash";

/// Serve the NAR at `nar_path` (`{nar_hash}/{file name}`) from peers.
///
/// Responds once the first chunk is in hand, so a group that fails before
/// then is replaced by the next; `404` once no group is left.
pub(super) async fn serve(
    state: &AppState,
    hash: &str,
    nar_hash: &str,
    nar_path: &str,
) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "Not found").into_response();
    let peer_urls = &state.config.peers.urls;
    if peer_urls.is_empty() {
        return not_found();
    }
    let Ok(nar_hash) = NarHash::from_hex(nar_hash) else {
        return not_found();
    };
    let file_name = nar_path.rsplit('/').next().unwrap_or(nar_path);
    let store_name = file_name.strip_suffix(".nar.zst").unwrap_or(file_name);
    let prefix = format!("{store_name}.");

    let candidates = state
        .peer_blooms
        .lookup_stream(peer_urls, hash, &state.http_client)
        .await;
    let suppliers = Suppliers::new(
        state.http_client.clone(),
        state.chunk_client.clone(),
        nar_path,
        candidates,
    );
    let mut tried = HashSet::new();

    while let Some(first) = suppliers.next_group(&tried).await {
        let file_hash = first.file_hash;
        let file_size = first.file_size;
        tried.insert(file_hash);

        // Unique per request, as concurrent requests for one NAR each download it.
        let store = tempfile::Builder::new()
            .prefix(&prefix)
            .suffix(".nar.zst.tmp")
            .make_in(&state.config.cache.dir, |path| {
                SparseFile::create(path, file_size).map(Arc::new)
            });
        let store = match store {
            Ok(store) => store,
            Err(e) => {
                tracing::error!("Failed to create a temporary file for NAR {}: {}", hash, e);
                return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to download NAR")
                    .into_response();
            }
        };
        let config = multifetch::Config::default();
        let read_size = config.chunk_size;
        let download = tracing::info_span!("nar", %hash, %file_hash).in_scope(|| {
            multifetch::start(
                config,
                file_size,
                suppliers.group(first),
                Arc::clone(store.as_file()),
                NarVerifier::new(file_hash, nar_hash),
            )
        });

        let mut watermark = download.watermark();
        if watermark.wait_for(|&w| w > 0).await.is_ok() {
            tracing::info!("Proxying NAR {} from peers serving {}", hash, file_hash);
            let body = BodyState {
                download,
                store,
                watermark,
                pos: 0,
                file_size,
                read_size,
            };
            return axum::http::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/zstd")
                .header("content-length", file_size)
                .body(Body::from_stream(body.into_stream()))
                .unwrap()
                .into_response();
        }

        if let Err(e) = download.finish().await {
            tracing::warn!(
                "NAR {} from the {} group failed before its first byte: {}",
                hash,
                file_hash,
                e
            );
        }
    }

    not_found()
}

/// What streaming a download to Nix needs; the download is cancelled when
/// the response is dropped.
struct BodyState {
    download: Download,
    store: NamedTempFile<Arc<SparseFile>>,
    watermark: watch::Receiver<u64>,
    pos: u64,
    file_size: u64,
    read_size: u64,
}

impl BodyState {
    fn into_stream(self) -> impl Stream<Item = io::Result<Bytes>> + Send {
        futures::stream::try_unfold(self, |mut s| async move {
            loop {
                let available = *s.watermark.borrow_and_update();
                if available > s.pos {
                    let len = (available - s.pos).min(s.read_size);
                    let data = s.store.as_file().read_at(s.pos, len as usize).await?;
                    s.pos += len;
                    return Ok(Some((data, s)));
                }
                if s.pos < s.file_size && s.watermark.changed().await.is_ok() {
                    continue;
                }
                s.download.finish().await.map_err(io::Error::other)?;
                return Ok(None);
            }
        })
    }
}

/// A peer known to serve the NAR as a particular compressed file.
struct Supplier {
    url: String,
    /// Whether the cache-only probe found it, rather than the plain one.
    cached: bool,
    file_hash: NarHash,
    file_size: u64,
}

enum Probe {
    Cached {
        url: String,
        supplier: Option<Supplier>,
    },
    Plain(Option<Supplier>),
    CachedTierDone,
}

/// The suppliers found so far, of every group, and the probes still running.
struct Pool {
    client: reqwest::Client,
    events: mpsc::UnboundedReceiver<Probe>,
    events_tx: mpsc::UnboundedSender<Probe>,
    tasks: JoinSet<()>,
    cached_tier_done: bool,
    cached: VecDeque<Supplier>,
    plain: VecDeque<Supplier>,
    unprobed: VecDeque<String>,
    plain_probes: usize,
}

impl Pool {
    /// Take the earliest supplier `wanted` accepts, cached tier first,
    /// keeping `LOOKAHEAD` plain probes ahead of demand. `None` once no
    /// probe that could yield one is left.
    fn poll_take(
        &mut self,
        cx: &mut Context<'_>,
        wanted: impl Fn(&NarHash) -> bool,
    ) -> Poll<Option<Supplier>> {
        while let Poll::Ready(Some(probe)) = self.events.poll_recv(cx) {
            match probe {
                Probe::Cached {
                    supplier: Some(supplier),
                    ..
                } => self.cached.push_back(supplier),
                Probe::Cached {
                    url,
                    supplier: None,
                } => self.unprobed.push_back(url),
                Probe::Plain(supplier) => {
                    self.plain_probes -= 1;
                    self.plain.extend(supplier);
                }
                Probe::CachedTierDone => self.cached_tier_done = true,
            }
        }

        let take = |queue: &mut VecDeque<Supplier>| {
            let i = queue.iter().position(|s| wanted(&s.file_hash))?;
            queue.remove(i)
        };
        let taken = take(&mut self.cached).or_else(|| take(&mut self.plain));

        let mut ahead = self.plain_probes
            + self
                .cached
                .iter()
                .chain(&self.plain)
                .filter(|s| wanted(&s.file_hash))
                .count();
        while ahead < LOOKAHEAD
            && let Some(url) = self.unprobed.pop_front()
        {
            let client = self.client.clone();
            let tx = self.events_tx.clone();
            self.tasks.spawn(async move {
                drop(tx.send(Probe::Plain(probe(&client, &url, false).await)));
            });
            self.plain_probes += 1;
            ahead += 1;
        }

        match taken {
            Some(supplier) => Poll::Ready(Some(supplier)),
            None if self.cached_tier_done && self.unprobed.is_empty() && self.plain_probes == 0 => {
                Poll::Ready(None)
            }
            None => Poll::Pending,
        }
    }
}

/// Suppliers for one NAR, grouped by the compressed file they serve.
struct Suppliers {
    pool: Arc<Mutex<Pool>>,
    chunk_client: reqwest::Client,
}

impl Suppliers {
    /// Probes use `client` and range requests `chunk_client`.
    fn new(
        client: reqwest::Client,
        chunk_client: reqwest::Client,
        nar_path: &str,
        candidates: mpsc::UnboundedReceiver<String>,
    ) -> Self {
        let (events_tx, events) = mpsc::unbounded_channel();
        let mut tasks = JoinSet::new();
        tasks.spawn(probe_cached_tier(
            client.clone(),
            nar_path.to_string(),
            candidates,
            events_tx.clone(),
        ));
        let pool = Pool {
            client,
            events,
            events_tx,
            tasks,
            cached_tier_done: false,
            cached: VecDeque::new(),
            plain: VecDeque::new(),
            unprobed: VecDeque::new(),
            plain_probes: 0,
        };
        Self {
            pool: Arc::new(Mutex::new(pool)),
            chunk_client,
        }
    }

    /// The first supplier of a group not in `tried`.
    async fn next_group(&self, tried: &HashSet<NarHash>) -> Option<Supplier> {
        poll_fn(|cx| {
            self.pool
                .lock()
                .unwrap()
                .poll_take(cx, |h| !tried.contains(h))
        })
        .await
    }

    /// The suppliers of `first`'s group, starting with `first`.
    fn group(&self, first: Supplier) -> GroupStream {
        GroupStream {
            pool: Arc::clone(&self.pool),
            client: self.chunk_client.clone(),
            file_hash: first.file_hash,
            file_size: first.file_size,
            first: Some(first),
        }
    }
}

struct GroupStream {
    pool: Arc<Mutex<Pool>>,
    client: reqwest::Client,
    file_hash: NarHash,
    file_size: u64,
    first: Option<Supplier>,
}

impl Stream for GroupStream {
    type Item = PeerSource;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<PeerSource>> {
        let this = self.get_mut();
        let supplier = match this.first.take() {
            Some(supplier) => supplier,
            None => {
                let file_hash = this.file_hash;
                let taken = this.pool.lock().unwrap().poll_take(cx, |h| *h == file_hash);
                match ready!(taken) {
                    Some(supplier) => supplier,
                    None => return Poll::Ready(None),
                }
            }
        };
        Poll::Ready(Some(PeerSource {
            client: this.client.clone(),
            url: supplier.url,
            cached: supplier.cached,
            file_hash: this.file_hash,
            file_size: this.file_size,
        }))
    }
}

fn nar_url(peer_url: &str, nar_path: &str) -> String {
    format!("{}/local/nar/{}", peer_url.trim_end_matches('/'), nar_path)
}

/// Send the cache-only probe to every candidate as it arrives.
async fn probe_cached_tier(
    client: reqwest::Client,
    nar_path: String,
    mut candidates: mpsc::UnboundedReceiver<String>,
    tx: mpsc::UnboundedSender<Probe>,
) {
    let mut probes = FuturesUnordered::new();
    loop {
        tokio::select! {
            biased;

            Some(probe) = probes.next() => drop(tx.send(probe)),

            Some(peer_url) = candidates.recv() => {
                let url = nar_url(&peer_url, &nar_path);
                let client = client.clone();
                probes.push(async move {
                    let supplier = probe(&client, &url, true).await;
                    Probe::Cached { url, supplier }
                });
            }

            else => break,
        }
    }
    drop(tx.send(Probe::CachedTierDone));
}

/// `HEAD` a peer's NAR URL, returning the compressed file it serves.
async fn probe(client: &reqwest::Client, url: &str, only_if_cached: bool) -> Option<Supplier> {
    let mut request = client.head(url);
    if only_if_cached {
        request = request.header(CACHE_CONTROL, "only-if-cached");
    }
    let response = match request.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!("Probe of {} failed: {}", url, e);
            return None;
        }
    };
    tracing::debug!(
        "{} probe of {} returned {}",
        if only_if_cached {
            "Cache-only"
        } else {
            "Plain"
        },
        url,
        response.status()
    );
    if !response.status().is_success() {
        return None;
    }
    let header = |name| response.headers().get(name)?.to_str().ok();
    Some(Supplier {
        url: url.to_string(),
        cached: only_if_cached,
        file_hash: NarHash::from_sri(header(FILE_HASH_HEADER)?).ok()?,
        file_size: header(CONTENT_LENGTH.as_str())?.parse().ok()?,
    })
}

/// A peer's `/local/nar` URL for a file of a known hash and size.
struct PeerSource {
    client: reqwest::Client,
    url: String,
    cached: bool,
    file_hash: NarHash,
    file_size: u64,
}

impl std::fmt::Display for PeerSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tier = if self.cached { "cached" } else { "plain" };
        write!(f, "{} ({tier})", self.url)
    }
}

impl RangeSource for PeerSource {
    async fn fetch(&self, range: Range<u64>) -> Result<ByteStream, Fault> {
        let last = range.end - 1;
        let response = self
            .client
            .get(&self.url)
            .header(RANGE, format!("bytes={}-{}", range.start, last))
            .send()
            .await
            .map_err(|e| Fault::Transport(e.into()))?;
        self.check(&response, range).map_err(Fault::Integrity)?;
        Ok(response
            .bytes_stream()
            .map(|piece| piece.map_err(anyhow::Error::from))
            .boxed())
    }
}

impl PeerSource {
    /// Whether `response` serves `range` of the expected file.
    fn check(&self, response: &reqwest::Response, range: Range<u64>) -> anyhow::Result<()> {
        let last = range.end - 1;
        anyhow::ensure!(
            response.status() == reqwest::StatusCode::PARTIAL_CONTENT,
            "returned {}",
            response.status()
        );
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
        };
        let content_range = header(CONTENT_RANGE.as_str());
        anyhow::ensure!(
            content_range == format!("bytes {}-{}/{}", range.start, last, self.file_size),
            "returned Content-Range {content_range:?} for bytes {}-{last}",
            range.start
        );
        let file_hash = header(FILE_HASH_HEADER);
        anyhow::ensure!(
            NarHash::from_sri(file_hash).is_ok_and(|h| h == self.file_hash),
            "serves file hash {file_hash:?}, not {}",
            self.file_hash
        );
        Ok(())
    }
}

/// Checks the compressed file against its FileHash and the decompressed
/// NAR against the NarHash.
struct NarVerifier {
    file: Sha256,
    file_hash: NarHash,
    nar: ZstdDecoder<HashWriter>,
    nar_hash: NarHash,
}

impl NarVerifier {
    fn new(file_hash: NarHash, nar_hash: NarHash) -> Self {
        Self {
            file: Sha256::new(),
            file_hash,
            nar: ZstdDecoder::new(HashWriter(Sha256::new())),
            nar_hash,
        }
    }
}

impl Verifier for NarVerifier {
    async fn update(&mut self, data: &[u8]) -> anyhow::Result<()> {
        self.file.update(data);
        self.nar
            .write_all(data)
            .await
            .context("corrupt zstd stream")
    }

    async fn finalize(self) -> anyhow::Result<()> {
        let Self {
            file,
            file_hash,
            mut nar,
            nar_hash,
        } = self;
        let got = NarHash::from_bytes(file.finalize().into());
        anyhow::ensure!(got == file_hash, "file hash is {got}, expected {file_hash}");
        nar.shutdown().await.context("corrupt zstd stream")?;
        let got = NarHash::from_bytes(nar.into_inner().0.finalize().into());
        anyhow::ensure!(got == nar_hash, "NAR hash is {got}, expected {nar_hash}");
        Ok(())
    }
}

struct HashWriter(Sha256);

impl AsyncWrite for HashWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.0.update(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::AtomicU32;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use async_compression::tokio::bufread::ZstdEncoder;
    use axum::http::HeaderMap;
    use axum::http::Method;
    use axum::routing::get;
    use ogygia_nixutils::Nix;
    use tokio::io::AsyncReadExt;

    use super::*;
    use crate::bloom::local::LocalBloom;
    use crate::bloom::peers::PeerBlooms;
    use crate::config::CacheConfig;
    use crate::config::Config;
    use crate::nix::cache::NarCache;

    const HASH: &str = "abc123def456ghi789jkl012mno345pq";

    fn local_bloom() -> LocalBloom {
        let bloom = LocalBloom::new(0.01, 0.1);
        bloom.insert(HASH);
        bloom.finish_rebuild();
        bloom
    }

    fn sha256(data: &[u8]) -> NarHash {
        NarHash::from_bytes(Sha256::digest(data).into())
    }

    /// A peer advertising `HASH` that serves `file` from `/local/nar`.
    /// Its cache-only probe answers after `cache_probe_delay`, with `504`
    /// unless `cached`, and its range requests fail unless `serves_ranges`;
    /// each range body comes in five pieces `piece_delay` apart.
    /// Returns its URL and a count of its range requests.
    async fn mock_peer(
        file: Bytes,
        cached: bool,
        cache_probe_delay: Duration,
        serves_ranges: bool,
        piece_delay: Duration,
    ) -> (String, Arc<AtomicU32>) {
        let range_gets = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&range_gets);
        let bloom = local_bloom().serialize().unwrap().unwrap();
        let file_hash = sha256(&file).to_sri();
        let router = axum::Router::new()
            .route("/bloom", get(move || async move { bloom }))
            .route(
                "/local/nar/{*path}",
                get(move |method: Method, headers: HeaderMap| async move {
                    if headers.contains_key("cache-control") {
                        tokio::time::sleep(cache_probe_delay).await;
                        if !cached {
                            return StatusCode::GATEWAY_TIMEOUT.into_response();
                        }
                    }
                    let range = headers.get("range").and_then(|v| v.to_str().ok());
                    match (method, range) {
                        (Method::GET, Some(range)) => {
                            counter.fetch_add(1, Ordering::SeqCst);
                            if !serves_ranges {
                                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                            }
                            let (start, end) = range
                                .strip_prefix("bytes=")
                                .and_then(|r| r.split_once('-'))
                                .unwrap();
                            let (start, end): (usize, usize) =
                                (start.parse().unwrap(), end.parse().unwrap());
                            let body = file.slice(start..=end);
                            let piece = body.len().div_ceil(5);
                            let pieces = (0..body.len())
                                .step_by(piece)
                                .map(move |at| body.slice(at..(at + piece).min(body.len())));
                            let pieces =
                                futures::stream::iter(pieces).then(move |piece| async move {
                                    tokio::time::sleep(piece_delay).await;
                                    Ok::<_, io::Error>(piece)
                                });
                            (
                                StatusCode::PARTIAL_CONTENT,
                                [
                                    (
                                        "content-range",
                                        format!("bytes {start}-{end}/{}", file.len()),
                                    ),
                                    ("x-ogygia-nar-file-hash", file_hash),
                                ],
                                Body::from_stream(pieces),
                            )
                                .into_response()
                        }
                        _ => (
                            StatusCode::OK,
                            [
                                ("content-length", file.len().to_string()),
                                ("x-ogygia-nar-file-hash", file_hash),
                            ],
                            file,
                        )
                            .into_response(),
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        (url, range_gets)
    }

    /// A zstd-compressed NAR and the hex NarHash of the NAR.
    async fn compressed_nar() -> (Bytes, String) {
        let nar: Vec<u8> = (0..20_000u32).map(|i| (i % 97) as u8).collect();
        let mut compressed = Vec::new();
        ZstdEncoder::new(nar.as_slice())
            .read_to_end(&mut compressed)
            .await
            .unwrap();
        (Bytes::from(compressed), sha256(&nar).to_hex())
    }

    async fn app_state(
        peers: Vec<String>,
        cache_dir: &Path,
        http_client: reqwest::Client,
        chunk_client: reqwest::Client,
    ) -> AppState {
        let bloom = local_bloom();
        let config = Config {
            server: crate::config::ServerConfig {
                listen: vec!["127.0.0.1:0".to_string()],
                priority: 30,
            },
            bloom: Default::default(),
            peers: crate::config::PeersConfig { urls: peers },
            trust: Default::default(),
            cache: CacheConfig {
                dir: cache_dir.to_path_buf(),
                ..Default::default()
            },
        };
        let nix = Nix::in_memory(&[]).await.unwrap();
        let local_bloom = Arc::new(LocalBloom::new(0.01, 0.1));
        let nar_cache = NarCache::new(
            &config.cache,
            nix.clone(),
            Arc::clone(&local_bloom),
            mpsc::channel(1).0,
        )
        .await
        .unwrap();
        AppState {
            nar_cache: Arc::new(nar_cache),
            config: Arc::new(config),
            local_bloom,
            peer_blooms: Arc::new(PeerBlooms::new(
                Duration::from_secs(300),
                Duration::from_secs(600),
                bloom.num_bits(),
                bloom.num_hashes(),
            )),
            http_client,
            chunk_client,
            nix,
        }
    }

    async fn body_of(response: Response, len: usize) -> Bytes {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-length"],
            len.to_string().as_str()
        );
        axum::body::to_bytes(response.into_body(), len)
            .await
            .unwrap()
    }

    /// The first group to answer fails before its first byte, so the NAR
    /// comes from the group found by the lazy plain probe instead.
    #[tokio::test]
    async fn test_switches_to_a_reserve_group() {
        let (compressed, nar_hash) = compressed_nar().await;
        let (broken, broken_gets) = mock_peer(
            Bytes::from_static(b"another compression"),
            true,
            Duration::ZERO,
            false,
            Duration::ZERO,
        )
        .await;
        let (good, good_gets) = mock_peer(
            compressed.clone(),
            false,
            Duration::from_millis(100),
            true,
            Duration::ZERO,
        )
        .await;

        let cache_dir = tempfile::tempdir().unwrap();
        let client = || reqwest::Client::builder().no_proxy().build().unwrap();
        let state = app_state(vec![broken, good], cache_dir.path(), client(), client()).await;

        let nar_path = format!("{nar_hash}/{HASH}-test.nar.zst");
        let response = serve(&state, HASH, &nar_hash, &nar_path).await;
        assert_eq!(body_of(response, compressed.len()).await, compressed);
        assert_eq!(broken_gets.load(Ordering::SeqCst), 1);
        assert_eq!(good_gets.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read_dir(cache_dir.path()).unwrap().count(), 0);
    }

    /// A chunk that takes longer than the probe client's total timeout
    /// arrives in one request.
    #[tokio::test]
    async fn test_slow_chunk_outlasts_the_client_timeout() {
        let (compressed, nar_hash) = compressed_nar().await;
        let (peer, gets) = mock_peer(
            compressed.clone(),
            true,
            Duration::ZERO,
            true,
            Duration::from_millis(100),
        )
        .await;

        let cache_dir = tempfile::tempdir().unwrap();
        let http_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let chunk_client = reqwest::Client::builder().no_proxy().build().unwrap();
        let state = app_state(vec![peer], cache_dir.path(), http_client, chunk_client).await;

        let nar_path = format!("{nar_hash}/{HASH}-test.nar.zst");
        let response = serve(&state, HASH, &nar_hash, &nar_path).await;
        assert_eq!(body_of(response, compressed.len()).await, compressed);
        assert_eq!(gets.load(Ordering::SeqCst), 1);
    }
}
