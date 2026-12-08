#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    collections::HashSet,
    io,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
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
                name: "source_id",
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FenceState {
    None,
    Pending,
    Committed,
}

#[doc(hidden)]
/// Hidden storage path helper used by integration tests.
#[derive(Debug, Clone)]
pub struct StoragePaths {
    data_dir: PathBuf,
    root_lock: Option<Arc<std::fs::File>>,
    pending_fences: Arc<Mutex<HashSet<[u8; 32]>>>,
    #[cfg(test)]
    fail_next_fence_sync: Arc<std::sync::atomic::AtomicBool>,
}

impl StoragePaths {
    /// Creates storage paths rooted at `data_dir`.
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            root_lock: None,
            pending_fences: Arc::default(),
            #[cfg(test)]
            fail_next_fence_sync: Arc::default(),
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

    pub(crate) async fn remove_source_dir(
        &self,
        dir: &Path,
        files: Vec<PathBuf>,
        count: &mut u64,
        bytes: &mut u64,
    ) -> io::Result<()> {
        let dir = dir.to_owned();
        let (removed, freed, result) = self
            .run_blocking(move || {
                let mut removed = 0;
                let mut freed = 0;
                let result = (|| {
                    for file in files {
                        let len = std::fs::symlink_metadata(&file)?.len();
                        std::fs::remove_file(file)?;
                        removed += 1;
                        freed += len;
                    }
                    std::fs::remove_dir(dir)
                })();
                Ok((removed, freed, result))
            })
            .await?;
        *count += removed;
        *bytes += freed;
        result
    }

    pub(crate) async fn sync_dir(&self, path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        self.run_blocking(move || sync_directory(&path)).await
    }

    pub(crate) async fn create_temp_dir(&self) -> io::Result<LockedTempDir> {
        let storage = self.clone();
        self.run_blocking(move || {
            let parent = storage.tmp_dir();
            storage.ensure_safe_dir(&parent, &parent)?;
            Ok(LockedTempDir {
                dir: tempfile::tempdir_in(parent)?,
                _root_lock: storage.root_lock,
            })
        })
        .await
    }

    // Validate the prepared prefix before creating any source components.
    pub(crate) fn ensure_safe_dir(
        &self,
        prepared: &Path,
        dir: &Path,
    ) -> io::Result<std::fs::Metadata> {
        let root = std::fs::metadata(&self.data_dir)?;
        let mut path = self.data_dir.clone();
        for component in prepared
            .strip_prefix(&self.data_dir)
            .map_err(io::Error::other)?
        {
            path.push(component);
            check_storage_dir(&path, &root)?;
        }
        for component in dir.strip_prefix(prepared).map_err(io::Error::other)? {
            path.push(component);
            create_storage_dir(&path, &root)?;
        }
        Ok(root)
    }

