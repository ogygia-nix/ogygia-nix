//! Disk-backed store of zstd-compressed NARs and their narinfo
//!
//! Each entry is a `{store_name}.nar.zst` file with a `{store_name}.narinfo`
//! beside it, so an entry can be served after its path has left the Nix
//! store. `moka::future::Cache` indexes the entries in memory with
//! time-to-idle and weighted-size eviction.

use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use async_compression::tokio::bufread::ZstdDecoder;
use async_compression::tokio::bufread::ZstdEncoder;
use moka::future::Cache;
use moka::notification::RemovalCause;
use moka::ops::compute::CompResult;
use moka::ops::compute::Op;
use ogygia_nixutils::NarHash;
use ogygia_nixutils::NarInfo;
use ogygia_nixutils::Nix;
use ogygia_nixutils::PathInfo;
use ogygia_nixutils::StoreHash;
use sha2::Digest;
use sha2::Sha256;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::bloom::local::LocalBloom;
use crate::config::CacheConfig;
use crate::nix::narinfo::narinfo_from_path_info;

/// The files backing one cache entry.
struct EntryFiles {
    nar: PathBuf,
    narinfo: PathBuf,
}

impl EntryFiles {
    fn new(dir: &Path, store_name: &str) -> Self {
        Self {
            nar: dir.join(format!("{store_name}.nar.zst")),
            narinfo: dir.join(format!("{store_name}.narinfo")),
        }
    }

    async fn remove(&self) {
        for path in [&self.nar, &self.narinfo] {
            if let Err(e) = tokio::fs::remove_file(path).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!("Failed to delete {}: {}", path.display(), e);
            }
        }
    }
}

/// A cached, zstd-compressed NAR. Its narinfo stays on disk.
pub struct CachedNar {
    store_name: Box<str>,
    file_size: u64,
    /// `false` once the entry is evicted or replaced. Readers hold the read
    /// lock while they read the narinfo and open the NAR, and an entry is
    /// retired under the write lock before its files are replaced or
    /// deleted, so the two always describe each other; an open fd keeps the
    /// inode alive after unlink.
    live: tokio::sync::RwLock<bool>,
}

impl CachedNar {
    fn new(store_name: &str, file_size: u64) -> Arc<Self> {
        Arc::new(Self {
            store_name: store_name.into(),
            file_size,
            live: tokio::sync::RwLock::new(true),
        })
    }

    /// Mark the entry retired, returning whether it was live.
    async fn retire(&self) -> bool {
        std::mem::take(&mut *self.live.write().await)
    }
}

/// Disk-backed store of NARs and their narinfo, with moka-managed eviction.
///
/// Entries that are signed or content-addressed are inserted into the local
/// bloom. Evicting an entry whose path is not in the Nix store counts as a
/// bloom deletion.
pub struct NarCache {
    cache: Cache<String, Arc<CachedNar>>,
    dir: PathBuf,
    nix: Nix,
    bloom: Arc<LocalBloom>,
}

impl NarCache {
    /// Create a new NAR cache from configuration.
    ///
    /// Creates the cache directory if it does not exist. `rebuild_tx`
    /// receives a request when evictions push the bloom past its rebuild
    /// threshold.
    pub async fn new(
        config: &CacheConfig,
        nix: Nix,
        bloom: Arc<LocalBloom>,
        rebuild_tx: mpsc::Sender<()>,
    ) -> Result<Self> {
        tokio::fs::create_dir_all(&config.dir)
            .await
            .with_context(|| format!("Failed to create cache dir: {}", config.dir.display()))?;

        let listener_dir = config.dir.clone();
        let listener_nix = nix.clone();
        let listener_bloom = Arc::clone(&bloom);
        let mut builder = Cache::builder()
            .weigher(|_key: &String, value: &Arc<CachedNar>| -> u32 {
                value.file_size.min(u32::MAX as u64) as u32
            })
            .async_eviction_listener(move |key: Arc<String>, value: Arc<CachedNar>, cause| {
                let dir = listener_dir.clone();
                let nix = listener_nix.clone();
                let bloom = Arc::clone(&listener_bloom);
                let rebuild_tx = rebuild_tx.clone();
                Box::pin(async move {
                    // The replacing entry owns the same file names and has
                    // already retired this one.
                    if cause == RemovalCause::Replaced {
                        return;
                    }
                    if value.retire().await {
                        let files = EntryFiles::new(&dir, &value.store_name);
                        tracing::debug!(
                            "Evicting cached NAR {} (cause: {:?})",
                            files.nar.display(),
                            cause,
                        );
                        files.remove().await;
                    }
                    let in_store = match key.parse::<StoreHash>() {
                        Ok(hash) => nix.find_store_path(&hash).await.ok().flatten().is_some(),
                        Err(_) => false,
                    };
                    if !in_store {
                        bloom.record_deletion(&rebuild_tx);
                    }
                })
            });

        if config.max_size_bytes > 0 {
            builder = builder.max_capacity(config.max_size_bytes);
        }

        if config.time_to_idle_secs > 0 {
            builder = builder.time_to_idle(Duration::from_secs(config.time_to_idle_secs));
        }

        Ok(Self {
            cache: builder.build(),
            dir: config.dir.clone(),
            nix,
            bloom,
        })
    }

