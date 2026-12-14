use std::future::Future;
use std::io;
use std::io::SeekFrom;
use std::path::Path;

use bytes::Bytes;
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncSeekExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

/// Fixed-length storage the file is assembled in.
pub trait ChunkStore: Send + Sync + 'static {
    fn write_at(&self, offset: u64, data: &[u8]) -> impl Future<Output = io::Result<()>> + Send;
    fn read_at(&self, offset: u64, len: usize) -> impl Future<Output = io::Result<Bytes>> + Send;
}

/// A [`ChunkStore`] backed by a sparse file, which the caller removes when
/// it is done with it.
pub struct SparseFile {
    file: Mutex<File>,
}

impl SparseFile {
    /// Creates `path`, which must not exist, with length `len`.
    pub fn create(path: &Path, len: u64) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        file.set_len(len)?;
        Ok(Self {
            file: Mutex::new(File::from_std(file)),
        })
    }
}

impl ChunkStore for SparseFile {
    async fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut file = self.file.lock().await;
        file.seek(SeekFrom::Start(offset)).await?;
        file.write_all(data).await?;
        file.flush().await
    }

    async fn read_at(&self, offset: u64, len: usize) -> io::Result<Bytes> {
        let mut file = self.file.lock().await;
        file.seek(SeekFrom::Start(offset)).await?;
        let mut data = vec![0; len];
        file.read_exact(&mut data).await?;
        Ok(data.into())
    }
}