    pub(crate) async fn require_dir(&self, path: &Path) -> io::Result<()> {
        if self.contains_dir(path).await? {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing storage directory: {}", path.display()),
            ))
        }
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

    pub(crate) fn verify_storage_layout(&self) -> io::Result<()> {
        let root = std::fs::metadata(&self.data_dir)?;
        for dir in STORAGE_DIRS {
            check_storage_dir(&self.data_dir.join(dir), &root)?;
        }
        for shard in std::fs::read_dir(self.data_dir.join("crashes/by-hash"))? {
            check_storage_dir(&shard?.path(), &root)?;
        }

        for dir in [self.data_dir.join("logs"), self.indexes_dir()] {
            for project in std::fs::read_dir(dir)? {
                let project = project?;
                ensure_lowercase_ascii_dir_name(&project.file_name(), "project", false)?;
                let path = project.path();
                check_storage_dir(&path, &root)?;
                for source in std::fs::read_dir(&path)? {
                    let source = source?;
                    ensure_lowercase_ascii_dir_name(&source.file_name(), "source", true)?;
                    for file in flat_files(&source.path(), &root)? {
                        file?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn flat_files(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        let data_dir = self.data_dir.clone();
        let dir = dir.to_owned();
        self.run_blocking(move || flat_files(&dir, &std::fs::metadata(data_dir)?)?.collect())
            .await
    }

    pub(crate) fn prepare_blob_shard(&self, shard: &Path) -> io::Result<()> {
        let root = std::fs::metadata(&self.data_dir)?;
        check_storage_dir(&self.data_dir.join("crashes"), &root)?;
        check_storage_dir(&self.data_dir.join("crashes/by-hash"), &root)?;
        match std::fs::create_dir(shard) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                check_storage_dir(shard, &root)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn validate_existing_blob(&self, path: &Path) -> io::Result<()> {
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.file_type().is_file()
            || !same_device(&metadata, &std::fs::metadata(&self.data_dir)?)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid blob: {}", path.display()),
            ));
        }
        Ok(())
    }

    pub(crate) async fn contains_dir(&self, path: &Path) -> io::Result<bool> {
        // Trust the configured root, but check every component below it.
        let root = fs::metadata(&self.data_dir).await?;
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
                Ok(meta) if meta.is_dir() && same_device(&meta, &root) => {}
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid storage directory: {}", dir.display()),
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
        let name = canonical.file_name().and_then(|name| name.to_str());
        let Some(uuid) = name.and_then(|name| uuid::Uuid::try_parse(name).ok()) else {
            return if self.contains_dir(canonical).await? {
                Ok(vec![canonical.to_owned()])
            } else {
                Ok(Vec::new())
            };
        };
        let project = canonical
            .parent()
            .expect("source directory includes its project");
        if !self.contains_dir(project).await? {
            return Ok(Vec::new());
        }
        // Enumerate `project` rather than probing `canonical` first so a legacy
        // uppercase UUID on case-insensitive APFS is returned once with its
        // exact on-disk path (matching `walk_files` exclusion and avoiding
        // double-counting).
        let mut dirs = Vec::new();
        let mut entries = fs::read_dir(project).await?;
        while let Some(entry) = entries.next_entry().await? {
            let filename = entry.file_name();
            if let Some(alias) = filename.to_str()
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
            if dir == "crashes/by-source"
                && matches!(
                    std::fs::symlink_metadata(&path),
                    Err(error) if error.kind() == io::ErrorKind::NotFound
                )
                && blob_tree_contains_entries(&self.data_dir.join("crashes/by-hash"), &root)?
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "missing crashes/by-source with non-empty crashes/by-hash",
                ));
            }
            create_storage_dir(&path, &root)?;
        }
        // Sync existing fence markers before fence_state can report them committed.
        for dir in STORAGE_DIRS.into_iter().rev() {
            std::fs::File::open(self.data_dir.join(dir))?.sync_all()?;
        }
        std::fs::File::open(&self.data_dir)?.sync_all()?;
        Ok(())
    }

    fn purged_sources_dir(&self) -> PathBuf {
        self.data_dir.join("purged-sources")
    }

    fn fence_digest(project: &str, source: &str) -> [u8; 32] {
        // Only the digest reaches the filesystem. Retention also looks up
        // legacy names that are no longer valid for new writes.
        Sha256::new()
            .chain_update(project.as_bytes())
            .chain_update(b"\0")
            .chain_update(source.as_bytes())
            .finalize()
            .into()
    }

    pub(crate) async fn fence_state(&self, project: &str, source: &str) -> io::Result<FenceState> {
        let storage = self.clone();
        let digest = Self::fence_digest(project, source);
        self.run_blocking(move || {
            let exists = storage.fence_marker_exists(&storage.purged_sources_dir(), &digest);
            // Read pending after probing the marker: another task may have
            // created it during the lookup but not yet made it durable.
            if storage
                .pending_fences
                .lock()
                .map_err(|_| poisoned_fences())?
                .contains(&digest)
            {
                Ok(FenceState::Pending)
            } else if exists? {
                Ok(FenceState::Committed)
            } else {
                Ok(FenceState::None)
            }
        })
        .await
    }

    fn fence_marker_exists(&self, root: &Path, digest: &[u8; 32]) -> io::Result<bool> {
        let device = std::fs::metadata(&self.data_dir)?;
        check_storage_dir(root, &device)?;
        match check_storage_dir(&root.join(hex::encode(digest)), &device) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    // Called with the maintenance lock held.
    pub(crate) async fn mark_source_purged(&self, project: &str, source: &str) -> io::Result<()> {
        let storage = self.clone();
        let digest = Self::fence_digest(project, source);
        self.run_blocking(move || {
            let root = storage.purged_sources_dir();
            let exists = storage.fence_marker_exists(&root, &digest)?;
            let mut pending = storage
                .pending_fences
                .lock()
                .map_err(|_| poisoned_fences())?;
            if exists && !pending.contains(&digest) {
                return Ok(());
            }
            pending.insert(digest);
            drop(pending);

            let dir = root.join(hex::encode(digest));
            if !exists {
                std::fs::create_dir(&dir)?;
            }
            sync_directory(&dir)?;
            #[cfg(test)]
            if storage
                .fail_next_fence_sync
                .swap(false, std::sync::atomic::Ordering::Relaxed)
            {
                return Err(io::Error::other("injected fence directory sync failure"));
            }
            sync_directory(&root)?;
            storage
                .pending_fences
                .lock()
                .map_err(|_| poisoned_fences())?
                .remove(&digest);
            Ok(())
        })
        .await
    }

    #[cfg(test)]
    pub(crate) fn fail_next_fence_sync(&self) {
        self.fail_next_fence_sync
            .store(true, std::sync::atomic::Ordering::Relaxed);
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

fn poisoned_fences() -> io::Error {
    io::Error::other("pending source fences lock poisoned")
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

fn blob_tree_contains_entries(path: &Path, root: &std::fs::Metadata) -> io::Result<bool> {
    for shard in std::fs::read_dir(path)? {
        let shard = shard?.path();
        if !std::fs::symlink_metadata(&shard)?.is_dir() {
            return Ok(true);
        }
        check_storage_dir(&shard, root)?;
        if std::fs::read_dir(shard)?.next().transpose()?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn create_storage_dir(path: &Path, root: &std::fs::Metadata) -> io::Result<()> {
    match std::fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_storage_dir(path, root)
}

pub(crate) fn check_storage_file(
    metadata: &std::fs::Metadata,
    root: &std::fs::Metadata,
    path: &Path,
) -> io::Result<()> {
    if metadata.is_file() && same_device(metadata, root) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "expected a regular file on the data_dir filesystem: {}",
                path.display()
            ),
        ))
    }
}

fn check_storage_dir(path: &Path, root: &std::fs::Metadata) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || !same_device(&metadata, root) {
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

fn same_device(metadata: &std::fs::Metadata, root: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        metadata.dev() == root.dev()
    }
    #[cfg(not(unix))]
    {
        let _ = (metadata, root);
        false
    }
}

fn flat_files<'a>(
    dir: &Path,
    root: &'a std::fs::Metadata,
) -> io::Result<impl Iterator<Item = io::Result<PathBuf>> + use<'a>> {
    check_storage_dir(dir, root)?;
    Ok(std::fs::read_dir(dir)?.map(move |entry| {
        let path = entry?.path();
        check_storage_file(&std::fs::symlink_metadata(&path)?, root, &path)?;
        Ok(path)
    }))
}

