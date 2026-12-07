#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use chrono::NaiveDate;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::fs;

const STORAGE_DIRS: [&str; 6] = [
    "logs",
    "crashes",
    "crashes/by-hash",
    "crashes/by-source",
    "purged-sources",
    "tmp",
];

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct SourceKey {
    pub(crate) project: String,
    pub(crate) source_id: String,
}

impl SourceKey {
    pub(crate) fn new(project: String, source_id: String) -> Result<Self, StorageError> {
        validate_component("project", &project)?;
        validate_component("source_id", &source_id)?;
        if let Ok(parsed) = uuid::Uuid::try_parse(&source_id)
            && source_id.as_bytes()
                != parsed
                    .hyphenated()
                    .encode_lower(&mut uuid::Uuid::encode_buffer())
                    .as_bytes()
        {
            return Err(StorageError::InvalidComponent {
                name: "source",
                value: source_id,
            });
        }
        Ok(Self { project, source_id })
    }

    pub(crate) fn canonical(&self) -> String {
        format!("{}/{}", self.project, self.source_id)
    }
}

#[derive(Debug)]
pub(crate) struct LockedTempDir {
    // Field order guarantees TempDir cleanup finishes before the flock drops.
    dir: tempfile::TempDir,
    _root_lock: Option<Arc<std::fs::File>>,
}

impl LockedTempDir {
    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }
}

#[doc(hidden)]
/// Hidden storage path helper used by integration tests.
#[derive(Debug, Clone)]
pub struct StoragePaths {
    data_dir: PathBuf,
    root_lock: Option<Arc<std::fs::File>>,
}

