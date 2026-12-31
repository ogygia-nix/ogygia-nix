//! The NAR stage for paths only peers hold.
//!
//! Peers are probed for the NAR in two tiers: a cache-only `HEAD` to every
//! bloom candidate, then plain `HEAD`s, which may make a peer compress the
//! NAR, one at a time as suppliers are needed. Peers serving the same
//! compressed file form a group that [`multifetch`] downloads from.
//!
//! [`PeerNars`] owns the downloads, one per NarHash, so concurrent and
//! resumed requests for a NAR read the same file. A verified download moves
//! into the NAR cache with the narinfo of a peer that served it.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::task::Context;
use std::task::Poll;
use std::task::ready;
use std::time::Duration;

use anyhow::Context as _;
use async_compression::tokio::write::ZstdDecoder;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use bytes::Bytes;
use futures::Stream;
use futures::StreamExt;
use futures::future::Either;
use futures::stream::FuturesUnordered;
use ogygia_nixutils::Compression;
use ogygia_nixutils::NarHash;
use ogygia_nixutils::NarInfo;
use reqwest::header::CACHE_CONTROL;
use reqwest::header::CONTENT_LENGTH;
use reqwest::header::CONTENT_RANGE;
use reqwest::header::RANGE;
use sha2::Digest;
use sha2::Sha256;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::sync::MutexGuard;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::Instrument;

use super::AppState;
use super::handlers;
use super::state::fetch_narinfo_from_peer;
use crate::multifetch;
use crate::multifetch::ByteStream;
use crate::multifetch::ChunkStore;
use crate::multifetch::Fault;
use crate::multifetch::RangeSource;
use crate::multifetch::SparseFile;
use crate::multifetch::Verifier;
use crate::nix::narinfo::nar_url;

/// Plain-tier suppliers kept probed ahead of the downloader.
const LOOKAHEAD: usize = 1;

/// How long a download keeps going without a reader, so that Nix resuming
/// a cut-short response finds it.
const GRACE: Duration = Duration::from_secs(60);

const FILE_HASH_HEADER: &str = "x-ogygia-nar-file-hash";

/// The peer NAR downloads in progress.
pub struct PeerNars {
    downloads: tokio::sync::Mutex<HashMap<NarHash, Entry>>,
    chunk_size: u64,
}

impl Default for PeerNars {
    fn default() -> Self {
        Self {
            downloads: Default::default(),
            chunk_size: multifetch::Config::default().chunk_size,
        }
    }
}

struct Entry {
    status: watch::Sender<Status>,
    // A reader that joins and leaves during the grace period restarts it.
    joins: u64,
}

enum Status {
    Searching,
    Failed(StatusCode),
    Streaming(Arc<Active>),
    Finished(Arc<Active>, Result<(), String>),
}

/// A download that has its first chunk.
struct Active {
    store: Arc<SparseFile>,
    file_hash: NarHash,
    file_size: u64,
    watermark: watch::Receiver<u64>,
}

struct Nar {
    hash: String,
    nar_hash: NarHash,
    nar_path: String,
    store_name: String,
    tmp_path: PathBuf,
}

/// Serve the NAR at `nar_path` (`{nar_hash}/{file name}`) from peers, or
/// the byte range `range` of it.
///
/// Responds once the first chunk is in hand, so a group that fails before
/// then is replaced by the next; `404` once no group is left. A range is
/// served only from a download already running.
pub(super) async fn serve(
    state: &Arc<AppState>,
    hash: &str,
    nar_hash: &str,
    nar_path: &str,
    range: Option<(u64, Option<u64>)>,
) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "Not found").into_response();
    if state.config.peers.urls.is_empty() {
        return not_found();
    }
    let Ok(nar_hash) = NarHash::from_hex(nar_hash) else {
        return not_found();
    };

    let file_name = nar_path.rsplit('/').next().unwrap_or(nar_path);
    let store_name = file_name.strip_suffix(".nar.zst").unwrap_or(file_name);
    let nar = Nar {
        hash: hash.to_string(),
        nar_hash,
        nar_path: nar_path.to_string(),
        store_name: store_name.to_string(),
        // Named for the NarHash, as there is one download per NarHash and
        // compressing a path from the local store uses the plain name.
        tmp_path: state
            .config
            .cache
            .dir
            .join(format!("{store_name}.{}.nar.zst.tmp", nar_hash.to_hex())),
    };
    let Some(mut status) = state.peer_nars.join(state, nar, range.is_none()).await else {
        return not_found();
    };
    let active = match status
        .wait_for(|s| !matches!(s, Status::Searching))
        .await
        .as_deref()
    {
        Ok(Status::Streaming(active) | Status::Finished(active, _)) => Arc::clone(active),
        Ok(Status::Failed(code)) => return code.into_response(),
        Ok(Status::Searching) => unreachable!("waited for the search to end"),
        Err(_) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to download NAR").into_response();
        }
    };

    let range = match handlers::byte_range(range, active.file_size) {
        Ok(range) => range,
        Err(e) => return e.into_response(),
    };
    let (pos, end) = range
        .as_ref()
        .map_or((0, active.file_size), |r| (r.start, r.end));
    let reader = Reader {
        watermark: active.watermark.clone(),
        active: Arc::clone(&active),
        status,
        pos,
        end,
        read_size: state.peer_nars.chunk_size,
    };
    handlers::nar_response(
        active.file_size,
        active.file_hash,
        range,
        Body::from_stream(reader.into_stream()),
    )
}