fn ensure_lowercase_ascii_dir_name(
    name: &std::ffi::OsStr,
    kind: &str,
    allow_legacy_uuid: bool,
) -> io::Result<()> {
    if let Some(value) = name.to_str()
        && value.is_ascii()
        && (!value.bytes().any(|byte| byte.is_ascii_uppercase())
            || (allow_legacy_uuid && uuid::Uuid::try_parse(value).is_ok()))
    {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "non-lowercase or non-ASCII {kind} directory in storage root; rename or remove it offline before starting"
            ),
        ))
    }
}

#[doc(hidden)]
/// Hidden storage error type used by storage-layout test hooks.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StorageError {
    /// Storage path component was not a valid single lowercase ASCII name of at most 255 bytes.
    #[error("invalid storage path component `{name}`: `{value}`")]
    InvalidComponent { name: &'static str, value: String },
    /// Filesystem operation failed.
    #[error("storage I/O error: {0}")]
    Io(#[from] io::Error),
}

pub(crate) fn validate_component(name: &'static str, value: &str) -> Result<(), StorageError> {
    let invalid = value.len() > 255
        || !value.is_ascii()
        || value.bytes().any(|byte| byte.is_ascii_uppercase())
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
    #[cfg_attr(coverage_nightly, coverage(off))]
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
                Err(StorageError::InvalidComponent { name: "source_id", value: rejected }) if rejected == value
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
    #[cfg_attr(coverage_nightly, coverage(off))]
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
    #[cfg_attr(coverage_nightly, coverage(off))]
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
    async fn verify_storage_layout_rejects_legacy_aliasing_and_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let storage = StoragePaths::new(root.path().to_path_buf());
        storage.prepare().await.unwrap();

        // U+212A (Kelvin sign) and uppercase names could alias lowercase ASCII on APFS.
        for bad_project in ["\u{212a}", "Detritus"] {
            let legacy_project = root.path().join("logs").join(bad_project);
            std::fs::create_dir(&legacy_project).unwrap();
            let error = storage
                .verify_storage_layout()
                .expect_err("non-lowercase or non-ASCII project dir must fail startup");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            std::fs::remove_dir(&legacy_project).unwrap();
        }

        for bad_source in ["\u{212a}", "Install-A"] {
            let legacy_source = root.path().join("logs").join("detritus").join(bad_source);
            std::fs::create_dir_all(&legacy_source).unwrap();
            let error = storage
                .verify_storage_layout()
                .expect_err("non-lowercase or non-ASCII non-UUID source dir must fail startup");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            std::fs::remove_dir(&legacy_source).unwrap();
        }

        // Legacy uppercase UUID source directories remain loadable so canonical purges can delete them.
        let legacy_uuid = root
            .path()
            .join("logs")
            .join("detritus")
            .join("11111111-1111-1111-1111-11111111111A");
        std::fs::create_dir_all(&legacy_uuid).unwrap();
        storage.verify_storage_layout().unwrap();
        std::fs::remove_dir(&legacy_uuid).unwrap();

        let rogue = root.path().join("logs").join("detritus").join("rogue-file");
        std::fs::write(&rogue, b"not a directory").unwrap();
        let error = storage
            .verify_storage_layout()
            .expect_err("regular file under project must fail startup");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        std::fs::remove_file(&rogue).unwrap();

        for relative in ["logs", "crashes/by-source"] {
            let path = root.path().join(relative).join("invalid-project");
            std::os::unix::fs::symlink(root.path(), &path).unwrap();
            let error = storage.verify_storage_layout().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            fs::remove_file(path).await.unwrap();
        }
    }

    #[tokio::test]
    async fn prepare_refuses_to_recreate_missing_index_root_over_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StoragePaths::new(dir.path().to_owned());
        storage.prepare().await.unwrap();
        let blob = storage.blob_path(&"ab".repeat(32));
        fs::create_dir(blob.parent().unwrap()).await.unwrap();
        fs::write(&blob, b"dump").await.unwrap();
        let indexes = storage.indexes_dir();
        fs::remove_dir(&indexes).await.unwrap();

        let error = storage.prepare().await.unwrap_err();
        assert!(matches!(
            &error,
            StorageError::Io(error)
                if error.kind() == io::ErrorKind::InvalidData
                && error.to_string().contains("missing crashes/by-source")
        ));
        assert!(!indexes.exists());
        assert_eq!(fs::read(&blob).await.unwrap(), b"dump");

        fs::remove_file(&blob).await.unwrap();
        storage.prepare().await.unwrap();
        assert!(
            indexes.is_dir(),
            "empty shards do not require index recovery"
        );
    }

    #[tokio::test]
    async fn source_removal_reports_unlinks_before_a_later_failure() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StoragePaths::new(dir.path().to_owned());

        for fail_during_unlink in [true, false] {
            let file = dir.path().join("first");
            let unlisted = dir.path().join("unlisted");
            fs::write(&file, b"first").await.unwrap();
            fs::write(&unlisted, b"unlisted").await.unwrap();
            let mut files = vec![file.clone()];
            if fail_during_unlink {
                let directory = dir.path().join("not-a-file");
                fs::create_dir(&directory).await.unwrap();
                files.push(directory);
            }
            let (mut count, mut bytes) = (2, 10);
            let error = storage
                .remove_source_dir(dir.path(), files, &mut count, &mut bytes)
                .await
                .unwrap_err();
            if fail_during_unlink {
                assert!(matches!(
                    error.kind(),
                    io::ErrorKind::IsADirectory | io::ErrorKind::PermissionDenied
                ));
            } else {
                assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty);
            }
            assert_eq!((count, bytes), (3, 15));
            assert!(!file.exists());
            assert_eq!(fs::read(&unlisted).await.unwrap(), b"unlisted");
        }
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
        assert_eq!(
            storage
                .fence_state("detritus", "install-1")
                .await
                .expect("unfenced"),
            FenceState::None
        );
        storage
            .mark_source_purged("detritus", "install-1")
            .await
            .expect("fence source");
        assert_eq!(
            storage
                .fence_state("detritus", "install-1")
                .await
                .expect("fenced"),
            FenceState::Committed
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

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn source_key_rejects_uppercase_components() {
        for bad in ["Detritus", "A", "proj-Z"] {
            assert!(matches!(
                SourceKey::new(bad.into(), "install-a".into()),
                Err(StorageError::InvalidComponent {
                    name: "project",
                    ..
                })
            ));
            assert!(matches!(
                SourceKey::new("detritus".into(), bad.into()),
                Err(StorageError::InvalidComponent {
                    name: "source_id",
                    ..
                })
            ));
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
                .fence_state("detritus", "install-1")
                .await
                .map_err(StorageError::from)
        }
        .await;

        let _ = std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755));
        assert_eq!(
            result.expect("traverse-only parent must remain supported"),
            FenceState::Committed
        );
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
            .fence_state("detritus", "install-1")
            .await
            .expect_err("missing fence root must fail lookup");
        assert_eq!(lookup.kind(), io::ErrorKind::NotFound);

        let mark = storage
            .mark_source_purged("detritus", "install-1")
            .await
            .expect_err("missing fence root must fail mark");
        assert_eq!(mark.kind(), io::ErrorKind::NotFound);
    }

    #[tokio::test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn pending_fence_survives_inaccessible_marker_lookup() {
        let root = tempfile::tempdir().unwrap();
        let storage = StoragePaths::new(root.path().to_path_buf());
        storage.prepare().await.unwrap();
        storage.fail_next_fence_sync();
        storage
            .mark_source_purged("detritus", "install-1")
            .await
            .unwrap_err();
        fs::rename(storage.purged_sources_dir(), root.path().join("offline"))
            .await
            .unwrap();
        assert_eq!(
            storage.fence_state("detritus", "install-1").await.unwrap(),
            FenceState::Pending
        );
    }
}
