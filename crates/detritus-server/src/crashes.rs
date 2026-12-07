use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};

use axum::{
    Extension, Json,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use detritus_protocol::{CrashMetadata, PROTOCOL_VERSION};
use futures_util::TryStreamExt;
use multer::Field;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tracing::Instrument;
use uuid::Uuid;

use crate::{
    auth::TokenContext,
    schemas::{SchemaError, SchemaKind},
    server::AppState,
    storage::{FenceState, LockedTempDir, SourceKey, StorageError, StoragePaths, sync_directory},
};

const METADATA_MAX_BYTES: u64 = 64 * 1024;
const ERROR_HEADER_NAME: &str = "x-detritus-error";
const SOURCE_PURGED_ERROR_MARKER: &str = "source_purged";

#[cfg(test)]
mod tests;

#[derive(Debug, Serialize)]
pub(crate) struct CrashResponse {
    pub(crate) id: String,
    pub(crate) dedup: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct CrashIndex {
    metadata: CrashMetadata,
    dump: BlobPointer,
    attachments: Vec<AttachmentPointer>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BlobPointer {
    sha256: String,
    len: u64,
    path: String,
    dedup: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_encoding: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AttachmentPointer {
    key: String,
    content_type: String,
    sha256: String,
    len: u64,
    path: String,
    dedup: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_encoding: Option<String>,
}

pub(crate) async fn crashes_handler(
    State(state): State<AppState>,
    Extension(token): Extension<TokenContext>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<CrashResponse>), CrashError> {
    let started = std::time::Instant::now();
    let result = crashes_inner(&state, &token, headers, body).await;
    let status = result
        .as_ref()
        .map_or_else(CrashError::status_code, |(status, _)| *status);
    state
        .metrics
        .observe_request("crashes", status.as_str(), started.elapsed());
    result
}

async fn crashes_inner(
    state: &AppState,
    token: &TokenContext,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<CrashResponse>), CrashError> {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .ok_or_else(|| CrashError::BadRequest("missing content-type header".to_owned()))?
        .to_str()
        .map_err(|_| CrashError::BadRequest("content-type header is not UTF-8".to_owned()))?;
    let boundary = multer::parse_boundary(content_type)
        .map_err(|_| CrashError::BadRequest("missing multipart boundary".to_owned()))?;
    let stream = body.into_data_stream().map_err(io::Error::other);
    let mut multipart = multer::Multipart::new(stream, boundary);

    let metadata_field = multipart
        .next_field()
        .await?
        .ok_or(CrashError::MissingPart("metadata"))?;
    let metadata_name = metadata_field.name().map(str::to_owned);
    if metadata_name.as_deref() != Some("metadata") {
        return Err(CrashError::BadRequest(
            "first multipart part must be `metadata`".to_owned(),
        ));
    }
    let metadata = read_metadata(metadata_field).await?;
    if metadata.schema_version != PROTOCOL_VERSION {
        return Err(CrashError::ProtocolVersion {
            actual: metadata.schema_version,
            expected: PROTOCOL_VERSION,
        });
    }
    let source = SourceKey::new(
        metadata.source.project.clone(),
        metadata.source.install_id.to_string(),
    )?;
    if !token.permits(&source) {
        return Err(CrashError::PermissionDenied);
    }
    check_purge_fence(&state.storage, &source).await?;
    state
        .rate_limiter
        .check_crashes(token, &source)
        .await
        .map_err(|_| CrashError::RateLimited)?;

    // Validate the metadata JSON against any tenant-registered schema.
    // Tenants without a registered schema pass through unconditionally.
    let metadata_value =
        serde_json::to_value(&metadata).map_err(|e| CrashError::Internal(e.to_string()))?;
    if let Err(schema_err) = state.schema_registry.validate(
        &metadata.source.project,
        SchemaKind::CrashMetadata,
        &metadata_value,
    ) {
        state.metrics.observe_validation_failure("crashes");
        return Err(CrashError::from_schema_error(schema_err));
    }

    // Read the request into private staging before taking the maintenance lock
    // so slow uploads cannot block purges or retention sweeps.
    let tmp = state.storage.tmp_dir();
    let staging = state.storage.create_temp_dir_in(tmp).await?;
    let mut dump = None;
    let mut attachments = Vec::new();

    while let Some(field) = multipart.next_field().await? {
        let name = field
            .name()
            .ok_or_else(|| CrashError::BadRequest("multipart part is missing a name".to_owned()))?
            .to_owned();
        match name.as_str() {
            "metadata" => {
                return Err(CrashError::BadRequest(
                    "metadata part must appear exactly once".to_owned(),
                ));
            }
            "dump" => {
                if dump.is_some() {
                    return Err(CrashError::BadRequest(
                        "dump part must appear exactly once".to_owned(),
                    ));
                }
                dump = Some(
                    stage_blob(&state.storage, staging.path(), field, state.max_dump_bytes).await?,
                );
            }
            name if name.starts_with("attach:") => {
                let key = name
                    .strip_prefix("attach:")
                    .ok_or_else(|| CrashError::BadRequest("invalid attachment name".to_owned()))?
                    .to_owned();
                let content_type = field.content_type().map_or_else(
                    || "application/octet-stream".to_owned(),
                    ToString::to_string,
                );
                let blob =
                    stage_blob(&state.storage, staging.path(), field, state.max_dump_bytes).await?;
                attachments.push((key, content_type, blob));
            }
            _ => return Err(CrashError::BadRequest(format!("unexpected part `{name}`"))),
        }
    }

    let dump = dump.ok_or(CrashError::MissingPart("dump"))?;
    let guard = state.maintenance.clone().lock_owned().await;
    let storage = state.storage.clone();
    let dump = tokio::spawn(
        async move {
            // Publish blobs and their index within the same lock, including if
            // the client disconnects. A blob snapshot alone misses this race.
            let _guard = guard;
            check_purge_fence(&storage, &source).await?;
            let dump = dump.publish(&storage).await?;
            let mut pointers = Vec::with_capacity(attachments.len());
            for (key, content_type, blob) in attachments {
                let pointer = blob.publish(&storage).await?;
                pointers.push(AttachmentPointer {
                    key,
                    content_type,
                    sha256: pointer.sha256,
                    len: pointer.len,
                    path: pointer.path,
                    dedup: pointer.dedup,
                    content_encoding: pointer.content_encoding,
                });
            }
            write_index(&storage, staging, &source, metadata, &dump, pointers).await?;
            Ok::<_, CrashError>(dump)
        }
        .in_current_span(),
    )
    .await
    .map_err(|error| CrashError::Internal(error.to_string()))??;

    state.metrics.observe_bytes("crashes", dump.len);
    if dump.dedup {
        state.metrics.observe_dedup_hit();
    }
    Ok((
        StatusCode::CREATED,
        Json(CrashResponse {
            id: dump.sha256,
            dedup: dump.dedup,
        }),
    ))
}

async fn check_purge_fence(storage: &StoragePaths, source: &SourceKey) -> Result<(), CrashError> {
    match storage
        .fence_state(&source.project, &source.source_id)
        .await?
    {
        FenceState::None => Ok(()),
        FenceState::Pending => Err(CrashError::PurgeFencePending),
        FenceState::Committed => Err(CrashError::SourcePurged),
    }
}

async fn read_metadata(mut field: Field<'_>) -> Result<CrashMetadata, CrashError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = field.chunk().await? {
        let next_len = bytes.len() as u64 + chunk.len() as u64;
        if next_len > METADATA_MAX_BYTES {
            return Err(CrashError::PayloadTooLarge {
                max: METADATA_MAX_BYTES,
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

struct StagedBlob {
    tmp_path: PathBuf,
    sha256: String,
    len: u64,
    content_encoding: Option<String>,
}

impl StagedBlob {
    async fn publish(self, storage: &StoragePaths) -> Result<BlobPointer, CrashError> {
        let (path, dedup) = finalize_blob(storage, self.tmp_path, &self.sha256).await?;
        Ok(BlobPointer {
            sha256: self.sha256,
            len: self.len,
            path,
            dedup,
            content_encoding: self.content_encoding,
        })
    }
}

async fn stage_blob(
    storage: &StoragePaths,
    staging: &Path,
    mut field: Field<'_>,
    max_bytes: u64,
) -> Result<StagedBlob, CrashError> {
    // Capture Content-Encoding before consuming the field body.
    let content_encoding = field
        .headers()
        .get(axum::http::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let tmp_path = staging.join(format!("{}.tmp", Uuid::new_v4()));
    let path = tmp_path.clone();
    let mut file = storage
        .run_blocking(move || std::fs::File::create(path))
        .await?;
    let mut hasher = Sha256::new();
    let mut len = 0_u64;

    while let Some(chunk) = field.chunk().await? {
        len += chunk.len() as u64;
        if len > max_bytes {
            return Err(CrashError::PayloadTooLarge { max: max_bytes });
        }
        hasher.update(&chunk);
        file = storage
            .run_blocking(move || {
                file.write_all(&chunk)?;
                Ok(file)
            })
            .await?;
    }

    storage.run_blocking(move || file.sync_all()).await?;
    Ok(StagedBlob {
        tmp_path,
        sha256: hex::encode(hasher.finalize()),
        len,
        content_encoding,
    })
}

async fn finalize_blob(
    storage: &StoragePaths,
    temp_path: PathBuf,
    sha256: &str,
) -> Result<(String, bool), CrashError> {
    let dest = storage.blob_path(sha256);
    let path = dest.clone();
    let paths = storage.clone();
    let dedup = storage
        .run_blocking(move || {
            let parent = path
                .parent()
                .ok_or_else(|| io::Error::other("crash blob path missing parent"))?;
            paths.prepare_blob_shard(parent)?;

            let dedup = if path.try_exists()? {
                true
            } else {
                match std::fs::hard_link(&temp_path, &path) {
                    Ok(()) => false,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => true,
                    Err(error) => {
                        let _ = std::fs::remove_file(&temp_path);
                        return Err(error);
                    }
                }
            };
            std::fs::remove_file(&temp_path)?;

            // Sync the shard and its parent on dedup retries too: an earlier
            // attempt may have linked the blob without syncing it.
            sync_directory(parent)?;
            if let Some(by_hash) = parent.parent() {
                sync_directory(by_hash)?;
            }
            Ok(dedup)
        })
        .await?;
    let relative = storage
        .relative_to_data_dir(&dest)
        .to_string_lossy()
        .into_owned();
    Ok((relative, dedup))
}

async fn write_index(
    storage: &StoragePaths,
    staging: LockedTempDir,
    source: &SourceKey,
    metadata: CrashMetadata,
    dump: &BlobPointer,
    attachments: Vec<AttachmentPointer>,
) -> Result<(), CrashError> {
    let timestamp = metadata.timestamp.format("%Y%m%dT%H%M%S%.fZ").to_string();
    let path = storage.index_path(source, &timestamp, &dump.sha256);
    let index = CrashIndex {
        metadata,
        dump: BlobPointer {
            sha256: dump.sha256.clone(),
            len: dump.len,
            path: dump.path.clone(),
            dedup: dump.dedup,
            content_encoding: dump.content_encoding.clone(),
        },
        attachments,
    };
    let encoded = serde_json::to_vec_pretty(&index)?;
    let indexes_root = storage.indexes_dir();
    storage
        .run_blocking(move || {
            let staging = staging;
            let parent = path
                .parent()
                .ok_or_else(|| io::Error::other("crash index path missing parent"))?;
            std::fs::create_dir_all(parent)?;
            let tmp = staging.path().join("index.json");
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&encoded)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(tmp, &path)?;
            for dir in parent.ancestors() {
                sync_directory(dir)?;
                if dir == indexes_root {
                    break;
                }
            }
            Ok(())
        })
        .await?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CrashError {
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("missing multipart part `{0}`")]
    MissingPart(&'static str),
    #[error("protocol version {actual} does not match {expected}")]
    ProtocolVersion { actual: u32, expected: u32 },
    #[error("token is not permitted to write this source")]
    PermissionDenied,
    #[error("source has been purged")]
    SourcePurged,
    #[error("source purge fence is not yet durable")]
    PurgeFencePending,
    #[error("crash rate limit exceeded")]
    RateLimited,
    #[error("payload exceeds maximum size of {max} bytes")]
    PayloadTooLarge { max: u64 },
    /// Metadata failed schema validation; `errors` contains one message per
    /// violation.  Maps to HTTP 422 Unprocessable Entity.
    #[error("metadata schema validation failed: {}", errors.join("; "))]
    SchemaValidation { errors: Vec<String> },
    /// An unexpected internal error occurred (e.g. JSON serialisation of
    /// already-deserialised metadata failed).  Maps to HTTP 500.
    #[error("internal server error: {0}")]
    Internal(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Multipart(#[from] multer::Error),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl CrashError {
    fn from_schema_error(err: SchemaError) -> Self {
        match err {
            SchemaError::Validation { errors, .. } => Self::SchemaValidation { errors },
            other => Self::Internal(other.to_string()),
        }
    }
}

impl IntoResponse for CrashError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let purged = matches!(self, Self::SourcePurged);
        let body = Json(json!({
            "error": {
                "code": status.as_u16(),
                "message": self.to_string(),
            }
        }));
        if purged {
            (
                status,
                [(ERROR_HEADER_NAME, SOURCE_PURGED_ERROR_MARKER)],
                body,
            )
                .into_response()
        } else {
            (status, body).into_response()
        }
    }
}

impl CrashError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) | Self::MissingPart(_) | Self::Json(_) | Self::Multipart(_) => {
                StatusCode::BAD_REQUEST
            }
            Self::ProtocolVersion { .. } => StatusCode::PRECONDITION_FAILED,
            Self::PermissionDenied => StatusCode::FORBIDDEN,
            Self::SourcePurged => StatusCode::GONE,
            Self::PurgeFencePending => StatusCode::SERVICE_UNAVAILABLE,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::PayloadTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            Self::SchemaValidation { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Storage(StorageError::InvalidComponent { .. }) => StatusCode::BAD_REQUEST,
            Self::Storage(StorageError::Io(_)) | Self::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}