impl PeerNars {
    /// Follow the download of `nar`, starting one if `start` and none is
    /// running; `None` if neither.
    async fn join(
        &self,
        state: &Arc<AppState>,
        nar: Nar,
        start: bool,
    ) -> Option<watch::Receiver<Status>> {
        let mut downloads = self.downloads.lock().await;
        if let Some(entry) = downloads.get_mut(&nar.nar_hash) {
            entry.joins += 1;
            return Some(entry.status.subscribe());
        }
        if !start {
            return None;
        }
        let (status, receiver) = watch::channel(Status::Searching);
        downloads.insert(
            nar.nar_hash,
            Entry {
                status: status.clone(),
                joins: 0,
            },
        );
        let span = tracing::info_span!("nar", hash = %nar.hash);
        tokio::spawn(drive(Arc::clone(state), nar, status).instrument(span));
        Some(receiver)
    }

    /// Wait until the download has had no reader for `GRACE`, returning the
    /// downloads locked so that none can join it.
    async fn idle(
        &self,
        nar_hash: &NarHash,
        status: &watch::Sender<Status>,
    ) -> MutexGuard<'_, HashMap<NarHash, Entry>> {
        loop {
            status.closed().await;
            let joins = self.downloads.lock().await[nar_hash].joins;
            tokio::time::sleep(GRACE).await;
            let downloads = self.downloads.lock().await;
            if status.receiver_count() == 0 && downloads[nar_hash].joins == joins {
                return downloads;
            }
        }
    }
}

/// Run the download of `nar` until it ends or has had no reader for `GRACE`.
async fn drive(state: Arc<AppState>, nar: Nar, status: watch::Sender<Status>) {
    let registry = &state.peer_nars;
    let mut download = Box::pin(download(&state, &nar, &status));
    let outcome = tokio::select! {
        downloaded = &mut download => Either::Left(downloaded),
        downloads = registry.idle(&nar.nar_hash, &status) => Either::Right(downloads),
    };
    let downloaded = match outcome {
        Either::Left(downloaded) => downloaded,
        Either::Right(mut downloads) => {
            drop(download);
            tracing::info!("Cancelling NAR {}, unread for {:?}", nar.hash, GRACE);
            remove_tmp(&nar.tmp_path).await;
            downloads.remove(&nar.nar_hash);
            return;
        }
    };

    let Downloaded {
        active,
        finished,
        nar_size,
        peer,
    } = match downloaded {
        Ok(downloaded) => downloaded,
        Err(code) => {
            registry.downloads.lock().await.remove(&nar.nar_hash);
            status.send_replace(Status::Failed(code));
            return;
        }
    };
    if let Err(e) = finished {
        tracing::warn!(
            "NAR {} from the {} group failed: {}",
            nar.hash,
            active.file_hash,
            e
        );
        remove_tmp(&nar.tmp_path).await;
        registry.downloads.lock().await.remove(&nar.nar_hash);
        status.send_replace(Status::Finished(active, Err(e.to_string())));
        return;
    }

    // Readers finish now; requests arriving before the NAR is cached still
    // join this download, which keeps the file open.
    status.send_replace(Status::Finished(Arc::clone(&active), Ok(())));
    let narinfo = fetch_narinfo_from_peer(state.http_client.clone(), peer, nar.hash.clone())
        .await
        .map(|(_, narinfo)| narinfo);
    match cache_narinfo(&nar, &active, nar_size, narinfo) {
        Some(narinfo) => {
            if let Err(e) = state
                .nar_cache
                .insert_download(&nar.tmp_path, narinfo)
                .await
            {
                tracing::error!("Failed to cache NAR {}: {:#}", nar.hash, e);
            }
        }
        None => tracing::info!("Not caching NAR {}: no peer narinfo describes it", nar.hash),
    }
    // Left behind unless the cache took it.
    remove_tmp(&nar.tmp_path).await;
    registry.downloads.lock().await.remove(&nar.nar_hash);
}

