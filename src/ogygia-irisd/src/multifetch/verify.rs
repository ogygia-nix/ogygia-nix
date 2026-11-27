use std::future::Future;

/// Checks the file, fed the whole of it once and in order as the download
/// proceeds. `update` may reject it early; `finalize` decides whether it is
/// accepted.
pub trait Verifier: Send + 'static {
    fn update(&mut self, data: &[u8]) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn finalize(self) -> impl Future<Output = anyhow::Result<()>> + Send;
}
