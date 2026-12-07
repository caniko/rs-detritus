use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};
use tokio::{
    fs,
    sync::{Mutex, watch},
    task::JoinHandle,
};

use crate::{
    metrics::{JanitorMetricStats, Metrics},
    storage::StoragePaths,
};

/// Retention policy for logs, crash indexes, and unreferenced crash blobs.
#[derive(Debug, Clone, Copy)]
pub struct RetentionConfig {
    /// Number of days to keep NDJSON log files.
    pub logs_ttl_days: u64,
    /// Number of days to keep crash indexes.
    pub crashes_ttl_days: u64,
    /// Delay between background janitor cycles.
    pub janitor_interval: Duration,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            logs_ttl_days: 14,
            crashes_ttl_days: 90,
            janitor_interval: Duration::from_secs(60 * 60),
        }
    }
}

/// Files and bytes removed by one janitor cycle.
#[derive(Debug, Default, Serialize)]
pub struct JanitorStats {
    /// NDJSON log files removed.
    pub logs_deleted: u64,
    /// Crash index JSON files removed.
    pub indexes_deleted: u64,
    /// Unreferenced crash blobs removed.
    pub blobs_deleted: u64,
    /// Total bytes freed from removed files.
    pub bytes_freed: u64,
}

pub(crate) fn spawn_janitor(
    storage: StoragePaths,
    config: RetentionConfig,
    metrics: Metrics,
    maintenance: Arc<Mutex<()>>,
    shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(janitor_loop(
        storage,
        config,
        metrics,
        maintenance,
        shutdown_rx,
        SyncIndexDirectory,
    ))
}

async fn janitor_loop(
    storage: StoragePaths,
    config: RetentionConfig,
    metrics: Metrics,
    maintenance: Arc<Mutex<()>>,
    mut shutdown_rx: watch::Receiver<bool>,
    sync: impl DirectorySync,
) {
    let mut interval = tokio::time::interval(config.janitor_interval);
    while !*shutdown_rx.borrow() {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                continue;
            }
            _ = interval.tick() => {}
        }
        let started = Instant::now();
        let mut stats = JanitorStats::default();
        let result = {
            let _guard = maintenance.lock().await;
            sweep_once(&storage, config, &mut stats, &sync).await
        };
        let label = if result.is_ok() { "ok" } else { "error" };
        metrics.observe_janitor(label, started.elapsed(), &stats.as_metrics());
        match result {
            Ok(()) => tracing::info!(?stats, "retention janitor cycle complete"),
            // Already reported with its path while collecting references.
            Err(JanitorError::CorruptIndex { .. }) => {}
            Err(error) => {
                tracing::error!(%error, "retention janitor cycle failed");
            }
        }
    }
}

/// Runs one retention pass over the storage tree.
pub async fn run_janitor_cycle(
    storage: &StoragePaths,
    config: RetentionConfig,
) -> Result<JanitorStats, JanitorError> {
    let mut stats = JanitorStats::default();
    sweep_once(storage, config, &mut stats, &SyncIndexDirectory).await?;
    Ok(stats)
}

async fn sweep_once(
    storage: &StoragePaths,
    config: RetentionConfig,
    stats: &mut JanitorStats,
    sync: &impl DirectorySync,
) -> Result<(), JanitorError> {
    prune_logs(storage, config.logs_ttl_days, stats).await?;
    // Snapshot candidates before scanning indexes, never the other way around.
    let snapshot = collect_files(storage, &storage.data_dir().join("crashes/by-hash")).await?;
    let referenced =
        collect_index_references(storage, config.crashes_ttl_days, stats, sync).await?;
    sweep_blobs(storage, &snapshot, &referenced, stats).await
}