    /// Look up a cached entry by store hash.
    pub async fn get(&self, store_hash: &str) -> Option<Arc<CachedNar>> {
        self.cache.get(store_hash).await
    }

    /// Whether an entry for `store_hash` is cached.
    pub fn contains(&self, store_hash: &str) -> bool {
        self.cache.contains_key(store_hash)
    }

    /// The narinfo describing `cached`'s NAR, with its real FileHash and
    /// FileSize.
    ///
    /// Returns `None` if the entry has been evicted or replaced.
    pub async fn narinfo(&self, cached: &CachedNar) -> Result<Option<NarInfo>> {
        // The write lock is only taken to retire the entry, so a held write
        // lock means the files are going away and waiting is pointless.
        let Ok(live) = cached.live.try_read() else {
            return Ok(None);
        };
        if !*live {
            return Ok(None);
        }
        let files = EntryFiles::new(&self.dir, &cached.store_name);
        read_narinfo_file(&files.narinfo).await.map(Some)
    }

    /// Open `cached`'s NAR file for reading, with the narinfo describing it.
    ///
    /// Returns `None` if the entry has been evicted or replaced.
    pub async fn open(&self, cached: &CachedNar) -> Result<Option<(NarInfo, tokio::fs::File)>> {
        let Ok(live) = cached.live.try_read() else {
            return Ok(None);
        };
        if !*live {
            return Ok(None);
        }
        let files = EntryFiles::new(&self.dir, &cached.store_name);
        let narinfo = read_narinfo_file(&files.narinfo).await?;
        let file = tokio::fs::File::open(&files.nar)
            .await
            .with_context(|| format!("Failed to open cached NAR: {}", files.nar.display()))?;
        Ok(Some((narinfo, file)))
    }

    /// Whether `cached` is signed or content-addressed.
    async fn is_serveable(&self, cached: &CachedNar) -> bool {
        match self.narinfo(cached).await {
            Ok(Some(narinfo)) => {
                !narinfo.signatures.is_empty()
                    || narinfo.ca.as_deref().is_some_and(|ca| !ca.is_empty())
            }
            Ok(None) => false,
            Err(e) => {
                tracing::warn!("{:#}", e);
                false
            }
        }
    }

    /// Call `f` with the store hash of each cached entry that is signed or
    /// content-addressed.
    pub async fn serveable_hashes(&self, mut f: impl FnMut(&str)) {
        for (hash, cached) in self.cache.iter() {
            if self.is_serveable(&cached).await {
                f(&hash);
            }
        }
    }

    /// Return the entry for a path in the Nix store, compressing its NAR if
    /// no entry with the same NarHash is cached. Concurrent calls for one
    /// path share a single compression.
    pub async fn ensure(&self, path_info: &PathInfo) -> Result<Arc<CachedNar>> {
        self.put(&path_info.path, path_info.nar_hash, || {
            generate_cached_nar(&self.dir, path_info)
        })
        .await
    }

