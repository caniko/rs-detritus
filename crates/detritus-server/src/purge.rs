use std::{collections::HashSet, io, path::Path, time::Instant};

use axum::{
    Extension, Json,
    extract::{FromRequest, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use tokio::fs;
use tracing::Instrument;

use crate::{
    auth::{TokenContext, endpoint_label, error_response},
    janitor::{
        JanitorError, JanitorStats, collect_durable_index_files, is_crash_index, read_index_hashes,
    },
    metrics::Metrics,
    server::AppState,
    storage::{SourceKey, StoragePaths},
};

pub(crate) const PURGE_SOURCE_PATH: &str = "/v1/admin/purge-source";

#[derive(Deserialize)]
struct PurgeRequest {
    project: String,
    install_id: String,
}

pub(crate) async fn purge_source(
    State(state): State<AppState>,
    Extension(token): Extension<TokenContext>,
    request: Request,
) -> Response {
    let started = Instant::now();
    let mut stats = JanitorStats::default();
    if !token.can_purge {
        let status = StatusCode::FORBIDDEN;
        record_purge(&state.metrics, Some(&token), None, status, started, &stats);
        return error_response(status, "token is not permitted to purge");
    }
    let body = Json::<PurgeRequest>::from_request(request, &state)
        .await
        .ok()
        .map(|Json(body)| body);
    let target = body
        .as_ref()
        .map(|body| (body.project.as_str(), body.install_id.as_str()));
    let source = body
        .as_ref()
        .and_then(|body| SourceKey::new(body.project.clone(), body.install_id.clone()).ok());
    let source = match source {
        Some(source) if token.permits(&source) => source,
        denied => {
            let (status, message) = if denied.is_some() {
                (
                    StatusCode::FORBIDDEN,
                    "token is not permitted to purge this source",
                )
            } else {
                (StatusCode::BAD_REQUEST, "invalid purge request")
            };
            record_purge(
                &state.metrics,
                Some(&token),
                target,
                status,
                started,
                &stats,
            );
            return error_response(status, message);
        }
    };

    let guard = state.maintenance.clone().lock_owned().await;
    let (task_state, task_token, task_source) = (state.clone(), token.clone(), source.clone());
    // A disconnected caller must not release the lock while the old writer
    // is still draining or while deletion is incomplete.
    tokio::spawn(
        async move {
            let _guard = guard;
            let result = delete_source(&task_state, &task_token, &task_source, &mut stats).await;
            let status = match result {
                Ok(true) => StatusCode::OK,
                Ok(false) => StatusCode::FORBIDDEN,
                Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            if status != StatusCode::FORBIDDEN {
                task_state.rate_limiter.remove_source(&task_source).await;
            }
            record_purge(
                &task_state.metrics,
                Some(&task_token),
                Some((&task_source.project, &task_source.source_id)),
                status,
                started,
                &stats,
            );
            match result {
                Ok(true) => Json(stats).into_response(),
                Ok(false) => error_response(status, "token is not permitted to purge this source"),
                Err(error) => {
                    tracing::error!(%error, "source purge failed");
                    error_response(status, "source purge failed")
                }
            }
        }
        .in_current_span(),
    )
    .await
    .unwrap_or_else(|error| {
        tracing::error!(%error, "source purge task failed");
        let status = StatusCode::INTERNAL_SERVER_ERROR;
        record_purge(
            &state.metrics,
            Some(&token),
            Some((&source.project, &source.source_id)),
            status,
            started,
            &JanitorStats::default(),
        );
        error_response(status, "source purge failed")
    })
}

async fn delete_source(
    state: &AppState,
    token: &TokenContext,
    source: &SourceKey,
    stats: &mut JanitorStats,
) -> Result<bool, JanitorError> {
    let storage = &state.storage;
    let logs_root = storage.data_dir().join("logs");
    storage.require_dir(&logs_root).await?;
    storage.require_dir(&storage.indexes_dir()).await?;
    storage
        .require_dir(&storage.data_dir().join("crashes/by-hash"))
        .await?;
    let canonical_indexes = storage.source_indexes_dir(source);
    let canonical_logs = storage.source_logs_dir(source);
    let index_dirs = storage.matching_source_dirs(&canonical_indexes).await?;
    let log_dirs = storage.matching_source_dirs(&canonical_logs).await?;
    if index_dirs.iter().chain(&log_dirs).any(|dir| {
        !dir.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| token.allows_source(&source.project, name))
    }) {
        return Ok(false);
    }
    storage
        .mark_source_purged(&source.project, &source.source_id)
        .await?;
    state.writers.close_source(source).await;
    state.metrics.remove_writer_queue_depth(&source.canonical());
    let mut candidates = HashSet::new();
    let mut indexes = Vec::new();
    for dir in &index_dirs {
        let files = storage.flat_files(dir).await?;
        for index in files.iter().filter(|file| is_crash_index(file)) {
            candidates.extend(read_index_hashes(index).await?);
        }
        indexes.push(files);
    }
    if !candidates.is_empty() {
        let survivors = collect_durable_index_files(storage, &index_dirs).await?;
        for index in survivors.iter().filter(|file| is_crash_index(file)) {
            for hash in read_index_hashes(index).await? {
                candidates.remove(&hash);
            }
        }
    }
    // The writer may have created the canonical directory while draining.
    // Probe it after removing the discovered paths so a case-insensitive
    // alias is not counted twice.
    storage.require_dir(&logs_root).await?;
    let missing_canonical = !log_dirs.contains(&canonical_logs);
    for (dir, check_exists) in log_dirs
        .iter()
        .map(|dir| (dir, false))
        .chain(missing_canonical.then_some((&canonical_logs, true)))
    {
        if check_exists && !storage.contains_dir(dir).await? {
            continue;
        }
        let logs = storage.flat_files(dir).await?;
        storage
            .remove_source_dir(dir, logs, &mut stats.logs_deleted, &mut stats.bytes_freed)
            .await?;
    }
    sync_source_parent(storage, &canonical_logs).await?;

    // Keep the indexes until the blob unlinks are durable. A retry needs
    // their hashes even if some of the blobs have already been removed.
    let mut shards = HashSet::new();
    for hash in candidates {
        let path = storage.blob_path(&hash);
        let shard = path.parent().expect("blob path includes its shard");
        if !storage.contains_dir(shard).await? {
            continue;
        }
        let len = match fs::symlink_metadata(&path).await {
            Ok(meta) if meta.is_file() => meta.len(),
            Ok(_) => {
                return Err(io::Error::other(format!("invalid blob: {}", path.display())).into());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        match storage.remove_file(&path).await {
            Ok(()) => {
                stats.blobs_deleted += 1;
                stats.bytes_freed += len;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        shards.insert(shard.to_path_buf());
    }
    for shard in shards {
        storage.sync_dir(&shard).await?;
    }
    for (dir, files) in index_dirs.iter().zip(indexes) {
        storage
            .remove_source_dir(
                dir,
                files,
                &mut stats.indexes_deleted,
                &mut stats.bytes_freed,
            )
            .await?;
    }
    sync_source_parent(storage, &canonical_indexes).await?;
    Ok(true)
}

async fn sync_source_parent(storage: &StoragePaths, path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .expect("source directory includes its project");
    if storage.contains_dir(parent).await? {
        storage.sync_dir(parent).await?;
    }
    Ok(())
}

pub(crate) fn record_purge(
    metrics: &Metrics,
    token: Option<&TokenContext>,
    target: Option<(&str, &str)>,
    status: StatusCode,
    started: Instant,
    stats: &JanitorStats,
) {
    let result = if status.is_success() { "ok" } else { "error" };
    let (project, source_id) = target.unwrap_or_default();
    tracing::info!(
        target: "detritus::audit",
        event = "purge_source",
        token_id = token.map_or("", |token| token.id.as_str()),
        project,
        source_id,
        logs_deleted = stats.logs_deleted,
        indexes_deleted = stats.indexes_deleted,
        blobs_deleted = stats.blobs_deleted,
        bytes_freed = stats.bytes_freed,
        result,
    );
    // Use configured projects, not unbounded request values, as metric labels.
    metrics.observe_purge(
        token.map_or("unknown", |token| token.project.as_str()),
        result,
    );
    metrics.observe_request(
        endpoint_label(PURGE_SOURCE_PATH),
        status.as_str(),
        started.elapsed(),
    );
}
