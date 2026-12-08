use super::*;
use crate::{
    auth::{TestToken, TokenStore},
    metrics::Metrics,
    rate_limit::{RateLimitConfig, RateLimiter},
    schemas::SchemaRegistry,
};
use tokio::fs;

async fn setup(root: &std::path::Path) -> (AppState, TokenContext, Vec<u8>) {
    let storage = StoragePaths::new(root.to_owned());
    storage.prepare().await.unwrap();
    let root_lock = std::sync::Arc::new(storage.lock_exclusive().unwrap());
    let storage = storage.with_root_lock(root_lock);
    let token = TokenStore::for_tests(vec![TestToken {
        id: "test".into(),
        secret_hash: include_str!("../../tests/fixtures/legacy-token.phc")
            .trim()
            .into(),
        project: "tests".into(),
        source_prefix: "tests/".into(),
    }])
    .authenticate("secret-token")
    .unwrap();
    let metadata = CrashMetadata::new(
        detritus_protocol::SourceId {
            project: "tests".into(),
            platform: "linux".into(),
            version: "1".into(),
            install_id: Uuid::nil(),
        },
        chrono::Utc::now(),
        detritus_protocol::CrashKind::Minidump,
        detritus_protocol::BuildInfo {
            git_sha: "abc".into(),
            profile: "test".into(),
            target_triple: "test".into(),
        },
        json!({}),
    );
    (
        AppState {
            writers: crate::logs::LogWriterPool::new(storage.clone()),
            storage,
            max_dump_bytes: 100,
            rate_limiter: RateLimiter::new(RateLimitConfig {
                crashes_burst: 100,
                ..Default::default()
            }),
            metrics: Metrics::new().unwrap(),
            schema_registry: SchemaRegistry::empty(),
            maintenance: std::sync::Arc::default(),
        },
        token,
        serde_json::to_vec(&metadata).unwrap(),
    )
}

fn body(parts: &[(Option<&str>, &[u8])]) -> Body {
    let mut bytes = Vec::new();
    for (name, value) in parts {
        bytes.extend_from_slice(b"--test\r\nContent-Disposition: form-data");
        if let Some(name) = name {
            bytes.extend_from_slice(format!("; name=\"{name}\"").as_bytes());
        }
        bytes.extend_from_slice(b"\r\n\r\n");
        bytes.extend_from_slice(value);
        bytes.extend_from_slice(b"\r\n");
    }
    bytes.extend_from_slice(b"--test--\r\n");
    Body::from(bytes)
}

fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        "multipart/form-data; boundary=test".parse().unwrap(),
    );
    headers
}