    /// Move the verified compressed NAR at `nar_tmp`, which `narinfo`
    /// describes, into the cache, unless an entry with its NarHash is
    /// already cached. `nar_tmp` must be in the cache directory.
    pub async fn insert_download(&self, nar_tmp: &Path, narinfo: NarInfo) -> Result<()> {
        let store_path = narinfo.store_path.clone();
        let store_name = store_path
            .strip_prefix("/nix/store/")
            .ok_or_else(|| anyhow::anyhow!("Invalid store path: {store_path}"))?;
        let nar_hash = narinfo.nar_hash;
        self.put(&store_path, nar_hash, || async move {
            let narinfo_tmp = self.dir.join(format!("{store_name}.narinfo.tmp"));
            tokio::fs::write(&narinfo_tmp, narinfo.to_string())
                .await
                .with_context(|| format!("Failed to write {}", narinfo_tmp.display()))?;
            Ok(GeneratedNar {
                store_name: store_name.to_string(),
                files: EntryFiles::new(&self.dir, store_name),
                nar_tmp: nar_tmp.to_path_buf(),
                narinfo_tmp,
                file_size: narinfo.file_size,
            })
        })
        .await
        .map(drop)
    }

    /// Return the entry for `store_path`, putting the files `generate`
    /// writes in place unless an entry with `nar_hash` is cached.
    async fn put<F, Fut>(
        &self,
        store_path: &str,
        nar_hash: NarHash,
        generate: F,
    ) -> Result<Arc<CachedNar>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<GeneratedNar>>,
    {
        let store_hash = StoreHash::from_store_path(store_path)?;
        let result = self
            .cache
            .entry(store_hash.to_string())
            .and_try_compute_with(|entry| async move {
                if let Some(entry) = &entry
                    && let Ok(Some(narinfo)) = self.narinfo(entry.value()).await
                    && narinfo.nar_hash == nar_hash
                {
                    return Ok(Op::Nop);
                }
                let generated = generate().await?;
                if let Some(entry) = entry {
                    // Readers of the stale entry must not open the files
                    // that are about to replace it.
                    entry.value().retire().await;
                }
                generated.commit().await.map(Op::Put)
            })
            .await?;
        let cached = match result {
            CompResult::Unchanged(entry) => entry.into_value(),
            CompResult::Inserted(entry) | CompResult::ReplacedWith(entry) => {
                let cached = entry.into_value();
                if self.is_serveable(&cached).await {
                    self.bloom.insert(store_hash.as_str());
                }
                cached
            }
            CompResult::StillNone(_) | CompResult::Removed(_) => {
                anyhow::bail!("NAR cache entry for {store_path} vanished")
            }
        };
        Ok(cached)
    }

    /// Replace the signatures of the cached entry for `path_info`'s path
    /// with `path_info`'s, if one is cached with the same NarHash.
    pub async fn refresh_signatures(&self, path_info: &PathInfo) -> Result<()> {
        let store_hash = StoreHash::from_store_path(&path_info.path)?;
        self.cache
            .entry(store_hash.to_string())
            .and_try_compute_with(|entry| async move {
                let Some(entry) = entry else {
                    return Ok::<_, anyhow::Error>(Op::Nop);
                };
                let cached = entry.value();
                let live = cached.live.read().await;
                if !*live {
                    return Ok(Op::Nop);
                }
                let files = EntryFiles::new(&self.dir, &cached.store_name);
                let mut narinfo = read_narinfo_file(&files.narinfo).await?;
                if narinfo.nar_hash != path_info.nar_hash
                    || narinfo.signatures == path_info.signatures
                {
                    return Ok(Op::Nop);
                }
                narinfo.signatures = path_info.signatures.clone();
                write_atomically(&files.narinfo, narinfo.to_string().as_bytes()).await?;
                Ok(Op::Nop)
            })
            .await
            .map(drop)
    }