impl StoragePaths {
    /// Creates storage paths rooted at `data_dir`.
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            root_lock: None,
        }
    }

    pub(crate) fn with_root_lock(mut self, lock: Arc<std::fs::File>) -> Self {
        self.root_lock = Some(lock);
        self
    }

    pub(crate) async fn run_blocking<T, F>(&self, op: F) -> io::Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> io::Result<T> + Send + 'static,
    {
        // A running blocking task survives cancellation of its async caller.
        let lock = self.root_lock.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            op()
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(crate) async fn remove_file(&self, path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        self.run_blocking(move || std::fs::remove_file(path)).await
    }

    pub(crate) async fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        self.run_blocking(move || std::fs::remove_dir_all(path))
            .await
    }

    pub(crate) async fn sync_dir(&self, path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        self.run_blocking(move || sync_directory(&path)).await
    }

    pub(crate) async fn create_temp_dir_in(&self, parent: PathBuf) -> io::Result<LockedTempDir> {
        let lock = self.root_lock.clone();
        let dir = self
            .run_blocking(move || {
                std::fs::create_dir_all(&parent)?;
                let dir = tempfile::tempdir_in(parent)?;
                Ok(LockedTempDir {
                    dir,
                    _root_lock: lock,
                })
            })
            .await?;
        Ok(dir)
    }

    /// Returns the storage root directory.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub(crate) fn lock_exclusive(&self) -> io::Result<std::fs::File> {
        #[cfg(unix)]
        {
            let file = std::fs::File::open(&self.data_dir)?;
            rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
                .map_err(|errno| {
                    let error = io::Error::from(errno);
                    if error.kind() == io::ErrorKind::WouldBlock {
                        io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "storage data_dir is already locked by another detritusd instance",
                        )
                    } else {
                        error
                    }
                })?;
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "storage directory locking requires Unix",
            ))
        }
    }

    pub(crate) fn verify_case_sensitive(&self) -> io::Result<()> {
        let token = uuid::Uuid::new_v4();
        self.verify_case_sensitive_with_token(
            token
                .simple()
                .encode_lower(&mut uuid::Uuid::encode_buffer()),
        )
    }

    fn verify_case_sensitive_with_token(&self, token: &str) -> io::Result<()> {
        let root = std::fs::metadata(&self.data_dir)?;
        for dir in STORAGE_DIRS {
            check_storage_dir(&self.data_dir.join(dir), &root)?;
        }

        let name = format!(".case-probe-{token}-a");
        let alias = format!(".case-probe-{token}-A");
        let probe = |dir: &Path| {
            remove_stale_case_probes(dir)?;
            verify_case_sensitive_in(dir, &name, &alias)
        };
        probe(&self.data_dir)?;
        probe(&self.tmp_dir())?;
        probe(&self.purged_sources_dir())?;
        for dir in [self.data_dir.join("logs"), self.indexes_dir()] {
            probe(&dir)?;
            for project in std::fs::read_dir(dir)? {
                let project = project?;
                ensure_ascii_dir_name(&project.file_name(), "project")?;
                let path = project.path();
                check_storage_dir(&path, &root)?;
                probe(&path)?;
                for source in std::fs::read_dir(&path)? {
                    let source = source?;
                    ensure_ascii_dir_name(&source.file_name(), "source")?;
                    check_storage_dir(&source.path(), &root)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn contains_dir(&self, path: &Path) -> io::Result<bool> {
        // Trust the configured root, but never follow a symlink below it.
        let mut dir = self.data_dir.clone();
        for part in path
            .strip_prefix(&dir)
            .map_err(io::Error::other)?
            .components()
        {
            let Component::Normal(name) = part else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid storage path",
                ));
            };
            dir.push(name);
            match fs::symlink_metadata(&dir).await {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid storage directory",
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    /// Finds exact source directories and legacy spellings of the same UUID.
    pub(crate) async fn matching_source_dirs(&self, canonical: &Path) -> io::Result<Vec<PathBuf>> {
        let mut dirs = Vec::new();
        if self.contains_dir(canonical).await? {
            dirs.push(canonical.to_owned());
        }
        let name = canonical.file_name().and_then(|name| name.to_str());
        let Some(uuid) = name.and_then(|name| uuid::Uuid::try_parse(name).ok()) else {
            return Ok(dirs);
        };
        let project = canonical
            .parent()
            .expect("source directory includes its project");
        if !self.contains_dir(project).await? {
            return Ok(dirs);
        }
        let mut entries = fs::read_dir(project).await?;
        while let Some(entry) = entries.next_entry().await? {
            let filename = entry.file_name();
            if let Some(alias) = filename.to_str()
                && Some(alias) != name
                && uuid::Uuid::try_parse(alias) == Ok(uuid)
            {
                let path = entry.path();
                if self.contains_dir(&path).await? {
                    dirs.push(path);
                }
            }
        }
        Ok(dirs)
    }

    /// Creates the base storage directory tree.
    ///
    /// If `data_dir` does not exist yet, its parent directory must already exist
    /// and be readable so `prepare` can open it before creating `data_dir` and
    /// fsync it afterward.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] if creating or syncing any storage directory fails.
    pub async fn prepare(&self) -> Result<(), StorageError> {
        self.ensure_root_dir().await?;
        let storage = self.clone();
        self.run_blocking(move || storage.prepare_subdirs()).await?;
        Ok(())
    }

    pub(crate) async fn ensure_root_dir(&self) -> Result<(), StorageError> {
        let parent_path = existing_parent(&self.data_dir);
        let parent_dir = match parent_path {
            Some(parent) => match open_directory_for_sync(parent).await {
                Ok(dir) => Some(dir),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => None,
                Err(error) => return Err(error.into()),
            },
            None => None,
        };
        match fs::metadata(&self.data_dir).await {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "storage data_dir is not a directory",
                )
                .into());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if parent_path.is_some() && parent_dir.is_none() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "parent directory must be readable to create data_dir durably",
                    )
                    .into());
                }
                match fs::create_dir(&self.data_dir).await {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        if !fs::metadata(&self.data_dir).await?.is_dir() {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "storage data_dir is not a directory",
                            )
                            .into());
                        }
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
        if let Some(parent) = parent_dir {
            parent.sync_all().await?;
        }
        Ok(())
    }

    pub(crate) fn prepare_subdirs(&self) -> io::Result<()> {
        let root = std::fs::metadata(&self.data_dir)?;
        // Parents are created and checked before touching any child paths.
        for dir in STORAGE_DIRS {
            let path = self.data_dir.join(dir);
            match std::fs::create_dir(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            check_storage_dir(&path, &root)?;
        }
        for dir in STORAGE_DIRS.into_iter().rev() {
            std::fs::File::open(self.data_dir.join(dir))?.sync_all()?;
        }
        std::fs::File::open(&self.data_dir)?.sync_all()?;
        Ok(())
    }

    fn purged_sources_dir(&self) -> PathBuf {
        self.data_dir.join("purged-sources")
    }

    async fn ensure_fence_root_exists(&self) -> io::Result<()> {
        match fs::symlink_metadata(self.purged_sources_dir()).await {
            Ok(meta) if meta.is_dir() => Ok(()),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "purged-sources is not a directory",
            )),
            Err(error) => Err(error),
        }
    }

    fn source_fence_dir(&self, project: &str, source: &str) -> PathBuf {
        // Only the digest reaches the filesystem. Retention also looks up
        // legacy names that are no longer valid for new writes.
        let digest = Sha256::new()
            .chain_update(project.as_bytes())
            .chain_update(b"\0")
            .chain_update(source.as_bytes())
            .finalize();
        self.purged_sources_dir().join(hex::encode(digest))
    }

    pub(crate) async fn is_source_purged(&self, project: &str, source: &str) -> io::Result<bool> {
        self.ensure_fence_root_exists().await?;
        let dir = self.source_fence_dir(project, source);
        self.contains_dir(&dir).await
    }

    pub(crate) async fn mark_source_purged(&self, project: &str, source: &str) -> io::Result<()> {
        self.ensure_fence_root_exists().await?;
        let dir = self.source_fence_dir(project, source);
        let exists = self.contains_dir(&dir).await?;
        let root = self.purged_sources_dir();
        self.run_blocking(move || {
            if !exists {
                std::fs::create_dir(&dir)?;
            }
            // Sync both directories on retry: creation may have succeeded
            // before a previous sync failed.
            sync_directory(&dir)?;
            sync_directory(&root)
        })
        .await
    }

    pub(crate) fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }

    pub(crate) fn log_file(&self, source: &SourceKey, date: NaiveDate) -> PathBuf {
        self.source_logs_dir(source).join(format!("{date}.ndjson"))
    }

    pub(crate) fn source_logs_dir(&self, source: &SourceKey) -> PathBuf {
        self.data_dir
            .join("logs")
            .join(&source.project)
            .join(&source.source_id)
    }

    pub(crate) fn blob_path(&self, sha256: &str) -> PathBuf {
        // Callers generate or validate the 64-char lowercase hex digest.
        let prefix = &sha256[..2];
        self.data_dir
            .join("crashes")
            .join("by-hash")
            .join(prefix)
            .join(format!("{sha256}.bin"))
    }

    pub(crate) fn index_path(&self, source: &SourceKey, timestamp: &str, sha256: &str) -> PathBuf {
        self.source_indexes_dir(source)
            .join(format!("{timestamp}-{sha256}.json"))
    }

    pub(crate) fn source_indexes_dir(&self, source: &SourceKey) -> PathBuf {
        self.indexes_dir()
            .join(&source.project)
            .join(&source.source_id)
    }

    pub(crate) fn indexes_dir(&self) -> PathBuf {
        self.data_dir.join("crashes").join("by-source")
    }

    pub(crate) fn relative_to_data_dir<'a>(&self, path: &'a Path) -> &'a Path {
        path.strip_prefix(&self.data_dir).unwrap_or(path)
    }
}