#[cfg(unix)]
#[tokio::test]
async fn upload_rejects_replaced_staging_and_index_directories() {
    let source = SourceKey::new("tests".into(), Uuid::nil().to_string()).unwrap();
    for level in 0..=2 {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (state, token, metadata) = setup(dir.path()).await;
        let index_dir = state.storage.source_indexes_dir(&source);
        let path = match level {
            0 => state.storage.tmp_dir(),
            1 => index_dir.parent().unwrap().to_owned(),
            _ => index_dir,
        };
        fs::create_dir_all(&path).await.unwrap();
        fs::remove_dir(&path).await.unwrap();
        fs::symlink(outside.path(), &path).await.unwrap();

        let result = crashes_inner(
            &state,
            &token,
            headers(),
            body(&[(Some("metadata"), &metadata), (Some("dump"), b"dump")]),
        )
        .await;
        let error = result.unwrap_err();
        assert!(error.to_string().contains(&path.display().to_string()));
        assert_eq!(
            error.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn upload_rejects_directory_or_dangling_symlink_at_blob_path() {
    let dir = tempfile::tempdir().unwrap();
    let (state, token, metadata) = setup(dir.path()).await;
    let dump = b"dump";
    let blob = state.storage.blob_path(&hex::encode(Sha256::digest(dump)));
    fs::create_dir_all(&blob).await.unwrap();

    for dangling_symlink in [false, true] {
        if dangling_symlink {
            fs::remove_dir(&blob).await.unwrap();
            fs::symlink(dir.path().join("missing"), &blob)
                .await
                .unwrap();
        }
        let result = crashes_inner(
            &state,
            &token,
            headers(),
            body(&[(Some("metadata"), &metadata), (Some("dump"), dump)]),
        )
        .await;
        assert_eq!(
            result.unwrap_err().into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        for path in [state.storage.tmp_dir(), state.storage.indexes_dir()] {
            assert!(
                fs::read_dir(path)
                    .await
                    .unwrap()
                    .next_entry()
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }
}

#[tokio::test]
async fn staged_crash_can_finish_after_a_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let (state, token, metadata) = setup(dir.path()).await;
    let guard = state.maintenance.lock().await;
    let upload = crashes_inner(
        &state,
        &token,
        headers(),
        body(&[
            (Some("metadata"), &metadata),
            (Some("dump"), b"dump"),
            (Some("attach:context"), b"context"),
        ]),
    );
    tokio::pin!(upload);
    tokio::select! {
        result = &mut upload => panic!("published while the maintenance lock was held: {result:?}"),
        result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let mut staging = fs::read_dir(state.storage.tmp_dir()).await.unwrap();
                if let Some(upload_dir) = staging.next_entry().await.unwrap() {
                    let mut parts = fs::read_dir(upload_dir.path()).await.unwrap();
                    if parts.next_entry().await.unwrap().is_some()
                        && parts.next_entry().await.unwrap().is_some()
                    {
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        }) => result.expect("upload did not stage its dump and attachment"),
    }

    let dump_path = state
        .storage
        .blob_path(&hex::encode(Sha256::digest(b"dump")));
    let attachment_path = state
        .storage
        .blob_path(&hex::encode(Sha256::digest(b"context")));
    assert!(!dump_path.exists() && !attachment_path.exists());
    let stats = crate::run_janitor_cycle(&state.storage, crate::RetentionConfig::default())
        .await
        .unwrap();
    assert_eq!(stats.blobs_deleted, 0);
    drop(guard);
    assert_eq!(upload.await.unwrap().0, StatusCode::CREATED);
    let stats = crate::run_janitor_cycle(&state.storage, crate::RetentionConfig::default())
        .await
        .unwrap();
    assert_eq!(stats.blobs_deleted, 0);
    assert_eq!(fs::read(dump_path).await.unwrap(), b"dump");
    assert_eq!(fs::read(attachment_path).await.unwrap(), b"context");
}

fn purge_request(state: &AppState, token: &TokenContext) -> impl Future<Output = Response> + use<> {
    crate::purge::purge_source(
        State(state.clone()),
        Extension(token.clone()),
        axum::http::Request::builder()
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"project": "tests", "install_id": Uuid::nil()}).to_string(),
            ))
            .unwrap(),
    )
}

#[tokio::test]
async fn staged_crash_cannot_publish_after_successful_purge() {
    assert_staged_crash_cannot_publish_after_purge(false).await;
}

#[tokio::test]
async fn failed_fence_sync_rejects_staged_and_fresh_crashes_without_discard_marker() {
    assert_staged_crash_cannot_publish_after_purge(true).await;
}

async fn assert_staged_crash_cannot_publish_after_purge(fail_sync: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (state, mut token, metadata) = setup(dir.path()).await;
    token.can_purge = true;
    let guard = state.maintenance.lock().await;
    if fail_sync {
        state.storage.fail_next_fence_sync();
    }
    let purge = purge_request(&state, &token);
    tokio::pin!(purge);
    // Queue purge first while the lock is held, then let the upload stage.
    assert!(futures_util::poll!(&mut purge).is_pending());
    let upload = crashes_inner(
        &state,
        &token,
        headers(),
        body(&[
            (Some("metadata"), &metadata),
            (Some("dump"), b"dump"),
            (Some("attach:context"), b"context"),
        ]),
    );
    tokio::pin!(upload);
    let tmp = state.storage.tmp_dir();
    tokio::select! {
        result = &mut upload => panic!("upload finished before purge: {result:?}"),
        result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(upload_dir) = fs::read_dir(&tmp).await.unwrap().next_entry().await.unwrap() {
                    let mut parts = fs::read_dir(upload_dir.path()).await.unwrap();
                    if parts.next_entry().await.unwrap().is_some()
                        && parts.next_entry().await.unwrap().is_some()
                    {
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        }) => result.expect("upload did not stage its dump"),
    }

    drop(guard);
    let expected = if fail_sync {
        assert_eq!(purge.await.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            fs::read_dir(dir.path().join("purged-sources"))
                .await
                .unwrap()
                .next_entry()
                .await
                .unwrap()
                .unwrap()
                .file_type()
                .await
                .unwrap()
                .is_dir()
        );
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        assert_eq!(purge.await.status(), StatusCode::OK);
        StatusCode::GONE
    };
    let response = upload.await.unwrap_err().into_response();
    assert_eq!(response.status(), expected);
    if fail_sync {
        assert!(!response.headers().contains_key(ERROR_HEADER_NAME));
        let fresh_upload = || {
            crashes_inner(
                &state,
                &token,
                headers(),
                body(&[(Some("metadata"), &metadata), (Some("dump"), b"dump")]),
            )
        };
        let pending = fresh_upload().await.unwrap_err().into_response();
        assert_eq!(pending.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!pending.headers().contains_key(ERROR_HEADER_NAME));
        assert!(
            !state
                .storage
                .blob_path(&hex::encode(Sha256::digest(b"dump")))
                .exists()
        );
        assert!(
            fs::read_dir(state.storage.indexes_dir())
                .await
                .unwrap()
                .next_entry()
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(purge_request(&state, &token).await.status(), StatusCode::OK);
        let committed = fresh_upload().await.unwrap_err().into_response();
        assert_eq!(committed.status(), StatusCode::GONE);
        assert_eq!(
            committed.headers()[ERROR_HEADER_NAME],
            SOURCE_PURGED_ERROR_MARKER
        );
    } else {
        assert_eq!(
            response.headers()[ERROR_HEADER_NAME],
            SOURCE_PURGED_ERROR_MARKER
        );
    }
    for path in [
        tmp,
        state.storage.indexes_dir(),
        dir.path().join("crashes/by-hash"),
    ] {
        assert!(
            fs::read_dir(path)
                .await
                .unwrap()
                .next_entry()
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn nested_source_entries_are_rejected_by_startup_purge_and_janitor() {
    for tree in ["logs", "crashes/by-source"] {
        for symlink in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let (state, mut token, _) = setup(dir.path()).await;
            token.can_purge = true;
            let source = dir
                .path()
                .join(tree)
                .join("tests")
                .join(Uuid::nil().to_string());
            fs::create_dir_all(&source).await.unwrap();
            let nested = source.join("nested");
            let target = if symlink {
                fs::symlink(outside.path(), &nested).await.unwrap();
                outside.path().to_owned()
            } else {
                fs::create_dir(&nested).await.unwrap();
                nested.clone()
            };
            let kept = target.join("kept.ndjson");
            fs::write(&kept, b"keep").await.unwrap();
            let sibling = source.join("sibling.ndjson");
            fs::write(&sibling, b"keep sibling").await.unwrap();

            let error = state.storage.verify_storage_layout().unwrap_err();
            assert!(error.to_string().contains(&nested.display().to_string()));
            let error = crate::run_janitor_cycle(
                &state.storage,
                crate::RetentionConfig {
                    logs_ttl_days: 0,
                    crashes_ttl_days: 0,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains(&nested.display().to_string()));
            assert_eq!(
                purge_request(&state, &token).await.status(),
                StatusCode::INTERNAL_SERVER_ERROR
            );
            assert_eq!(fs::read(&kept).await.unwrap(), b"keep");
            assert_eq!(fs::read(&sibling).await.unwrap(), b"keep sibling");
            assert_eq!(
                fs::symlink_metadata(&nested).await.unwrap().is_symlink(),
                symlink
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_blob_shard_is_rejected_before_publication() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let (state, token, metadata) = setup(dir.path()).await;
    let blob = state
        .storage
        .blob_path(&hex::encode(Sha256::digest(b"dump")));
    let shard = blob.parent().unwrap();
    fs::symlink(outside.path(), shard).await.unwrap();
    let error = state.storage.verify_storage_layout().unwrap_err();
    assert!(error.to_string().contains(&shard.display().to_string()));

    let response = crashes_inner(
        &state,
        &token,
        headers(),
        body(&[(Some("metadata"), &metadata), (Some("dump"), b"dump")]),
    )
    .await
    .unwrap_err()
    .into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!blob.exists());
    assert!(
        fs::read_dir(outside.path())
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        fs::read_dir(state.storage.indexes_dir())
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn malformed_parts_sizes_and_headers_return_structured_errors() {
    let dir = tempfile::tempdir().unwrap();
    let (state, token, metadata) = setup(dir.path()).await;
    let oversize_metadata = vec![b' '; 65537];
    let oversize_dump = vec![0; 101];
    for (parts, status) in [
        (vec![], StatusCode::BAD_REQUEST),
        (
            vec![(Some("dump"), b"dump".as_slice())],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![(Some("metadata"), b"bad".as_slice())],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![(Some("metadata"), metadata.as_slice())],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![
                (Some("metadata"), metadata.as_slice()),
                (Some("metadata"), metadata.as_slice()),
            ],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![
                (Some("metadata"), metadata.as_slice()),
                (Some("dump"), b"dump"),
                (Some("dump"), b"dump"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![
                (Some("metadata"), metadata.as_slice()),
                (Some("unknown"), b"dump"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![(Some("metadata"), metadata.as_slice()), (None, b"dump")],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![(Some("metadata"), oversize_metadata.as_slice())],
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            vec![
                (Some("metadata"), metadata.as_slice()),
                (Some("dump"), oversize_dump.as_slice()),
            ],
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            vec![
                (Some("metadata"), metadata.as_slice()),
                (Some("attach:context"), oversize_dump.as_slice()),
            ],
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let error = crashes_handler(
            State(state.clone()),
            Extension(token.clone()),
            headers(),
            body(&parts),
        )
        .await
        .unwrap_err();
        let response = error.into_response();
        assert_eq!(response.status(), status);
        let value: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(value["error"]["code"], status.as_u16());
        assert!(value["error"]["message"].is_string());
    }
    for header in [
        None,
        Some("text/plain".parse().unwrap()),
        Some(axum::http::HeaderValue::from_bytes(&[255]).unwrap()),
    ] {
        let mut headers = HeaderMap::new();
        if let Some(header) = header {
            headers.insert(axum::http::header::CONTENT_TYPE, header);
        }
        assert_eq!(
            crashes_inner(&state, &token, headers, Body::empty())
                .await
                .unwrap_err()
                .status_code(),
            StatusCode::BAD_REQUEST
        );
    }
    assert!(
        fs::read_dir(state.storage.tmp_dir())
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn tenant_protocol_path_and_rate_limits_are_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, token, bytes) = setup(dir.path()).await;
    let original: CrashMetadata = serde_json::from_slice(&bytes).unwrap();
    for (project, version, status) in [
        ("tests", 999, StatusCode::PRECONDITION_FAILED),
        ("other", PROTOCOL_VERSION, StatusCode::FORBIDDEN),
        ("../escape", PROTOCOL_VERSION, StatusCode::BAD_REQUEST),
    ] {
        let mut metadata = original.clone();
        metadata.source.project = project.into();
        metadata.schema_version = version;
        let bytes = serde_json::to_vec(&metadata).unwrap();
        assert_eq!(
            crashes_inner(
                &state,
                &token,
                headers(),
                body(&[(Some("metadata"), &bytes), (Some("dump"), b"dump")])
            )
            .await
            .unwrap_err()
            .status_code(),
            status
        );
    }
    state.rate_limiter = RateLimiter::new(RateLimitConfig {
        crashes_burst: 0,
        ..Default::default()
    });
    assert_eq!(
        crashes_inner(
            &state,
            &token,
            headers(),
            body(&[(Some("metadata"), &bytes), (Some("dump"), b"dump")])
        )
        .await
        .unwrap_err()
        .status_code(),
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn concurrent_blob_finalization_has_one_winner_and_cleans_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let storage = StoragePaths::new(dir.path().to_owned());
    storage.prepare().await.unwrap();
    let hash = hex::encode(Sha256::digest(b"same bytes"));
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..16 {
        let path = storage.tmp_dir().join(format!("{index}.tmp"));
        fs::write(&path, b"same bytes").await.unwrap();
        let storage = storage.clone();
        let hash = hash.clone();
        tasks.spawn(async move { finalize_blob(&storage, path, &hash).await });
    }
    let mut winners = 0;
    while let Some(result) = tasks.join_next().await {
        winners += usize::from(!result.unwrap().unwrap().1);
    }
    assert_eq!(winners, 1);
    assert_eq!(
        fs::read(storage.blob_path(&hash)).await.unwrap(),
        b"same bytes"
    );
    assert!(
        fs::read_dir(storage.tmp_dir())
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .is_none()
    );
    let blocked = dir.path().join("blocked");
    fs::write(&blocked, b"file").await.unwrap();
    let error = finalize_blob(
        &StoragePaths::new(blocked),
        dir.path().join("missing"),
        &hash,
    )
    .await
    .unwrap_err();
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
}