    /// Re-populate the cache from the files in its directory.
    ///
    /// A NAR without a matching narinfo is kept only if its path is still
    /// in the Nix store with the same NarHash, in which case its narinfo is
    /// rebuilt from the store; otherwise it is deleted. Returns the number
    /// of entries recovered.
    pub async fn recover(&self) -> Result<usize> {
        let mut count = 0;
        let mut read_dir = tokio::fs::read_dir(&self.dir).await?;
        while let Some(entry) = read_dir.next_entry().await? {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let path = entry.path();
            if name.ends_with(".tmp") {
                tracing::info!("Deleting leftover temp file: {}", path.display());
                // The listing may still report a temp file that recovery
                // itself wrote and has since renamed into place.
                if let Err(e) = tokio::fs::remove_file(&path).await
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!("Failed to delete temp file {}: {}", path.display(), e);
                }
                continue;
            }
            if let Some(store_name) = name.strip_suffix(".narinfo") {
                let files = EntryFiles::new(&self.dir, store_name);
                if !tokio::fs::try_exists(&files.nar).await? {
                    tracing::info!("Deleting narinfo without NAR: {}", path.display());
                    files.remove().await;
                }
                continue;
            }
            let Some(store_name) = name.strip_suffix(".nar.zst") else {
                continue;
            };
            let Ok(store_hash) = StoreHash::from_store_path(&format!("/nix/store/{store_name}"))
            else {
                continue;
            };

            let files = EntryFiles::new(&self.dir, store_name);
            let file_size = match read_narinfo(&files, store_name).await {
                Some(narinfo) => narinfo.file_size,
                None => match self
                    .narinfo_from_store(&files, &store_hash, store_name)
                    .await
                {
                    Ok(Some(narinfo)) => narinfo.file_size,
                    Ok(None) => {
                        tracing::info!(
                            "Deleting cached NAR with no narinfo or store path: {}",
                            files.nar.display()
                        );
                        files.remove().await;
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Failed to recover cached NAR {}: {:#}",
                            files.nar.display(),
                            e
                        );
                        continue;
                    }
                },
            };

            self.cache
                .insert(
                    store_hash.to_string(),
                    CachedNar::new(store_name, file_size),
                )
                .await;
            count += 1;
        }

        tracing::info!("Recovered {} cached NARs from disk", count);
        Ok(count)
    }

    /// Build and persist the narinfo of a cached NAR from the Nix store,
    /// if the store holds its path with the NAR's NarHash.
    async fn narinfo_from_store(
        &self,
        files: &EntryFiles,
        store_hash: &StoreHash,
        store_name: &str,
    ) -> Result<Option<NarInfo>> {
        let Some(path_info) = self.nix.find_path_info(store_hash).await? else {
            return Ok(None);
        };
        if path_info.path.strip_prefix("/nix/store/") != Some(store_name) {
            return Ok(None);
        }
        let (file_hash, file_size) = hash_reader(tokio::fs::File::open(&files.nar).await?).await?;
        let decoder = ZstdDecoder::new(BufReader::new(tokio::fs::File::open(&files.nar).await?));
        let Ok((nar_hash, nar_size)) = hash_reader(decoder).await else {
            return Ok(None);
        };
        if nar_hash != path_info.nar_hash || nar_size != path_info.nar_size {
            return Ok(None);
        }
        let mut narinfo = narinfo_from_path_info(&path_info);
        narinfo.file_hash = file_hash;
        narinfo.file_size = file_size;
        write_atomically(&files.narinfo, narinfo.to_string().as_bytes()).await?;
        Ok(Some(narinfo))
    }
}

async fn read_narinfo_file(path: &Path) -> Result<NarInfo> {
    tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("Failed to read {}", path.display()))?
        .parse()
        .with_context(|| format!("Failed to parse {}", path.display()))
}

/// Read an entry's narinfo, if it exists, parses, and matches its NAR file.
async fn read_narinfo(files: &EntryFiles, store_name: &str) -> Option<NarInfo> {
    let narinfo = read_narinfo_file(&files.narinfo).await.ok()?;
    let nar_size = tokio::fs::metadata(&files.nar).await.ok()?.len();
    (narinfo.store_path.strip_prefix("/nix/store/") == Some(store_name)
        && narinfo.file_size == nar_size)
        .then_some(narinfo)
}

/// A compressed NAR and its narinfo written to temp files, not yet in place.
struct GeneratedNar {
    store_name: String,
    files: EntryFiles,
    nar_tmp: PathBuf,
    narinfo_tmp: PathBuf,
    file_size: u64,
}

impl GeneratedNar {
    /// Move the files into place.
    async fn commit(self) -> Result<Arc<CachedNar>> {
        // Removing the old narinfo first means any narinfo on disk always
        // describes the NAR beside it; a crash before the final rename
        // leaves a NAR without one, which recovery rebuilds or deletes.
        if let Err(e) = tokio::fs::remove_file(&self.files.narinfo).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e)
                .with_context(|| format!("Failed to remove {}", self.files.narinfo.display()));
        }
        rename(&self.nar_tmp, &self.files.nar).await?;
        rename(&self.narinfo_tmp, &self.files.narinfo).await?;

        tracing::info!(
            "Cached NAR {} ({} bytes compressed)",
            self.files.nar.display(),
            self.file_size,
        );
        Ok(CachedNar::new(&self.store_name, self.file_size))
    }
}