fn existing_parent(path: &Path) -> Option<&Path> {
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() {
        Some(Path::new("."))
    } else {
        Some(parent)
    }
}

async fn open_directory_for_sync(path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        fs::File::open(path).await
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "durable directory sync requires Unix",
        ))
    }
}

pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "durable directory sync requires Unix",
        ))
    }
}

fn check_storage_dir(path: &Path, root: &std::fs::Metadata) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    #[cfg(unix)]
    let same_device = metadata.dev() == root.dev();
    #[cfg(not(unix))]
    let same_device = {
        let _ = root;
        false
    };
    if !metadata.is_dir() || !same_device {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "storage path must be a real directory on the data_dir filesystem: {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn ensure_ascii_dir_name(name: &std::ffi::OsStr, kind: &str) -> io::Result<()> {
    if name.to_str().is_some_and(str::is_ascii) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "non-ASCII {kind} directory in storage root; rename or remove it offline before starting"
            ),
        ))
    }
}

fn is_stale_case_probe_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|value| value.strip_prefix(".case-probe-"))
        .and_then(|value| value.strip_suffix("-a"))
        .is_some_and(|token| token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn remove_stale_case_probes(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if is_stale_case_probe_name(&entry.file_name()) && entry.file_type()?.is_file() {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

struct ProbeGuard<'a> {
    path: Option<&'a Path>,
}

impl Drop for ProbeGuard<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn verify_case_sensitive_in(dir: &Path, name: &str, alias: &str) -> io::Result<()> {
    let path = dir.join(name);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let mut guard = ProbeGuard { path: Some(&path) };
    let probe = std::fs::symlink_metadata(dir.join(alias));
    std::fs::remove_file(&path)?;
    guard.path = None;
    match probe {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "storage filesystem is not case-sensitive in {}",
                dir.display()
            ),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[doc(hidden)]
/// Hidden storage error type used by storage-layout test hooks.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StorageError {
    /// Storage path component was not a valid single ASCII name of at most 255 bytes.
    #[error("invalid storage path component `{name}`: `{value}`")]
    InvalidComponent { name: &'static str, value: String },
    /// Filesystem operation failed.
    #[error("storage I/O error: {0}")]
    Io(#[from] io::Error),
}

pub(crate) fn validate_component(name: &'static str, value: &str) -> Result<(), StorageError> {
    let invalid = value.len() > 255
        || !value.is_ascii()
        || value.contains(['/', '\\', '\0'])
        || !matches!(
            Path::new(value).components().next(),
            Some(Component::Normal(_))
        );
    if invalid {
        Err(StorageError::InvalidComponent {
            name,
            value: value.to_owned(),
        })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn source_key_accepts_ordinary_components() {
        let key = SourceKey::new("detritus".to_owned(), "install-42".to_owned())
            .expect("ordinary components are valid");
        assert_eq!(key.canonical(), "detritus/install-42");
    }

    #[test]
    fn source_key_requires_canonical_uuid_spelling() {
        let uuid = uuid::Uuid::parse_str("abcdef01-2345-6789-abcd-ef0123456789").unwrap();
        let canonical = uuid.to_string();
        assert_eq!(
            SourceKey::new("detritus".into(), canonical.clone())
                .unwrap()
                .source_id,
            canonical
        );
        for value in [
            canonical.to_uppercase(),
            uuid.simple().to_string(),
            uuid.braced().to_string(),
            uuid.urn().to_string(),
        ] {
            assert!(matches!(
                SourceKey::new("detritus".into(), value.clone()),
                Err(StorageError::InvalidComponent { name: "source", value: rejected }) if rejected == value
            ));
        }
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn source_key_rejects_empty_components() {
        assert!(matches!(
            SourceKey::new(String::new(), "ok".to_owned()),
            Err(StorageError::InvalidComponent {
                name: "project",
                ..
            })
        ));
        assert!(matches!(
            SourceKey::new("ok".to_owned(), String::new()),
            Err(StorageError::InvalidComponent {
                name: "source_id",
                ..
            })
        ));
    }

    #[test]
    fn source_key_rejects_non_ascii_components() {
        for value in ["café", "cafe\u{301}"] {
            assert!(matches!(
                SourceKey::new(value.into(), "install".into()),
                Err(StorageError::InvalidComponent {
                    name: "project",
                    ..
                })
            ));
            assert!(matches!(
                SourceKey::new("detritus".into(), value.into()),
                Err(StorageError::InvalidComponent {
                    name: "source_id",
                    ..
                })
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn in_flight_blocking_operation_keeps_root_locked_after_runtime_shutdown() {
        use std::{sync::mpsc, time::Duration};

        let root = tempfile::tempdir().unwrap();
        let contender = StoragePaths::new(root.path().to_owned());
        let lock = Arc::new(contender.lock_exclusive().unwrap());
        let storage = contender.clone().with_root_lock(lock.clone());
        drop(lock);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (started, wait_for_start) = tokio::sync::oneshot::channel();
        let (release, wait_for_release) = mpsc::channel();
        let task = runtime.spawn(async move {
            storage
                .run_blocking(move || {
                    started.send(()).unwrap();
                    wait_for_release
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                    Ok(())
                })
                .await
        });
        runtime.block_on(wait_for_start).unwrap();
        task.abort();
        assert!(runtime.block_on(task).unwrap_err().is_cancelled());
        runtime.shutdown_background();
        assert_eq!(
            contender.lock_exclusive().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        release.send(()).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match contender.lock_exclusive() {
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(std::time::Instant::now() < deadline, "root lock leaked");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("unexpected lock error: {error}"),
            }
        }
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn source_key_rejects_path_traversal_components() {
        // The component becomes a directory name in blob/log paths, so dot and
        // separator sequences must never be accepted.
        for bad in ["..", ".", "../etc", "a/b", "a\\b", "/abs", "p\\..\\q"] {
            assert!(
                matches!(
                    SourceKey::new(bad.to_owned(), "ok".to_owned()),
                    Err(StorageError::InvalidComponent {
                        name: "project",
                        ..
                    })
                ),
                "expected `{bad}` to be rejected as a path component"
            );
        }
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn validate_component_accepts_dotted_names_without_separators() {
        // A leading/embedded dot is fine; only `.`/`..`/separators are rejected.
        validate_component("project", "my.app").expect("dots inside a name are allowed");
        validate_component("project", ".hidden").expect("a leading dot is allowed");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn verify_case_sensitive_rejects_legacy_non_ascii_directories() {
        // U+212A (Kelvin sign) canonically decomposes to ASCII 'K' on APFS.
        let root = tempfile::tempdir().unwrap();
        let storage = StoragePaths::new(root.path().to_path_buf());
        storage.prepare().await.unwrap();
        let legacy_project = root.path().join("logs").join("\u{212a}");
        std::fs::create_dir(&legacy_project).unwrap();
        let error = storage
            .verify_case_sensitive()
            .expect_err("non-ASCII project dir must fail startup");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        std::fs::remove_dir(&legacy_project).unwrap();

        let legacy_source = root.path().join("logs").join("detritus").join("\u{212a}");
        std::fs::create_dir_all(&legacy_source).unwrap();
        let error = storage
            .verify_case_sensitive()
            .expect_err("non-ASCII source dir must fail startup");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        std::fs::remove_dir(&legacy_source).unwrap();

        // Stale regular probe files from a killed startup are cleaned up,
        // while arbitrary regular files under logs/ or a project still fail.
        let root_probe = root
            .path()
            .join("logs")
            .join(".case-probe-0123456789abcdef0123456789abcdef-a");
        let project_probe = root
            .path()
            .join("logs")
            .join("detritus")
            .join(".case-probe-fedcba9876543210fedcba9876543210-a");
        std::fs::write(&root_probe, b"").unwrap();
        std::fs::write(&project_probe, b"").unwrap();
        storage.verify_case_sensitive().unwrap();
        assert!(!root_probe.exists());
        assert!(!project_probe.exists());

        let rogue = root.path().join("logs").join("detritus").join("rogue-file");
        std::fs::write(&rogue, b"not a directory").unwrap();
        let error = storage
            .verify_case_sensitive()
            .expect_err("non-probe regular file must still fail startup");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn prepare_creates_single_level_root_and_rejects_missing_ancestors() {
        let root = tempfile::tempdir().expect("tempdir");
        let missing_ancestor = root.path().join("missing").join("detritus-data");
        let err = StoragePaths::new(missing_ancestor)
            .prepare()
            .await
            .expect_err("missing parent must fail");
        assert!(matches!(
            err,
            StorageError::Io(ref io_err) if io_err.kind() == io::ErrorKind::NotFound
        ));

        let data_dir = root.path().join("detritus-data");
        let storage = StoragePaths::new(data_dir.clone());
        storage.prepare().await.expect("prepare single-level root");
        // Simulate restart after an interrupted prepare: prepare() must stay idempotent.
        storage.prepare().await.expect("re-prepare existing root");
        assert!(
            !storage
                .is_source_purged("detritus", "install-1")
                .await
                .expect("unfenced")
        );
        storage
            .mark_source_purged("detritus", "install-1")
            .await
            .expect("fence source");
        assert!(
            storage
                .is_source_purged("detritus", "install-1")
                .await
                .expect("fenced")
        );
        let marker = data_dir
            .join("purged-sources")
            .join("ccd1d1c7c8bbde1c8b72268c912350d269378c15fcdbafc1112fc2551ec31e02");
        assert!(marker.is_dir());
        assert!(
            fs::read_dir(&marker)
                .await
                .expect("read marker dir")
                .next_entry()
                .await
                .expect("next entry")
                .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn fence_paths_distinguish_case() {
        let root = tempfile::tempdir().unwrap();
        let storage = StoragePaths::new(root.path().to_path_buf());
        storage.prepare().await.unwrap();
        let upper = storage.source_fence_dir("Detritus", "Install-A");
        let lower = storage.source_fence_dir("detritus", "install-a");
        assert_ne!(upper, lower);
        storage
            .mark_source_purged("Detritus", "Install-A")
            .await
            .unwrap();
        assert!(
            storage
                .is_source_purged("Detritus", "Install-A")
                .await
                .unwrap()
        );
        assert!(
            !storage
                .is_source_purged("detritus", "install-a")
                .await
                .unwrap()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn filesystem_probe_rejects_case_alias_and_cleans_up() {
        let root = tempfile::tempdir().unwrap();
        let storage = StoragePaths::new(root.path().to_path_buf());
        storage.prepare().await.unwrap();
        storage.verify_case_sensitive().unwrap();

        // Make the alternate lookup resolve on a filesystem that normally
        // distinguishes the spellings, without requiring a separate mount.
        let path = storage.tmp_dir().join("-A");
        fs::write(&path, b"alias target").await.unwrap();
        let error = verify_case_sensitive_in(&storage.tmp_dir(), "-a", "-A").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(!storage.tmp_dir().join("-a").exists());
        assert_eq!(fs::read(&path).await.unwrap(), b"alias target");
        fs::remove_file(path).await.unwrap();
        assert!(
            std::fs::read_dir(storage.tmp_dir())
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn filesystem_probes_cover_data_paths_and_existing_projects() {
        let root = tempfile::tempdir().unwrap();
        let storage = StoragePaths::new(root.path().to_path_buf());
        storage.prepare().await.unwrap();
        for relative in [
            "",
            "tmp",
            "purged-sources",
            "logs",
            "logs/project",
            "crashes/by-source",
            "crashes/by-source/project",
        ] {
            let dir = root.path().join(relative);
            fs::create_dir_all(&dir).await.unwrap();
            let alias = dir.join(".case-probe-test-A");
            fs::write(&alias, b"alias target").await.unwrap();
            let error = storage
                .verify_case_sensitive_with_token("test")
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{relative}");
            fs::remove_file(alias).await.unwrap();
        }
        storage.verify_case_sensitive().unwrap();
        for relative in ["logs", "crashes/by-source"] {
            let path = root.path().join(relative).join("invalid-project");
            std::os::unix::fs::symlink(root.path(), &path).unwrap();
            let error = storage.verify_case_sensitive().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            fs::remove_file(path).await.unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn prepare_and_fence_work_under_traverse_only_parent() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("tempdir");
        let parent = root.path().join("traverse-only");
        let data_dir = parent.join("data");
        std::fs::create_dir_all(&data_dir).expect("pre-provision data dir");
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o111))
            .expect("chmod 0111");

        let storage = StoragePaths::new(data_dir);
        let result = async {
            storage.prepare().await?;
            storage
                .mark_source_purged("detritus", "install-1")
                .await
                .map_err(StorageError::from)?;
            storage
                .is_source_purged("detritus", "install-1")
                .await
                .map_err(StorageError::from)
        }
        .await;

        let _ = std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755));
        assert!(result.expect("traverse-only parent must remain supported"));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn prepare_refuses_creating_root_under_unreadable_writable_parent() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("tempdir");
        let parent = root.path().join("write-only");
        let data_dir = parent.join("data");
        std::fs::create_dir(&parent).expect("create parent");
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o333))
            .expect("chmod 0333");

        // Skip only when running with CAP_DAC_OVERRIDE (e.g. root) where 0333 is readable.
        if fs::File::open(&parent).await.is_ok() {
            let _ = std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755));
            return;
        }

        let storage = StoragePaths::new(data_dir.clone());
        let first = storage.prepare().await;
        let second = storage.prepare().await;

        let _ = std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755));
        assert!(matches!(
            first,
            Err(StorageError::Io(ref err)) if err.kind() == io::ErrorKind::PermissionDenied
        ));
        assert!(matches!(
            second,
            Err(StorageError::Io(ref err)) if err.kind() == io::ErrorKind::PermissionDenied
        ));
        assert!(!data_dir.exists(), "failed prepare must leave root absent");
    }

    #[tokio::test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn missing_fence_root_fails_closed_on_lookup_and_mark() {
        let root = tempfile::tempdir().expect("tempdir");
        let storage = StoragePaths::new(root.path().to_path_buf());
        storage.prepare().await.expect("prepare");
        fs::remove_dir(root.path().join("purged-sources"))
            .await
            .expect("remove purged-sources");

        let lookup = storage
            .is_source_purged("detritus", "install-1")
            .await
            .expect_err("missing fence root must fail lookup");
        assert_eq!(lookup.kind(), io::ErrorKind::NotFound);

        let mark = storage
            .mark_source_purged("detritus", "install-1")
            .await
            .expect_err("missing fence root must fail mark");
        assert_eq!(mark.kind(), io::ErrorKind::NotFound);
    }
}