/// A download that got its first chunk, once it has ended.
struct Downloaded {
    active: Arc<Active>,
    finished: Result<(), multifetch::Error>,
    /// Size of the decompressed NAR, if the download was verified.
    nar_size: Option<u64>,
    /// A peer in the group that served the file.
    peer: String,
}

/// `narinfo` in irisd's form, if it describes the verified download of `nar`.
fn cache_narinfo(
    nar: &Nar,
    active: &Active,
    nar_size: Option<u64>,
    narinfo: Option<NarInfo>,
) -> Option<NarInfo> {
    let mut narinfo = narinfo?;
    let matches = narinfo.store_path.strip_prefix("/nix/store/") == Some(&nar.store_name)
        && narinfo.nar_hash == nar.nar_hash
        && Some(narinfo.nar_size) == nar_size
        && narinfo.file_hash == active.file_hash
        && narinfo.file_size == active.file_size;
    if !matches {
        return None;
    }
    narinfo.url = nar_url(&nar.nar_hash, &nar.store_name);
    narinfo.compression = Compression::Zstd;
    Some(narinfo)
}

/// Download `nar` from the first group of peers to deliver a first chunk,
/// publishing it to readers once one does.
async fn download(
    state: &AppState,
    nar: &Nar,
    status: &watch::Sender<Status>,
) -> Result<Downloaded, StatusCode> {
    let candidates = state
        .peer_blooms
        .lookup_stream(&state.config.peers.urls, &nar.hash, &state.http_client)
        .await;
    let suppliers = Suppliers::new(
        state.http_client.clone(),
        state.chunk_client.clone(),
        &nar.nar_path,
        candidates,
    );
    let mut tried = HashSet::new();

    while let Some(first) = suppliers.next_group(&tried).await {
        let file_hash = first.file_hash;
        let file_size = first.file_size;
        let peer = peer_of(&first.url).to_string();
        tried.insert(file_hash);

        // Opened synchronously, so a cancelled download cannot create the
        // file after it has been cleaned up.
        let store = match SparseFile::create(&nar.tmp_path, file_size) {
            Ok(store) => Arc::new(store),
            Err(e) => {
                tracing::error!("Failed to create {}: {}", nar.tmp_path.display(), e);
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        };
        let nar_size = Arc::new(OnceLock::new());
        let config = multifetch::Config {
            chunk_size: state.peer_nars.chunk_size,
            ..Default::default()
        };
        let download = tracing::info_span!("group", %file_hash).in_scope(|| {
            multifetch::start(
                config,
                file_size,
                suppliers.group(first),
                Arc::clone(&store),
                NarVerifier::new(file_hash, nar.nar_hash, Arc::clone(&nar_size)),
            )
        });

        let mut watermark = download.watermark();
        if watermark.wait_for(|&w| w > 0).await.is_ok() {
            tracing::info!("Proxying NAR {} from peers serving {}", nar.hash, file_hash);
            let active = Arc::new(Active {
                store,
                file_hash,
                file_size,
                watermark,
            });
            status.send_replace(Status::Streaming(Arc::clone(&active)));
            let finished = download.finish().await;
            return Ok(Downloaded {
                active,
                finished,
                nar_size: nar_size.get().copied(),
                peer,
            });
        }

        if let Err(e) = download.finish().await {
            tracing::warn!(
                "NAR {} from the {} group failed before its first byte: {}",
                nar.hash,
                file_hash,
                e
            );
        }
        remove_tmp(&nar.tmp_path).await;
    }

    Err(StatusCode::NOT_FOUND)
}

async fn remove_tmp(path: &Path) {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            tracing::warn!("Failed to delete {}: {}", path.display(), e);
        }
        _ => {}
    }
}

