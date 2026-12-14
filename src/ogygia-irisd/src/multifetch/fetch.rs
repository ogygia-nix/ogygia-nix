use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use bytes::BytesMut;
use futures::StreamExt;
use tokio::time::Instant;

use super::schedule::Progress;
use super::source::Fault;
use super::source::RangeSource;

/// What a request received, and why it stopped early if it did.
pub type Fetched = (Bytes, Result<(), Fault>);

/// Fetch `range`, failing on a stall or a body of the wrong length.
pub async fn fetch<S: RangeSource>(
    source: Arc<S>,
    range: Range<u64>,
    stall_timeout: Duration,
    progress: Progress,
) -> Fetched {
    let mut data = BytesMut::with_capacity((range.end - range.start) as usize);
    let result = receive(&*source, range, stall_timeout, &progress, &mut data).await;
    (data.freeze(), result)
}

async fn receive<S: RangeSource>(
    source: &S,
    range: Range<u64>,
    stall_timeout: Duration,
    progress: &Progress,
    data: &mut BytesMut,
) -> Result<(), Fault> {
    let transport = |e| Err(Fault::Transport(e));
    let len = (range.end - range.start) as usize;
    let mut body = match tokio::time::timeout(stall_timeout, source.fetch(range)).await {
        Err(_) => return transport(anyhow::anyhow!("no response within {stall_timeout:?}")),
        Ok(body) => body?,
    };
    loop {
        let piece = match tokio::time::timeout(stall_timeout, body.next()).await {
            // It broke off after its last byte, so the range is complete.
            Err(_) | Ok(Some(Err(_))) if data.len() == len => break,
            Err(_) => {
                return transport(anyhow::anyhow!(
                    "stalled after {} of {} bytes",
                    data.len(),
                    len
                ));
            }
            Ok(None) => break,
            Ok(Some(Err(e))) => return transport(e),
            Ok(Some(Ok(piece))) => piece,
        };
        if piece.is_empty() {
            continue;
        }
        if data.len() + piece.len() > len {
            return Err(Fault::Integrity(anyhow::anyhow!(
                "body longer than the {len} bytes requested"
            )));
        }
        data.extend_from_slice(&piece);
        progress.record(data.len() as u64, Instant::now);
    }
    if data.len() < len {
        return transport(anyhow::anyhow!(
            "short body: {} of {} bytes",
            data.len(),
            len
        ));
    }
    Ok(())
}