/// Compress the NAR of a store path and build its narinfo, writing both to
/// temp files in `cache_dir`.
async fn generate_cached_nar(cache_dir: &Path, path_info: &PathInfo) -> Result<GeneratedNar> {
    let store_name = path_info
        .path
        .strip_prefix("/nix/store/")
        .ok_or_else(|| anyhow::anyhow!("Invalid store path: {}", path_info.path))?;

    let files = EntryFiles::new(cache_dir, store_name);
    let nar_tmp = cache_dir.join(format!("{store_name}.nar.zst.tmp"));
    let narinfo_tmp = cache_dir.join(format!("{store_name}.narinfo.tmp"));

    let mut child = Command::new("nix-store")
        .arg("--dump")
        .arg(&path_info.path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Failed to spawn nix-store --dump for {}", path_info.path))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("Failed to capture stdout"))?;

    let mut encoder = ZstdEncoder::new(BufReader::new(stdout));

    let mut file = tokio::fs::File::create(&nar_tmp)
        .await
        .with_context(|| format!("Failed to create temp NAR file: {}", nar_tmp.display()))?;

    let mut hasher = Sha256::new();
    let mut file_size: u64 = 0;
    let mut buf = vec![0u8; 8192];

    loop {
        let n = encoder.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).await?;
        file_size += n as u64;
    }
    file.flush().await?;
    drop(file);

    let status = child.wait().await?;
    if !status.success() {
        tokio::fs::remove_file(&nar_tmp).await.ok();
        return Err(anyhow::anyhow!(
            "nix-store --dump failed for {}",
            path_info.path
        ));
    }

    let mut narinfo = narinfo_from_path_info(path_info);
    narinfo.file_hash = NarHash::from_bytes(hasher.finalize().into());
    narinfo.file_size = file_size;
    tokio::fs::write(&narinfo_tmp, narinfo.to_string())
        .await
        .with_context(|| format!("Failed to write {}", narinfo_tmp.display()))?;

    Ok(GeneratedNar {
        store_name: store_name.to_string(),
        files,
        nar_tmp,
        narinfo_tmp,
        file_size,
    })
}

async fn rename(from: &Path, to: &Path) -> Result<()> {
    tokio::fs::rename(from, to)
        .await
        .with_context(|| format!("Failed to rename {} -> {}", from.display(), to.display()))
}

/// Replace `path` with `contents` via a temp file and rename.
async fn write_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    tokio::fs::write(&tmp, contents)
        .await
        .with_context(|| format!("Failed to write {}", tmp.display()))?;
    rename(&tmp, path).await
}