async fn prune_logs(
    storage: &StoragePaths,
    ttl_days: u64,
    stats: &mut JanitorStats,
) -> Result<(), JanitorError> {
    let root = storage.data_dir().join("logs");
    let files = collect_files(storage, &root).await?;
    for file in files {
        if file.extension().and_then(|ext| ext.to_str()) != Some("ndjson") {
            continue;
        }
        if is_older_than(&file, ttl_days).await? {
            let len = file_len(&file).await;
            storage.remove_file(&file).await?;
            stats.logs_deleted += 1;
            stats.bytes_freed += len;
        }
    }
    Ok(())
}

async fn collect_index_references(
    storage: &StoragePaths,
    ttl_days: u64,
    stats: &mut JanitorStats,
    sync: &impl DirectorySync,
) -> Result<HashSet<String>, JanitorError> {
    let root = storage.indexes_dir();
    // A previous cycle (or process) may have unlinked an index without
    // successfully syncing its directory. Make those absences durable too.
    let files = walk_files(storage, &root, &[], Some(sync)).await?;
    let mut unlinked_parents = HashSet::new();
    let mut referenced = HashSet::new();
    let mut corrupt = None;
    for file in files.into_iter().filter(|file| is_crash_index(file)) {
        if is_older_than(&file, ttl_days).await? {
            // A failed purge still needs its index hashes on retry.
            let mut parts = file
                .strip_prefix(&root)
                .map_err(|_| io::Error::other("index path escaped indexes root"))?
                .iter();
            let project = parts.next().and_then(std::ffi::OsStr::to_str);
            let source = parts.next().and_then(std::ffi::OsStr::to_str);
            let fenced = match (project, source, parts.next()) {
                (Some(project), Some(source), Some(_)) => {
                    let mut canonical = uuid::Uuid::encode_buffer();
                    let source = match uuid::Uuid::try_parse(source) {
                        Ok(uuid) => uuid.hyphenated().encode_lower(&mut canonical),
                        Err(_) => source,
                    };
                    storage.is_source_purged(project, source).await?
                }
                _ => false,
            };
            if !fenced {
                let len = file_len(&file).await;
                storage.remove_file(&file).await?;
                let mut parent = file;
                parent.pop();
                unlinked_parents.insert(parent);
                stats.indexes_deleted += 1;
                stats.bytes_freed += len;
                continue;
            }
        }
        match read_index_hashes(&file).await {
            Ok(hashes) => referenced.extend(hashes),
            Err(error @ JanitorError::CorruptIndex { .. }) => {
                tracing::error!(path = %file.display(), %error, "skipping blob sweep");
                corrupt.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
    }
    for dir in unlinked_parents {
        sync.sync(storage, &dir).await?;
    }
    corrupt.map_or(Ok(referenced), Err)
}

pub(crate) fn is_crash_index(file: &Path) -> bool {
    file.extension().and_then(|ext| ext.to_str()) == Some("json")
}

pub(crate) async fn read_index_hashes(
    file: &Path,
) -> Result<impl Iterator<Item = String> + use<>, JanitorError> {
    let bytes = fs::read(file).await?;
    let corrupt = |reason| JanitorError::CorruptIndex {
        path: file.to_path_buf(),
        reason,
    };
    let index: CrashIndexRef =
        serde_json::from_slice(&bytes).map_err(|error| corrupt(error.to_string()))?;
    // The purge also uses these digests to construct blob paths.
    if !std::iter::once(&index.dump)
        .chain(&index.attachments)
        .all(|blob| {
            blob.sha256.len() == 64
                && blob
                    .sha256
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    {
        return Err(corrupt("invalid SHA-256 digest".to_owned()));
    }
    Ok(std::iter::once(index.dump)
        .chain(index.attachments)
        .map(|blob| blob.sha256))
}

async fn sweep_blobs(
    storage: &StoragePaths,
    blob_snapshot: &[PathBuf],
    referenced: &HashSet<String>,
    stats: &mut JanitorStats,
) -> Result<(), JanitorError> {
    for blob in blob_snapshot {
        let Some(file_name) = blob.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(hash) = file_name.strip_suffix(".bin") else {
            continue;
        };
        if referenced.contains(hash) {
            continue;
        }
        let len = match fs::metadata(blob).await {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        match storage.remove_file(blob).await {
            Ok(()) => {
                stats.blobs_deleted += 1;
                stats.bytes_freed += len;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) async fn collect_files(storage: &StoragePaths, root: &Path) -> io::Result<Vec<PathBuf>> {
    walk_files(storage, root, &[], None::<&SyncIndexDirectory>).await
}

pub(crate) async fn collect_durable_index_files(
    storage: &StoragePaths,
    exclude: &[PathBuf],
) -> io::Result<Vec<PathBuf>> {
    // Purge must not reclaim a blob while a janitor unlink in another
    // source's directory could still roll back after a crash.
    walk_files(
        storage,
        &storage.indexes_dir(),
        exclude,
        Some(&SyncIndexDirectory),
    )
    .await
}

trait DirectorySync: Sync {
    fn sync(
        &self,
        storage: &StoragePaths,
        dir: &Path,
    ) -> impl Future<Output = io::Result<()>> + Send;
}

struct SyncIndexDirectory;

impl DirectorySync for SyncIndexDirectory {
    async fn sync(&self, storage: &StoragePaths, dir: &Path) -> io::Result<()> {
        storage.sync_dir(dir).await
    }
}

async fn walk_files(
    storage: &StoragePaths,
    root: &Path,
    exclude: &[PathBuf],
    sync: Option<&impl DirectorySync>,
) -> io::Result<Vec<PathBuf>> {
    if !storage.contains_dir(root).await? {
        return Ok(Vec::new());
    }
    let mut dirs = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        if let Some(sync) = sync {
            sync.sync(storage, &dir).await?;
        }
        let mut entries = fs::read_dir(&dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if exclude.contains(&path) {
                continue;
            }
            let ty = entry.file_type().await?;
            if ty.is_dir() {
                dirs.push(path);
            } else if ty.is_file() {
                files.push(path);
            } else if ty.is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected symlink in storage tree: {}", path.display()),
                ));
            }
        }
    }
    Ok(files)
}

async fn is_older_than(path: &Path, ttl_days: u64) -> Result<bool, JanitorError> {
    let modified = fs::metadata(path).await?.modified()?;
    if ttl_days == 0 {
        return Ok(true);
    }
    let cutoff = SystemTime::now() - Duration::from_secs(ttl_days * 24 * 60 * 60);
    Ok(modified <= cutoff)
}

async fn file_len(path: &Path) -> u64 {
    fs::metadata(path)
        .await
        .map_or(0, |metadata| metadata.len())
}

impl JanitorStats {
    fn as_metrics(&self) -> JanitorMetricStats {
        JanitorMetricStats {
            logs_deleted: self.logs_deleted,
            indexes_deleted: self.indexes_deleted,
            blobs_deleted: self.blobs_deleted,
            bytes_freed: self.bytes_freed,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CrashIndexRef {
    dump: CrashDumpRef,
    #[serde(default)]
    attachments: Vec<CrashDumpRef>,
}

#[derive(Debug, Deserialize)]
struct CrashDumpRef {
    sha256: String,
}

#[doc(hidden)]
/// Hidden error type returned by the retention test hook.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JanitorError {
    /// Filesystem operation failed during retention cleanup.
    #[error("janitor I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A surviving crash index could not be parsed safely.
    #[error("corrupt crash index {}: {reason}", path.display())]
    CorruptIndex {
        /// Path of the index.
        path: PathBuf,
        /// Why the index could not be used.
        reason: String,
    },
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct PauseIndexSync {
        parent: PathBuf,
        started: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    impl DirectorySync for Arc<PauseIndexSync> {
        async fn sync(&self, storage: &StoragePaths, dir: &Path) -> io::Result<()> {
            if dir == self.parent {
                self.started.notify_one();
                self.resume.notified().await;
            }
            storage.sync_dir(dir).await
        }
    }

    #[tokio::test]
    async fn shutdown_keeps_root_locked_until_in_progress_janitor_cycle_finishes() {
        for cancel in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let storage = StoragePaths::new(root.path().to_path_buf());
            storage.prepare().await.unwrap();
            let root_lock = Arc::new(storage.lock_exclusive().unwrap());
            let blob = storage.blob_path(&"ab".repeat(32));
            fs::create_dir_all(blob.parent().unwrap()).await.unwrap();
            fs::write(&blob, b"unreferenced").await.unwrap();
            let index_root = storage.indexes_dir();
            let pause = Arc::new(PauseIndexSync {
                parent: index_root,
                started: tokio::sync::Notify::new(),
                resume: tokio::sync::Notify::new(),
            });
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let janitor = tokio::spawn(janitor_loop(
                storage.clone().with_root_lock(root_lock.clone()),
                RetentionConfig::default(),
                Metrics::new().unwrap(),
                Arc::default(),
                shutdown_rx,
                pause.clone(),
            ));
            let deadline = Duration::from_secs(2);
            tokio::time::timeout(deadline, pause.started.notified())
                .await
                .unwrap();
            if !cancel {
                shutdown_tx.send(true).unwrap();
            }
            drop(shutdown_tx);
            drop(root_lock);
            assert_eq!(
                storage.lock_exclusive().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert!(blob.exists());

            pause.resume.notify_one();
            tokio::time::timeout(deadline, janitor)
                .await
                .unwrap()
                .unwrap();
            assert!(!blob.exists(), "in-progress sweep must finish on shutdown");
            storage.lock_exclusive().unwrap();
        }
    }

    struct FailAfterUnlink<'a> {
        parent: &'a Path,
        index: &'a Path,
    }

    impl DirectorySync for FailAfterUnlink<'_> {
        async fn sync(&self, storage: &StoragePaths, dir: &Path) -> io::Result<()> {
            if dir == self.parent && !fs::try_exists(self.index).await? {
                return Err(io::Error::other("index directory sync failed"));
            }
            storage.sync_dir(dir).await
        }
    }

    #[tokio::test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn expired_index_sync_failure_blocks_blob_sweep_until_retry() {
        let root = tempfile::tempdir().unwrap();
        let storage = StoragePaths::new(root.path().to_path_buf());
        storage.prepare().await.unwrap();
        let parent = storage.indexes_dir().join("detritus/install");
        let index = parent.join("crash.json");
        let hash = "ab".repeat(32);
        let blob = storage.blob_path(&hash);
        fs::create_dir_all(&parent).await.unwrap();
        fs::create_dir_all(blob.parent().unwrap()).await.unwrap();
        fs::write(
            &index,
            serde_json::json!({"dump": {"sha256": hash}}).to_string(),
        )
        .await
        .unwrap();
        fs::write(&blob, b"dump").await.unwrap();
        let config = RetentionConfig {
            crashes_ttl_days: 0,
            ..RetentionConfig::default()
        };
        let fail_after_unlink = FailAfterUnlink {
            parent: &parent,
            index: &index,
        };

        for _ in 0..2 {
            let result = sweep_once(
                &storage,
                config,
                &mut JanitorStats::default(),
                &fail_after_unlink,
            )
            .await;
            assert!(
                matches!(result, Err(JanitorError::Io(error)) if error.to_string() == "index directory sync failed")
            );
            assert!(!fs::try_exists(&index).await.unwrap());
            assert_eq!(fs::read(&blob).await.unwrap(), b"dump");
        }

        let stats = run_janitor_cycle(&storage, config).await.unwrap();
        assert_eq!(stats.blobs_deleted, 1);
        assert!(!fs::try_exists(&blob).await.unwrap());
    }
}
