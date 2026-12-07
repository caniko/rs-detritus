use std::{
    io,
    path::{Component, Path, PathBuf},
};

use chrono::NaiveDate;
use serde::Serialize;
use tokio::fs;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct SourceKey {
    pub(crate) project: String,
    pub(crate) source_id: String,
}

impl SourceKey {
    pub(crate) fn new(project: String, source_id: String) -> Result<Self, StorageError> {
        validate_component("project", &project)?;
        validate_component("source_id", &source_id)?;
        Ok(Self { project, source_id })
    }

    pub(crate) fn canonical(&self) -> String {
        format!("{}/{}", self.project, self.source_id)
    }
}

#[doc(hidden)]
/// Hidden storage path helper used by integration tests.
#[derive(Debug, Clone)]
pub struct StoragePaths {
    data_dir: PathBuf,
}

impl StoragePaths {
    /// Creates storage paths rooted at `data_dir`.
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    /// Returns the storage root directory.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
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
        fs::create_dir_all(self.data_dir.join("logs")).await?;
        fs::create_dir_all(self.data_dir.join("crashes").join("by-hash")).await?;
        fs::create_dir_all(self.data_dir.join("crashes").join("by-source")).await?;
        fs::create_dir_all(self.tmp_dir()).await?;
        fs::create_dir_all(self.purged_sources_dir()).await?;
        sync_directory(&self.data_dir.join("crashes").join("by-hash")).await?;
        sync_directory(&self.indexes_dir()).await?;
        sync_directory(&self.data_dir.join("crashes")).await?;
        sync_directory(&self.purged_sources_dir()).await?;
        sync_directory(&self.data_dir).await?;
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

    fn source_fence_dir(&self, project: &str, source: &str) -> io::Result<PathBuf> {
        validate_component("project", project).map_err(io::Error::other)?;
        validate_component("source", source).map_err(io::Error::other)?;
        Ok(self.purged_sources_dir().join(project).join(source))
    }

    pub(crate) async fn is_source_purged(&self, project: &str, source: &str) -> io::Result<bool> {
        self.ensure_fence_root_exists().await?;
        let dir = self.source_fence_dir(project, source)?;
        self.contains_dir(&dir).await
    }

    pub(crate) async fn mark_source_purged(&self, project: &str, source: &str) -> io::Result<()> {
        self.ensure_fence_root_exists().await?;
        let dir = self.source_fence_dir(project, source)?;
        if !self.contains_dir(&dir).await? {
            fs::create_dir_all(&dir).await?;
        }
        // Sync the marker and every ancestor through `purged-sources`, even on retry:
        // a prior attempt may have created them before syncing.
        let fence_root = self.purged_sources_dir();
        for path in dir.ancestors() {
            sync_directory(path).await?;
            if path == fence_root {
                break;
            }
        }
        Ok(())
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

pub(crate) async fn sync_directory(path: &Path) -> io::Result<()> {
    open_directory_for_sync(path).await?.sync_all().await
}

#[doc(hidden)]
/// Hidden storage error type used by storage-layout test hooks.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StorageError {
    /// Storage path component was not a valid single name of at most 255 bytes.
    #[error("invalid storage path component `{name}`: `{value}`")]
    InvalidComponent { name: &'static str, value: String },
    /// Filesystem operation failed.
    #[error("storage I/O error: {0}")]
    Io(#[from] io::Error),
}

pub(crate) fn validate_component(name: &'static str, value: &str) -> Result<(), StorageError> {
    let invalid = value.len() > 255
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
            .join("detritus")
            .join("install-1");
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