/// SHA-256 and length of everything `reader` yields.
async fn hash_reader(mut reader: impl AsyncRead + Unpin) -> Result<(NarHash, u64)> {
    let mut hasher = Sha256::new();
    let mut size = 0;
    let mut buf = vec![0u8; 8192];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((NarHash::from_bytes(hasher.finalize().into()), size))
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub const SIG: &str = "cache.nixos.org-1:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+Pw==";

    /// Store metadata for `/nix/store/{store_name}` whose NAR is `nar`.
    pub fn path_info(store_name: &str, nar: &[u8], signed: bool) -> PathInfo {
        PathInfo {
            path: format!("/nix/store/{store_name}"),
            nar_hash: NarHash::from_bytes(Sha256::digest(nar).into()),
            nar_size: nar.len() as u64,
            references: Vec::new(),
            deriver: None,
            signatures: if signed {
                vec![SIG.parse().unwrap()]
            } else {
                Vec::new()
            },
            ca: None,
        }
    }

    pub async fn compress(nar: &[u8]) -> Vec<u8> {
        let mut compressed = Vec::new();
        ZstdEncoder::new(nar)
            .read_to_end(&mut compressed)
            .await
            .unwrap();
        compressed
    }

    /// Write the compressed NAR of `path_info` to `dir`, with its narinfo
    /// beside it if `with_narinfo`. Returns the narinfo.
    pub async fn write_entry(
        dir: &Path,
        path_info: &PathInfo,
        nar: &[u8],
        with_narinfo: bool,
    ) -> NarInfo {
        let store_name = path_info.path.strip_prefix("/nix/store/").unwrap();
        let files = EntryFiles::new(dir, store_name);
        let compressed = compress(nar).await;
        tokio::fs::write(&files.nar, &compressed).await.unwrap();
        let mut narinfo = narinfo_from_path_info(path_info);
        narinfo.file_hash = NarHash::from_bytes(Sha256::digest(&compressed).into());
        narinfo.file_size = compressed.len() as u64;
        if with_narinfo {
            tokio::fs::write(&files.narinfo, narinfo.to_string())
                .await
                .unwrap();
        }
        narinfo
    }

    /// The narinfo of the live cached entry for `hash`.
    pub async fn cached_narinfo(cache: &NarCache, hash: &str) -> NarInfo {
        let cached = cache.get(hash).await.unwrap();
        cache.narinfo(&cached).await.unwrap().unwrap()
    }

    pub async fn serveable_hashes(cache: &NarCache) -> Vec<String> {
        let mut hashes = Vec::new();
        cache
            .serveable_hashes(|hash| hashes.push(hash.to_string()))
            .await;
        hashes
    }

    /// A cache over `dir` whose store holds `paths`, and its bloom.
    pub async fn nar_cache(dir: &Path, paths: &[PathInfo]) -> (NarCache, Arc<LocalBloom>) {
        let bloom = Arc::new(LocalBloom::new(0.01, 0.1));
        let config = CacheConfig {
            dir: dir.to_path_buf(),
            ..Default::default()
        };
        let cache = NarCache::new(
            &config,
            Nix::in_memory(paths).await.unwrap(),
            Arc::clone(&bloom),
            mpsc::channel(1).0,
        )
        .await
        .unwrap();
        (cache, bloom)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    const STORE_NAME: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-test";
    const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NAR: &[u8] = b"a NAR, as far as the cache can tell";

    fn files(dir: &Path) -> EntryFiles {
        EntryFiles::new(dir, STORE_NAME)
    }

    #[tokio::test]
    async fn test_recovers_entry_from_narinfo_without_store() {
        let dir = tempfile::tempdir().unwrap();
        let info = path_info(STORE_NAME, NAR, true);
        let narinfo = write_entry(dir.path(), &info, NAR, true).await;

        let (cache, _bloom) = nar_cache(dir.path(), &[]).await;
        assert_eq!(cache.recover().await.unwrap(), 1);
        let cached = cache.get(HASH).await.unwrap();
        let (opened, file) = cache.open(&cached).await.unwrap().unwrap();
        assert_eq!(opened.to_string(), narinfo.to_string());
        assert_eq!(
            cache.narinfo(&cached).await.unwrap().unwrap().to_string(),
            narinfo.to_string()
        );
        let mut nar = Vec::new();
        ZstdDecoder::new(BufReader::new(file))
            .read_to_end(&mut nar)
            .await
            .unwrap();
        assert_eq!(nar, NAR);
    }

    #[tokio::test]
    async fn test_recovers_legacy_nar_from_store_and_writes_narinfo() {
        let dir = tempfile::tempdir().unwrap();
        let info = path_info(STORE_NAME, NAR, true);
        let narinfo = write_entry(dir.path(), &info, NAR, false).await;

        let (cache, _bloom) = nar_cache(dir.path(), std::slice::from_ref(&info)).await;
        assert_eq!(cache.recover().await.unwrap(), 1);
        assert_eq!(
            cached_narinfo(&cache, HASH).await.to_string(),
            narinfo.to_string()
        );
        let written = std::fs::read_to_string(files(dir.path()).narinfo).unwrap();
        assert_eq!(written, narinfo.to_string());

        // The written narinfo is enough once the path has left the store.
        let (cache, _bloom) = nar_cache(dir.path(), &[]).await;
        assert_eq!(cache.recover().await.unwrap(), 1);
        assert_eq!(
            cached_narinfo(&cache, HASH).await.to_string(),
            narinfo.to_string()
        );
    }

    #[tokio::test]
    async fn test_deletes_legacy_nar_not_in_store() {
        let dir = tempfile::tempdir().unwrap();
        write_entry(dir.path(), &path_info(STORE_NAME, NAR, true), NAR, false).await;

        let (cache, _bloom) = nar_cache(dir.path(), &[]).await;
        assert_eq!(cache.recover().await.unwrap(), 0);
        assert!(cache.get(HASH).await.is_none());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn test_deletes_legacy_nar_with_other_nar_hash_in_store() {
        let dir = tempfile::tempdir().unwrap();
        write_entry(dir.path(), &path_info(STORE_NAME, NAR, true), NAR, false).await;
        let store = path_info(STORE_NAME, b"another NAR", true);

        let (cache, _bloom) = nar_cache(dir.path(), &[store]).await;
        assert_eq!(cache.recover().await.unwrap(), 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn test_narinfo_not_matching_nar_is_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let info = path_info(STORE_NAME, NAR, true);
        write_entry(dir.path(), &info, NAR, true).await;
        // A crash may leave a NAR beside a narinfo that describes another.
        tokio::fs::write(files(dir.path()).nar, compress(b"newer NAR").await)
            .await
            .unwrap();

        let (cache, _bloom) = nar_cache(dir.path(), &[]).await;
        assert_eq!(cache.recover().await.unwrap(), 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn test_recover_deletes_temp_files_and_orphan_narinfo() {
        let dir = tempfile::tempdir().unwrap();
        let info = path_info(STORE_NAME, NAR, true);
        write_entry(dir.path(), &info, NAR, true).await;
        std::fs::remove_file(files(dir.path()).nar).unwrap();
        std::fs::write(dir.path().join(format!("{STORE_NAME}.nar.zst.tmp")), NAR).unwrap();
        std::fs::write(dir.path().join(format!("{STORE_NAME}.narinfo.tmp")), NAR).unwrap();

        let (cache, _bloom) = nar_cache(dir.path(), &[]).await;
        assert_eq!(cache.recover().await.unwrap(), 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn test_refresh_signatures_rewrites_narinfo() {
        let dir = tempfile::tempdir().unwrap();
        write_entry(dir.path(), &path_info(STORE_NAME, NAR, false), NAR, true).await;
        let signed = path_info(STORE_NAME, NAR, true);

        let (cache, _bloom) = nar_cache(dir.path(), &[]).await;
        cache.recover().await.unwrap();
        assert!(serveable_hashes(&cache).await.is_empty());
        cache.refresh_signatures(&signed).await.unwrap();

        let narinfo = cached_narinfo(&cache, HASH).await;
        assert_eq!(narinfo.signatures, signed.signatures);
        let written: NarInfo = std::fs::read_to_string(files(dir.path()).narinfo)
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(written.signatures, signed.signatures);
        assert_eq!(serveable_hashes(&cache).await, vec![HASH.to_string()]);
    }

    #[tokio::test]
    async fn test_refresh_signatures_ignores_other_nar_hash() {
        let dir = tempfile::tempdir().unwrap();
        write_entry(dir.path(), &path_info(STORE_NAME, NAR, false), NAR, true).await;

        let (cache, _bloom) = nar_cache(dir.path(), &[]).await;
        cache.recover().await.unwrap();
        cache
            .refresh_signatures(&path_info(STORE_NAME, b"another NAR", true))
            .await
            .unwrap();
        assert!(cached_narinfo(&cache, HASH).await.signatures.is_empty());
    }

    /// Evicting an entry counts as a bloom deletion only once its path has
    /// also left the Nix store, and deletes both of its files.
    #[tokio::test]
    async fn test_eviction_counts_deletion_only_outside_store() {
        const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-other";
        let dir = tempfile::tempdir().unwrap();
        let in_store = path_info(OTHER, NAR, true);
        write_entry(dir.path(), &path_info(STORE_NAME, NAR, true), NAR, true).await;
        write_entry(dir.path(), &in_store, NAR, true).await;

        let (cache, bloom) = nar_cache(dir.path(), &[in_store]).await;
        assert_eq!(cache.recover().await.unwrap(), 2);

        cache.cache.invalidate(&OTHER[..32]).await;
        cache.cache.run_pending_tasks().await;
        assert_eq!(bloom.deletion_count(), 0);

        cache.cache.invalidate(HASH).await;
        cache.cache.run_pending_tasks().await;
        assert_eq!(bloom.deletion_count(), 1);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
