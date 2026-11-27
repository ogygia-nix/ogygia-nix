use std::fmt;
use std::future::Future;
use std::ops::Range;

use bytes::Bytes;
use futures::stream::BoxStream;

/// The body of a range response.
pub type ByteStream = BoxStream<'static, anyhow::Result<Bytes>>;

/// Why a request failed.
#[derive(Debug, thiserror::Error)]
pub enum Fault {
    /// The transfer broke off or never got through; the source is retried
    /// after a rest.
    #[error("{0:#}")]
    Transport(anyhow::Error),
    /// The source serves something other than the requested range of the
    /// file; it leaves the download.
    #[error("{0:#}")]
    Integrity(anyhow::Error),
}

/// One place the file can be fetched from.
pub trait RangeSource: fmt::Display + Send + Sync + 'static {
    /// Fetch `range` of the file. An error in the stream is a transport
    /// fault.
    fn fetch(&self, range: Range<u64>) -> impl Future<Output = Result<ByteStream, Fault>> + Send;
}
