//! Chunked download of one file from many interchangeable sources.
//!
//! Every source must serve byte-identical content. Sources are admitted in
//! the order the source stream yields them and fetch chunks in file order,
//! so the in-order prefix grows as early as possible. A source that serves
//! the wrong thing leaves the download. One whose transfer fails rests and
//! is retried, leaving only after repeated failures without progress, and
//! whichever source takes its chunk next fetches only the bytes still
//! missing.

mod driver;
mod fetch;
mod schedule;
mod source;
mod store;
#[cfg(test)]
mod tests;
mod verify;

use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures::Stream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::Instrument;

use self::driver::Driver;
pub use self::source::ByteStream;
pub use self::source::Fault;
pub use self::source::RangeSource;
pub use self::store::ChunkStore;
pub use self::store::SparseFile;
pub use self::verify::Verifier;

/// Tuning for one download.
pub struct Config {
    /// Bytes per range request; the last chunk may be shorter.
    pub chunk_size: u64,
    /// At most one more source is admitted per interval.
    pub admission_interval: Duration,
    /// A request that delivers nothing for this long is a fault.
    pub stall_timeout: Duration,
    /// Most sources active at once; `None` means one per chunk plus one.
    pub peer_cap: Option<usize>,
    /// A chunk whose request has delivered no byte after this long may be
    /// duplicated on another source.
    pub ttfb_limit: Duration,
    /// A chunk whose request runs slower than this fraction of the median
    /// rate of the other sources may be duplicated.
    pub slow_ratio: f64,
    /// How long a duplicate runs before it is kept or cancelled.
    pub trial: Duration,
    /// Admission stops once a trial slows the original by at least this
    /// fraction of the duplicate's rate.
    pub bottleneck_ratio: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            chunk_size: 2 * 1024 * 1024,
            admission_interval: Duration::from_millis(10),
            stall_timeout: Duration::from_secs(30),
            peer_cap: None,
            ttfb_limit: Duration::from_millis(500),
            slow_ratio: 0.1,
            trial: Duration::from_secs(2),
            bottleneck_ratio: 0.5,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no source left to fetch from")]
    NoSources,
    #[error("chunk store failed: {0}")]
    Store(#[from] io::Error),
    #[error("verification failed: {0:#}")]
    Verify(anyhow::Error),
}

/// How a download ended.
pub struct Completion {
    pub result: Result<(), Error>,
    /// Every admitted source, in admission order.
    pub sources: Vec<SourceStats>,
}

#[derive(Debug, Clone)]
pub struct SourceStats {
    pub source: String,
    /// When the source stream yielded it, from the start of the download.
    pub arrived_after: Duration,
    /// Time to first byte of its first request that delivered one.
    pub first_byte: Option<Duration>,
    pub chunks_won: usize,
    pub bytes_won: u64,
    /// Why it left the download, if it did.
    pub fault: Option<String>,
}

/// A running download. Dropping it cancels the download.
pub struct Download {
    watermark: watch::Receiver<u64>,
    task: AbortOnDrop,
}

struct AbortOnDrop(JoinHandle<Completion>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Download {
    /// Bytes below the watermark are final in the store and have passed
    /// [`Verifier::update`]. It never decreases, and the channel closes when
    /// the download ends.
    pub fn watermark(&self) -> watch::Receiver<u64> {
        self.watermark.clone()
    }

    pub async fn finish(mut self) -> Completion {
        match (&mut self.task.0).await {
            Ok(completion) => completion,
            Err(e) => std::panic::resume_unwind(e.into_panic()),
        }
    }
}

/// Start downloading a `file_size`-byte file into `store`, which must
/// already be that long, from the sources `sources` yields.
///
/// The source stream is polled only when another source is wanted, and a
/// download that runs out of sources waits until the stream ends before it
/// fails.
pub fn start<S, St, C, V>(
    config: Config,
    file_size: u64,
    sources: St,
    store: Arc<C>,
    verifier: V,
) -> Download
where
    S: RangeSource,
    St: Stream<Item = S> + Send + 'static,
    C: ChunkStore,
    V: Verifier,
{
    let (watermark_tx, watermark) = watch::channel(0);
    let driver = Driver::new(config, file_size, store, watermark_tx);
    let task = tokio::spawn(
        driver
            .run(sources, verifier)
            .instrument(tracing::Span::current()),
    );
    Download {
        watermark,
        task: AbortOnDrop(task),
    }
}
