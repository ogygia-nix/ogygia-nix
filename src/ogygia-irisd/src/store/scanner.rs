//! Store scanner for indexing /nix/store paths and NAR cache entries into the
//! bloom filter.
//!
//! Queries the Nix SQLite database directly for all serveable (signed or
//! content-addressed) store paths and inserts their hashes, together with
//! those of serveable NAR cache entries, into the bloom filter. After the
//! initial scan, stays alive to service rebuild requests from the store
//! watcher and the NAR cache.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use ogygia_nixutils::Nix;
use tokio::sync::mpsc;

use crate::bloom::local::LocalBloom;
use crate::nix::cache::NarCache;

/// Store scanner for indexing existing paths
pub struct StoreScanner {
    bloom: Arc<LocalBloom>,
    nar_cache: Arc<NarCache>,
    nix: Nix,
    rebuild_rx: mpsc::Receiver<()>,
}

impl StoreScanner {
    /// Create a new store scanner with a channel for rebuild requests.
    pub fn new(
        bloom: Arc<LocalBloom>,
        nar_cache: Arc<NarCache>,
        nix: Nix,
        rebuild_rx: mpsc::Receiver<()>,
    ) -> Self {
        Self {
            bloom,
            nar_cache,
            nix,
            rebuild_rx,
        }
    }

    /// Loop waiting for rebuild requests.
    pub async fn run_rebuild_loop(mut self) -> Result<()> {
        while self.rebuild_rx.recv().await.is_some() {
            if !self.bloom.needs_rebuild() {
                tracing::debug!("Rebuild requested but threshold no longer exceeded, skipping");
                continue;
            }

            tracing::info!(
                "Starting bloom filter rebuild ({} deletions / {} elements)",
                self.bloom.deletion_count(),
                self.bloom.element_count(),
            );

            self.bloom.start_rebuild();
            self.scan("Rebuild scan").await?;
            self.bloom.finish_rebuild();

            tracing::info!(
                "Bloom filter rebuild complete: {} paths indexed",
                self.bloom.element_count(),
            );
        }

        Ok(())
    }

    /// Insert the hashes of all serveable store paths and NAR cache entries
    /// into the bloom filter.
    pub async fn scan(&self, label: &str) -> Result<ScanStats> {
        tracing::info!("{}: starting...", label);

        let mut hashes: HashSet<String> = self
            .nix
            .serveable_hashes()
            .await?
            .into_iter()
            .map(|hash| hash.as_str().to_string())
            .collect();
        self.nar_cache
            .serveable_hashes(|hash| {
                hashes.insert(hash.to_string());
            })
            .await;

        let indexed = hashes.len();
        for hash in &hashes {
            self.bloom.insert(hash);
        }

        tracing::info!("{}: {} paths indexed", label, indexed);

        Ok(ScanStats { indexed })
    }
}

/// Statistics from a store scan
#[derive(Debug, Default)]
pub struct ScanStats {
    /// Number of paths indexed into bloom filter
    pub indexed: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nix::cache::testing::nar_cache;
    use crate::nix::cache::testing::path_info;
    use crate::nix::cache::testing::write_entry;

    /// The scan indexes serveable paths in the store or the cache, each once.
    #[tokio::test]
    async fn test_scan_covers_store_and_cache() {
        let both = path_info("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-both", b"a", true);
        let store_only = path_info("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-store", b"b", true);
        let unsigned_store = path_info("cccccccccccccccccccccccccccccccc-store", b"c", false);
        let cache_only = path_info("dddddddddddddddddddddddddddddddd-cache", b"d", true);
        let unsigned_cache = path_info("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-cache", b"e", false);
        let dir = tempfile::tempdir().unwrap();
        for (info, nar) in [(&both, b"a"), (&cache_only, b"d"), (&unsigned_cache, b"e")] {
            write_entry(dir.path(), info, nar, true).await;
        }
        let store = [both, store_only, unsigned_store];
        let (cache, bloom) = nar_cache(dir.path(), &store).await;
        cache.recover().await.unwrap();

        let scanner = StoreScanner::new(
            Arc::clone(&bloom),
            Arc::new(cache),
            Nix::in_memory(&store).await.unwrap(),
            mpsc::channel(1).1,
        );
        assert_eq!(scanner.scan("test").await.unwrap().indexed, 3);
        assert_eq!(bloom.element_count(), 3);
        for hash in ["a", "b", "d"] {
            assert!(bloom.contains(&hash.repeat(32)), "{hash} missing");
        }
        for hash in ["c", "e"] {
            assert!(!bloom.contains(&hash.repeat(32)), "{hash} present");
        }
    }
}