/// One response's part of a download: bytes `pos..end` of the file.
struct Reader {
    active: Arc<Active>,
    // Held so that the download counts this response as a reader.
    status: watch::Receiver<Status>,
    watermark: watch::Receiver<u64>,
    pos: u64,
    end: u64,
    read_size: u64,
}

impl Reader {
    fn into_stream(self) -> impl Stream<Item = io::Result<Bytes>> + Send {
        futures::stream::try_unfold(self, |mut r| async move {
            if r.pos == r.end {
                if r.end == r.active.file_size {
                    r.verified().await?;
                }
                return Ok(None);
            }
            let pos = r.pos;
            let Ok(available) = r.watermark.wait_for(|&w| w > pos).await.map(|w| *w) else {
                r.verified().await?;
                unreachable!("a verified download's watermark reaches the end of the file");
            };
            let len = (available.min(r.end) - r.pos).min(r.read_size);
            let data = r.active.store.read_at(r.pos, len as usize).await?;
            r.pos += len;
            Ok(Some((data, r)))
        })
    }

    /// Wait for the download to end, failing unless it was verified.
    async fn verified(&mut self) -> io::Result<()> {
        match self
            .status
            .wait_for(|s| matches!(s, Status::Finished(..)))
            .await
            .as_deref()
        {
            Ok(Status::Finished(_, Ok(()))) => Ok(()),
            Ok(Status::Finished(_, Err(e))) => Err(io::Error::other(e.clone())),
            _ => Err(io::Error::other("download cancelled")),
        }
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

fn peer_nar_url(peer_url: &str, nar_path: &str) -> String {
    format!("{}/local/nar/{}", peer_url.trim_end_matches('/'), nar_path)
}

/// The peer URL that `peer_nar_url` made `nar_url` from.
fn peer_of(nar_url: &str) -> &str {
    nar_url.split("/local/nar/").next().unwrap_or(nar_url)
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
                let url = peer_nar_url(&peer_url, &nar_path);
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
/// NAR against the NarHash, recording the NAR's size once it passes.
struct NarVerifier {
    file: Sha256,
    file_hash: NarHash,
    nar: ZstdDecoder<HashWriter>,
    nar_hash: NarHash,
    nar_size: Arc<OnceLock<u64>>,
}

impl NarVerifier {
    fn new(file_hash: NarHash, nar_hash: NarHash, nar_size: Arc<OnceLock<u64>>) -> Self {
        Self {
            file: Sha256::new(),
            file_hash,
            nar: ZstdDecoder::new(HashWriter(Sha256::new(), 0)),
            nar_hash,
            nar_size,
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
            nar_size,
        } = self;
        let got = NarHash::from_bytes(file.finalize().into());
        anyhow::ensure!(got == file_hash, "file hash is {got}, expected {file_hash}");
        nar.shutdown().await.context("corrupt zstd stream")?;
        let HashWriter(hasher, size) = nar.into_inner();
        let got = NarHash::from_bytes(hasher.finalize().into());
        anyhow::ensure!(got == nar_hash, "NAR hash is {got}, expected {nar_hash}");
        nar_size.set(size).ok();
        Ok(())
    }
}

/// Hashes and counts what is written to it.
struct HashWriter(Sha256, u64);

impl AsyncWrite for HashWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.0.update(buf);
        self.1 += buf.len() as u64;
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
    use std::sync::atomic::AtomicU32;
    use std::sync::atomic::Ordering;

    use async_compression::tokio::bufread::ZstdEncoder;
    use axum::http::HeaderMap;
    use axum::http::Method;
    use axum::routing::get;
    use ogygia_nixutils::Nix;
    use rand::RngExt;
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use tokio::io::AsyncReadExt;
    use tokio::time::Instant;

    use super::*;
    use crate::bloom::local::LocalBloom;
    use crate::bloom::peers::PeerBlooms;
    use crate::config::CacheConfig;
    use crate::config::Config;
    use crate::nix::cache::NarCache;
    use crate::nix::cache::testing::cached_narinfo;

    const HASH: &str = "abc123dfg456hij789klm012nqr345px";
    const CHUNK: u64 = 1024;

    fn local_bloom() -> LocalBloom {
        let bloom = LocalBloom::new(0.01, 0.1);
        bloom.insert(HASH);
        bloom.finish_rebuild();
        bloom
    }

    fn sha256(data: &[u8]) -> NarHash {
        NarHash::from_bytes(Sha256::digest(data).into())
    }

    async fn compress(nar: &[u8]) -> Bytes {
        let mut compressed = Vec::new();
        ZstdEncoder::new(nar)
            .read_to_end(&mut compressed)
            .await
            .unwrap();
        compressed.into()
    }

    /// A peer's narinfo for `file`, the compressed form of `nar`.
    fn peer_narinfo(file: &Bytes, nar: &[u8]) -> String {
        let narinfo = NarInfo {
            store_path: format!("/nix/store/{HASH}-test"),
            url: "nar/elsewhere.nar.xz".to_string(),
            compression: Compression::Xz,
            file_hash: sha256(file),
            file_size: file.len() as u64,
            nar_hash: sha256(nar),
            nar_size: nar.len() as u64,
            references: Vec::new(),
            deriver: None,
            signatures: Vec::new(),
            ca: Some("fixed:sha256:test".to_string()),
        };
        narinfo.to_string()
    }

    /// A zstd-compressed NAR, the hex NarHash of the NAR and a peer's
    /// narinfo for it.
    async fn compressed_nar() -> (Bytes, String, String) {
        let nar: Vec<u8> = (0..20_000u32).map(|i| (i % 97) as u8).collect();
        let file = compress(&nar).await;
        let narinfo = peer_narinfo(&file, &nar);
        (file, sha256(&nar).to_hex(), narinfo)
    }

    /// A compressed NAR of `len` incompressible bytes, its NarHash in hex
    /// and a peer's narinfo for it.
    async fn random_nar(len: usize, seed: u64) -> (Bytes, String, String) {
        let mut rng = StdRng::seed_from_u64(seed);
        let nar: Vec<u8> = (0..len).map(|_| rng.random()).collect();
        let file = compress(&nar).await;
        let narinfo = peer_narinfo(&file, &nar);
        (file, sha256(&nar).to_hex(), narinfo)
    }

    fn nar_path(nar_hash: &str) -> String {
        format!("{nar_hash}/{HASH}-test.nar.zst")
    }

    fn chunks(file: &Bytes) -> u32 {
        file.len().div_ceil(CHUNK as usize) as u32
    }

    fn cache_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    struct MockPeer {
        file: Bytes,
        /// Whether the cache-only probe, answered after `cache_probe_delay`,
        /// gets `200` rather than `504`.
        cached: bool,
        cache_probe_delay: Duration,
        /// Whether range requests succeed.
        serves_ranges: bool,
        /// How long range requests after the first chunk wait to answer.
        slow: Duration,
        /// Each range body comes in five pieces `piece_delay` apart.
        piece_delay: Duration,
        /// Served from `/local/{HASH}.narinfo`, which is `404` if `None`.
        narinfo: Option<String>,
    }

    impl Default for MockPeer {
        fn default() -> Self {
            Self {
                file: Bytes::new(),
                cached: true,
                cache_probe_delay: Duration::ZERO,
                serves_ranges: true,
                slow: Duration::ZERO,
                piece_delay: Duration::ZERO,
                narinfo: None,
            }
        }
    }

    #[derive(Default)]
    struct Requests {
        probes: AtomicU32,
        range_gets: AtomicU32,
    }

    impl Requests {
        fn counts(&self) -> (u32, u32) {
            (
                self.probes.load(Ordering::SeqCst),
                self.range_gets.load(Ordering::SeqCst),
            )
        }
    }

    /// A peer advertising `HASH` that serves `peer.file` from `/local/nar`.
    async fn mock_peer(peer: MockPeer) -> (String, Arc<Requests>) {
        let requests = Arc::new(Requests::default());
        let counter = Arc::clone(&requests);
        let bloom = local_bloom().serialize().unwrap().unwrap();
        let MockPeer {
            file,
            cached,
            cache_probe_delay,
            serves_ranges,
            slow,
            piece_delay,
            narinfo,
        } = peer;
        let file_hash = sha256(&file).to_sri();
        let router = axum::Router::new()
            .route("/bloom", get(move || async move { bloom }))
            .route(
                "/local/{narinfo_path}",
                get(
                    move |axum::extract::Path(path): axum::extract::Path<String>| async move {
                        match narinfo {
                            Some(narinfo) if path == format!("{HASH}.narinfo") => {
                                narinfo.into_response()
                            }
                            _ => StatusCode::NOT_FOUND.into_response(),
                        }
                    },
                ),
            )
            .route(
                "/local/nar/{*path}",
                get(move |method: Method, headers: HeaderMap| async move {
                    if method == Method::HEAD {
                        counter.probes.fetch_add(1, Ordering::SeqCst);
                    }
                    if headers.contains_key("cache-control") {
                        tokio::time::sleep(cache_probe_delay).await;
                        if !cached {
                            return StatusCode::GATEWAY_TIMEOUT.into_response();
                        }
                    }
                    let range = headers.get("range").and_then(|v| v.to_str().ok());
                    match (method, range) {
                        (Method::GET, Some(range)) => {
                            counter.range_gets.fetch_add(1, Ordering::SeqCst);
                            if !serves_ranges {
                                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                            }
                            let (start, end) = range
                                .strip_prefix("bytes=")
                                .and_then(|r| r.split_once('-'))
                                .unwrap();
                            let (start, end): (usize, usize) =
                                (start.parse().unwrap(), end.parse().unwrap());
                            if start > 0 {
                                tokio::time::sleep(slow).await;
                            }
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
        (url, requests)
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    async fn app_state(
        peers: Vec<String>,
        cache_dir: &Path,
        http_client: reqwest::Client,
        chunk_client: reqwest::Client,
    ) -> Arc<AppState> {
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
        nar_cache.recover().await.unwrap();
        Arc::new(AppState {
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
            peer_nars: PeerNars {
                chunk_size: CHUNK,
                ..Default::default()
            },
        })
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

    /// Wait for every download to be cached or dropped.
    async fn settled(state: &AppState) {
        while !state.peer_nars.downloads.lock().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// `GET /nar/{nar_path}`, with `range` as its `Range` header.
    async fn get_nar(state: &Arc<AppState>, nar_hash: &str, range: Option<&str>) -> Response {
        let mut headers = HeaderMap::new();
        if let Some(range) = range {
            headers.insert(RANGE, range.parse().unwrap());
        }
        handlers::get_nar(
            axum::extract::State(Arc::clone(state)),
            headers,
            axum::extract::Path(nar_path(nar_hash)),
        )
        .await
    }

    fn cached_pair() -> [String; 2] {
        [
            format!("{HASH}-test.nar.zst"),
            format!("{HASH}-test.narinfo"),
        ]
    }

    async fn body(response: Response) -> Bytes {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
    }

    /// The first group to answer fails before its first byte, so the NAR
    /// comes from the group found by the lazy plain probe instead.
    #[tokio::test]
    async fn test_switches_to_a_reserve_group() {
        let (compressed, nar_hash, narinfo) = compressed_nar().await;
        let (broken, broken_requests) = mock_peer(MockPeer {
            file: Bytes::from_static(b"another compression"),
            serves_ranges: false,
            ..Default::default()
        })
        .await;
        let (good, good_requests) = mock_peer(MockPeer {
            file: compressed.clone(),
            narinfo: Some(narinfo),
            cached: false,
            cache_probe_delay: Duration::from_millis(100),
            ..Default::default()
        })
        .await;

        let cache_dir = tempfile::tempdir().unwrap();
        let state = app_state(vec![broken, good], cache_dir.path(), client(), client()).await;
        let response = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), None).await;
        assert_eq!(body_of(response, compressed.len()).await, compressed);
        assert_eq!(broken_requests.counts().1, 1);
        assert_eq!(good_requests.counts().1, 1);
        settled(&state).await;
        assert_eq!(cache_files(cache_dir.path()), cached_pair());
    }

    /// A chunk that takes longer than the probe client's total timeout
    /// arrives in one request.
    #[tokio::test]
    async fn test_slow_chunk_outlasts_the_client_timeout() {
        let (compressed, nar_hash, narinfo) = compressed_nar().await;
        let (peer, requests) = mock_peer(MockPeer {
            file: compressed.clone(),
            narinfo: Some(narinfo),
            piece_delay: Duration::from_millis(100),
            ..Default::default()
        })
        .await;

        let cache_dir = tempfile::tempdir().unwrap();
        let http_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let state = app_state(vec![peer], cache_dir.path(), http_client, client()).await;

        let response = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), None).await;
        assert_eq!(body_of(response, compressed.len()).await, compressed);
        assert_eq!(requests.counts().1, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_second_request_joins_download() {
        let (compressed, nar_hash, narinfo) = random_nar(4096, 1).await;
        let (peer, requests) = mock_peer(MockPeer {
            file: compressed.clone(),
            narinfo: Some(narinfo),
            slow: Duration::from_secs(1),
            ..Default::default()
        })
        .await;
        let cache_dir = tempfile::tempdir().unwrap();
        let state = app_state(vec![peer], cache_dir.path(), client(), client()).await;

        let first = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), None).await;
        let second = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), None).await;
        for response in [&first, &second] {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["accept-ranges"], "bytes");
        }
        let (first, second) = tokio::join!(body(first), body(second));
        assert_eq!(first, compressed);
        assert_eq!(second, compressed);
        assert_eq!(requests.counts(), (1, chunks(&compressed)));
    }

    #[tokio::test(start_paused = true)]
    async fn test_range_resume_within_grace_joins_download() {
        let (compressed, nar_hash, narinfo) = random_nar(4096, 2).await;
        let (peer, requests) = mock_peer(MockPeer {
            file: compressed.clone(),
            narinfo: Some(narinfo),
            slow: Duration::from_secs(10),
            ..Default::default()
        })
        .await;
        let cache_dir = tempfile::tempdir().unwrap();
        let state = app_state(vec![peer], cache_dir.path(), client(), client()).await;

        let response = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), None).await;
        let mut stream = response.into_body().into_data_stream();
        let received = stream.next().await.unwrap().unwrap();
        drop(stream);
        for _ in 0..5 {
            tokio::time::advance(Duration::from_secs(1)).await;
        }

        let offset = received.len() as u64;
        let range = Some((offset, None));
        let response = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), range).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()["content-range"],
            format!(
                "bytes {offset}-{}/{}",
                compressed.len() - 1,
                compressed.len()
            )
            .as_str()
        );
        assert_eq!(body(response).await, compressed.slice(offset as usize..));
        assert_eq!(requests.counts(), (1, chunks(&compressed)));
    }

    #[tokio::test(start_paused = true)]
    async fn test_unread_download_is_cancelled_after_grace() {
        let (compressed, nar_hash, narinfo) = random_nar(4096, 3).await;
        let (peer, requests) = mock_peer(MockPeer {
            file: compressed.clone(),
            narinfo: Some(narinfo),
            slow: Duration::from_secs(20),
            ..Default::default()
        })
        .await;
        let cache_dir = tempfile::tempdir().unwrap();
        let state = app_state(vec![peer], cache_dir.path(), client(), client()).await;

        let response = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), None).await;
        let mut stream = response.into_body().into_data_stream();
        stream.next().await.unwrap().unwrap();
        drop(stream);
        let dropped = Instant::now();

        let key = NarHash::from_hex(&nar_hash).unwrap();
        let tmp = cache_dir
            .path()
            .join(format!("{HASH}-test.{nar_hash}.nar.zst.tmp"));
        while state.peer_nars.downloads.lock().await.contains_key(&key) {
            assert!(tmp.exists());
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        let elapsed = dropped.elapsed();
        assert!(
            (GRACE..GRACE + Duration::from_secs(5)).contains(&elapsed),
            "cancelled after {elapsed:?}"
        );
        assert!(cache_files(cache_dir.path()).is_empty());
        assert!(state.nar_cache.get(HASH).await.is_none());
        let (probes, range_gets) = requests.counts();
        assert_eq!(probes, 1);
        assert!(range_gets < chunks(&compressed));

        let range = Some((CHUNK, None));
        let response = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), range).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(start_paused = true)]
    async fn test_completed_download_is_served_from_cache() {
        let (compressed, nar_hash, narinfo) = random_nar(4096, 4).await;
        let (peer, requests) = mock_peer(MockPeer {
            file: compressed.clone(),
            narinfo: Some(narinfo),
            ..Default::default()
        })
        .await;
        let cache_dir = tempfile::tempdir().unwrap();
        let state = app_state(vec![peer], cache_dir.path(), client(), client()).await;

        let response = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), None).await;
        assert_eq!(response.headers()["accept-ranges"], "bytes");
        assert_eq!(body(response).await, compressed);
        settled(&state).await;
        assert_eq!(cache_files(cache_dir.path()), cached_pair());
        let cached = cached_narinfo(&state.nar_cache, HASH).await;
        assert_eq!(
            cached.url,
            nar_url(&cached.nar_hash, &format!("{HASH}-test"))
        );
        assert_eq!(cached.compression, Compression::Zstd);
        assert!(state.local_bloom.contains(HASH));
        let downloaded = requests.counts();

        let response = get_nar(&state, &nar_hash, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["accept-ranges"], "bytes");
        assert_eq!(body(response).await, compressed);

        let response = get_nar(&state, &nar_hash, Some("bytes=100-199")).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(body(response).await, compressed.slice(100..200));
        assert_eq!(requests.counts(), downloaded);
    }

    #[tokio::test(start_paused = true)]
    async fn test_completed_download_is_served_after_recovery() {
        let (compressed, nar_hash, narinfo) = random_nar(4096, 8).await;
        let (peer, requests) = mock_peer(MockPeer {
            file: compressed.clone(),
            narinfo: Some(narinfo),
            ..Default::default()
        })
        .await;
        let cache_dir = tempfile::tempdir().unwrap();
        let state = app_state(vec![peer.clone()], cache_dir.path(), client(), client()).await;
        let response = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), None).await;
        assert_eq!(body(response).await, compressed);
        settled(&state).await;
        let downloaded = requests.counts();

        let state = app_state(vec![peer], cache_dir.path(), client(), client()).await;
        let response = get_nar(&state, &nar_hash, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body(response).await, compressed);
        assert_eq!(requests.counts(), downloaded);
    }

    /// A download is served but not cached without a peer narinfo that
    /// describes it.
    #[tokio::test(start_paused = true)]
    async fn test_download_without_matching_narinfo_is_not_cached() {
        let (compressed, nar_hash, _) = random_nar(4096, 9).await;
        let (_, _, other) = random_nar(4096, 10).await;
        for narinfo in [None, Some(other)] {
            let (peer, _) = mock_peer(MockPeer {
                file: compressed.clone(),
                narinfo,
                ..Default::default()
            })
            .await;
            let cache_dir = tempfile::tempdir().unwrap();
            let state = app_state(vec![peer], cache_dir.path(), client(), client()).await;

            let response = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), None).await;
            assert_eq!(body(response).await, compressed);
            settled(&state).await;
            assert!(cache_files(cache_dir.path()).is_empty());
            assert!(state.nar_cache.get(HASH).await.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_check_caches_nothing() {
        let (compressed, _, narinfo) = random_nar(4096, 5).await;
        let (_, nar_hash, _) = random_nar(4096, 6).await;
        let (peer, _) = mock_peer(MockPeer {
            file: compressed,
            narinfo: Some(narinfo),
            ..Default::default()
        })
        .await;
        let cache_dir = tempfile::tempdir().unwrap();
        let state = app_state(vec![peer], cache_dir.path(), client(), client()).await;

        let response = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .is_err()
        );
        assert!(cache_files(cache_dir.path()).is_empty());
        assert!(state.nar_cache.get(HASH).await.is_none());
        assert!(state.peer_nars.downloads.lock().await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_download_leaves_local_compression_file_alone() {
        let (compressed, nar_hash, narinfo) = random_nar(4096, 7).await;
        let (peer, _) = mock_peer(MockPeer {
            file: compressed.clone(),
            narinfo: Some(narinfo),
            ..Default::default()
        })
        .await;
        let cache_dir = tempfile::tempdir().unwrap();
        let state = app_state(vec![peer], cache_dir.path(), client(), client()).await;
        let local = cache_dir.path().join(format!("{HASH}-test.nar.zst.tmp"));
        std::fs::write(&local, b"local").unwrap();

        let response = serve(&state, HASH, &nar_hash, &nar_path(&nar_hash), None).await;
        assert_eq!(body(response).await, compressed);
        settled(&state).await;
        assert_eq!(std::fs::read(&local).unwrap(), b"local");
        assert_eq!(
            cache_files(cache_dir.path()),
            [
                format!("{HASH}-test.nar.zst"),
                format!("{HASH}-test.nar.zst.tmp"),
                format!("{HASH}-test.narinfo"),
            ]
        );
    }
}
