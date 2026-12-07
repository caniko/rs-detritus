//! Source purge HTTP and storage contract.

use std::{path::Path, time::Duration};

use detritus_protocol::{
    GRPC_VERSION_KEY, PROTOCOL_VERSION,
    otlp::{
        common::{AnyValue, KeyValue, any_value},
        logs::{ExportLogsServiceRequest, LogRecord, LogsServiceClient, ResourceLogs, ScopeLogs},
        resource::Resource,
    },
};
use detritus_server::{
    RateLimitConfig, RetentionConfig, SchemaRegistry, ServerConfig, TokenStore, serve_with_shutdown,
};
use reqwest::{Response, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::{fs, net::TcpListener, sync::oneshot, task::JoinHandle};

const PROJECT: &str = "detritus";
const A: &str = "install-a";
const B: &str = "install-b";
const BEARER: &str = "secret-token";
const CRASH_SOURCE: &str = "11111111-1111-1111-1111-111111111111";

#[tokio::test]
async fn purge_requires_bearer_capability_and_source_scope() {
    let ingest = TestServer::start(false, "detritus/").await;
    let ingest_log = ingest
        .root
        .path()
        .join(format!("logs/{PROJECT}/{A}/kept.ndjson"));
    write(&ingest_log, b"kept\n").await;
    assert_eq!(
        ingest.purge(PROJECT, A, Some(BEARER)).await.status(),
        StatusCode::FORBIDDEN
    );
    let admin = TestServer::start(true, "detritus/install-").await;
    let admin_log = admin
        .root
        .path()
        .join(format!("logs/{PROJECT}/{A}/kept.ndjson"));
    let outside_log = admin
        .root
        .path()
        .join(format!("logs/{PROJECT}/outside-prefix/kept.ndjson"));
    write(&admin_log, b"kept\n").await;
    write(&outside_log, b"kept\n").await;
    for token in [None, Some("wrong-token")] {
        assert_eq!(
            admin.purge(PROJECT, A, token).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    for (project, source) in [("foreign", A), (PROJECT, "outside-prefix")] {
        assert_eq!(
            admin.purge(project, source, Some(BEARER)).await.status(),
            StatusCode::FORBIDDEN
        );
    }
    let too_long = format!("install-{}", "é".repeat(124));
    for bad in ["..", ".", "/", "\\", "", too_long.as_str()] {
        for (project, source) in [(PROJECT, bad), (bad, A)] {
            assert_eq!(
                admin.purge(project, source, Some(BEARER)).await.status(),
                StatusCode::BAD_REQUEST
            );
        }
    }
    for body in ["{", r#"{"project":"detritus"}"#] {
        for (server, status) in [
            (&admin, StatusCode::BAD_REQUEST),
            (&ingest, StatusCode::FORBIDDEN),
        ] {
            assert_eq!(
                server
                    .client
                    .post(format!("{}/v1/admin/purge-source", server.url))
                    .bearer_auth(BEARER)
                    .header("content-type", "application/json")
                    .body(body)
                    .send()
                    .await
                    .expect("purge request")
                    .status(),
                status
            );
        }
    }
    for log in [ingest_log, admin_log, outside_log] {
        assert_eq!(fs::read(log).await.unwrap(), b"kept\n");
    }
    ingest.stop().await;
    admin.stop().await;
}

#[tokio::test]
async fn purge_requires_storage_roots_but_not_project_or_source_directories() {
    let server = TestServer::start(true, "detritus/").await;
    for relative in ["logs", "crashes/by-source"] {
        let root = server.root.path().join(relative);
        fs::remove_dir(&root).await.unwrap();
        assert_eq!(
            server.purge(PROJECT, A, Some(BEARER)).await.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "purge accepted missing {relative}"
        );
        fs::create_dir(root).await.unwrap();
    }

    let zeros =
        json!({"logs_deleted": 0, "indexes_deleted": 0, "blobs_deleted": 0, "bytes_freed": 0});
    assert_eq!(server.purge_ok(A).await, zeros);
    for relative in ["logs", "crashes/by-source"] {
        fs::create_dir(server.root.path().join(relative).join(PROJECT))
            .await
            .unwrap();
    }
    assert_eq!(server.purge_ok(B).await, zeros);
    server.stop().await;
}

#[tokio::test]
async fn purge_counts_only_target_files_and_preserves_shared_blobs() {
    let server = TestServer::start(true, "detritus/").await;
    let root = server.root.path();
    let [
        shared_dump,
        shared_attachment,
        private_dump,
        private_attachment,
        orphan,
    ] = ["11", "22", "33", "44", "55"].map(|byte| byte.repeat(32));
    let (shared_dump, shared_attachment, private_dump, private_attachment) = (
        shared_dump.as_str(),
        shared_attachment.as_str(),
        private_dump.as_str(),
        private_attachment.as_str(),
    );
    let blob = |hash: &str| root.join(format!("crashes/by-hash/{}/{hash}.bin", &hash[..2]));
    let indexes = |source| root.join(format!("crashes/by-source/{PROJECT}/{source}"));
    let logs = |source| root.join(format!("logs/{PROJECT}/{source}"));
    let index = |dump: &str, attachment: &str| {
        serde_json::to_vec(&json!({
            "dump": {"sha256": dump},
            "attachments": [{"sha256": attachment}],
        }))
        .expect("index JSON")
    };
    let kept_index = index(shared_dump, shared_attachment);
    let first = index(shared_dump, private_attachment);
    let second = index(private_dump, shared_attachment);
    write(&indexes(B).join("kept.json"), &kept_index).await;
    write(&logs(B).join("2026-05-20.ndjson"), b"kept\n").await;
    write(&indexes(A).join("one.json"), &first).await;
    write(&indexes(A).join("two.json"), &second).await;
    write(&logs(A).join("2026-05-19.ndjson"), b"one\n").await;
    write(&logs(A).join("2026-05-20.ndjson"), b"two\n").await;
    for hash in [
        shared_dump,
        shared_attachment,
        private_dump,
        private_attachment,
    ] {
        write(&blob(hash), hash.as_bytes()).await;
    }
    write(&blob(&orphan), b"orphan").await;

    let bytes = first.len() + second.len() + 8 + private_dump.len() + private_attachment.len();
    assert_eq!(
        server.purge_ok(A).await,
        json!({"logs_deleted": 2, "indexes_deleted": 2, "blobs_deleted": 2, "bytes_freed": bytes})
    );
    for deleted in [
        logs(A),
        indexes(A),
        blob(private_dump),
        blob(private_attachment),
    ] {
        assert!(!deleted.exists(), "still present: {}", deleted.display());
    }
    assert_eq!(
        fs::read(indexes(B).join("kept.json")).await.unwrap(),
        kept_index
    );
    assert_eq!(
        fs::read(logs(B).join("2026-05-20.ndjson")).await.unwrap(),
        b"kept\n"
    );
    for hash in [shared_dump, shared_attachment] {
        assert_eq!(fs::read(blob(hash)).await.unwrap(), hash.as_bytes());
    }

    let zeros =
        json!({"logs_deleted": 0, "indexes_deleted": 0, "blobs_deleted": 0, "bytes_freed": 0});
    assert_eq!(server.purge_ok(A).await, zeros);
    assert_eq!(server.purge_ok("unknown").await, zeros);
    assert_eq!(fs::read(blob(&orphan)).await.unwrap(), b"orphan");
    let metrics = server.metrics().await;
    assert!(metrics.contains("detritus_purge_total{project=\"detritus\",result=\"ok\"} 3"));
    assert!(
        metrics.contains("detritus_requests_total{endpoint=\"purge_source\",status=\"200\"} 3")
    );
    server.stop().await;
}

#[tokio::test]
async fn purge_counts_canonical_and_legacy_uuid_directories() {
    let server = TestServer::start(true, "detritus/").await;
    let root = server.root.path();
    let canonical = "abcdef01-2345-6789-abcd-ef0123456789";
    // Seed uppercase first with distinct filenames so case-insensitive APFS
    // keeps an uppercase directory name while preserving all three files and
    // verifying survivor exclusion matches the on-disk casing.
    let spellings = [
        ("upper", "ABCDEF01-2345-6789-ABCD-EF0123456789"),
        ("simple", "abcdef0123456789abcdef0123456789"),
        ("canonical", canonical),
    ];
    let dump = "ab".repeat(32);
    let shared = "cd".repeat(32);
    let private_blob = root.join(format!("crashes/by-hash/ab/{dump}.bin"));
    let shared_blob = root.join(format!("crashes/by-hash/cd/{shared}.bin"));
    write(&private_blob, b"private").await;
    write(&shared_blob, b"shared").await;
    let logs = |source| root.join(format!("logs/{PROJECT}/{source}"));
    let indexes = |source| root.join(format!("crashes/by-source/{PROJECT}/{source}"));
    let index = json!({"dump": {"sha256": dump}, "attachments": [{"sha256": shared}]}).to_string();
    for (tag, source) in spellings {
        write(
            &logs(source).join(format!("{tag}.ndjson")),
            source.as_bytes(),
        )
        .await;
        write(
            &indexes(source).join(format!("{tag}.json")),
            index.as_bytes(),
        )
        .await;
    }
    let surviving_index = indexes(B).join("survivor.json");
    write(
        &surviving_index,
        json!({"dump": {"sha256": shared}}).to_string().as_bytes(),
    )
    .await;

    let bytes = spellings
        .iter()
        .map(|(_, name)| name.len() + index.len())
        .sum::<usize>()
        + b"private".len();
    assert_eq!(
        server.purge_ok(canonical).await,
        json!({"logs_deleted": 3, "indexes_deleted": 3, "blobs_deleted": 1, "bytes_freed": bytes}),
    );
    for (_, source) in spellings {
        assert!(!logs(source).exists());
        assert!(!indexes(source).exists());
    }
    assert!(!private_blob.exists());
    assert!(surviving_index.exists());
    assert_eq!(fs::read(shared_blob).await.unwrap(), b"shared");
    server.stop().await;
}

#[tokio::test]
async fn scoped_purge_rejects_legacy_uuid_outside_token_prefix() {
    let server = TestServer::start(true, "detritus/aaaa").await;
    let root = server.root.path();
    let hash = "ab".repeat(32);
    let blob = root.join(format!("crashes/by-hash/ab/{hash}.bin"));
    let index = json!({"dump": {"sha256": hash}}).to_string();
    write(&blob, b"keep blob").await;
    for (canonical, legacy_log) in [
        ("aaaaaaaa-1111-4111-8111-111111111111", true),
        ("aaaaaaaa-2222-4222-8222-222222222222", false),
    ] {
        let legacy = canonical.to_ascii_uppercase();
        let log_id = if legacy_log { &legacy } else { canonical };
        let index_id = if legacy_log { canonical } else { &legacy };
        let log = root.join(format!("logs/{PROJECT}/{log_id}/legacy.ndjson"));
        let crash = root.join(format!("crashes/by-source/{PROJECT}/{index_id}/crash.json"));
        let canonical_log = root.join(format!("logs/{PROJECT}/{canonical}/canonical.ndjson"));
        write(&log, b"keep log").await;
        write(&canonical_log, b"keep canonical log").await;
        write(&crash, index.as_bytes()).await;

        assert_eq!(
            server
                .purge(PROJECT, canonical, Some(BEARER))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(fs::read(log).await.unwrap(), b"keep log");
        assert_eq!(
            fs::read(canonical_log).await.unwrap(),
            b"keep canonical log"
        );
        assert_eq!(fs::read(crash).await.unwrap(), index.as_bytes());
    }
    assert_eq!(fs::read(blob).await.unwrap(), b"keep blob");
    assert!(
        fs::read_dir(root.join("purged-sources"))
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .is_none()
    );
    server.stop().await;
}

#[tokio::test]
async fn purge_can_retry_after_a_corrupt_surviving_index_is_repaired() {
    let server = TestServer::start(true, "detritus/").await;
    let root = server.root.path();
    let hash = "00".repeat(32);
    let blob = root.join(format!("crashes/by-hash/00/{hash}.bin"));
    let target = root.join(format!("crashes/by-source/{PROJECT}/{A}/one.json"));
    let log = root.join(format!("logs/{PROJECT}/{A}/one.ndjson"));
    let corrupt = root.join(format!("crashes/by-source/another-project/{B}/broken.json"));
    write(&blob, b"possibly referenced").await;
    write(
        &target,
        json!({"dump":{"sha256":hash}}).to_string().as_bytes(),
    )
    .await;
    write(&corrupt, b"{").await;
    write(&log, b"one\n").await;
    let logs_only = root.join(format!("logs/{PROJECT}/{B}/two.ndjson"));
    write(&logs_only, b"two\n").await;
    assert_eq!(
        server.purge_ok(B).await,
        json!({"logs_deleted": 1, "indexes_deleted": 0, "blobs_deleted": 0, "bytes_freed": 4})
    );
    assert_eq!(
        server.purge(PROJECT, A, Some(BEARER)).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(target.exists());
    assert!(log.exists());
    assert!(blob.exists());
    assert!(
        server
            .metrics()
            .await
            .contains("detritus_purge_total{project=\"detritus\",result=\"error\"} 1")
    );
    fs::remove_file(corrupt).await.unwrap();
    let stats = server.purge_ok(A).await;
    assert_eq!(stats["indexes_deleted"], 1);
    assert_eq!(stats["blobs_deleted"], 1);
    assert!(!target.exists());
    assert!(!blob.exists());
    server.stop().await;
}

#[tokio::test]
async fn purge_retries_blob_removal_after_restart_without_losing_indexes() {
    let server = TestServer::start(true, "detritus/").await;
    let root = server.root.path();
    let source = "abcdef01-2345-6789-abcd-ef0123456789";
    let legacy = "ABCDEF01-2345-6789-ABCD-EF0123456789";
    let [removed, blocked] = ["11", "22"].map(|byte| byte.repeat(32));
    let removed_shard = root.join("crashes/by-hash/11");
    fs::create_dir(&removed_shard).await.unwrap();
    let blocked_blob = root.join(format!("crashes/by-hash/22/{blocked}.bin"));
    fs::create_dir_all(&blocked_blob).await.unwrap();
    let index = root.join(format!("crashes/by-source/{PROJECT}/{legacy}/crash.json"));
    write(
        &index,
        json!({"dump": {"sha256": removed}, "attachments": [{"sha256": blocked}]})
            .to_string()
            .as_bytes(),
    )
    .await;
    std::fs::File::options()
        .write(true)
        .open(&index)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    let log = root.join(format!("logs/{PROJECT}/{legacy}/one.ndjson"));
    write(&log, b"one\n").await;
    assert_eq!(
        server.purge(PROJECT, source, Some(BEARER)).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(!log.exists());
    assert!(index.exists(), "retry must retain the blob references");
    fs::remove_dir(&blocked_blob).await.unwrap();
    write(&blocked_blob, b"remaining blob").await;
    let server = TestServer::start_with_root(server.stop().await, true, "detritus/").await;
    let mut logs = LogsServiceClient::connect(server.url.clone())
        .await
        .unwrap();
    assert_eq!(
        logs.export(log_request(source, 1))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    drop(logs);
    assert!(
        index.exists(),
        "retention must preserve the expired legacy index"
    );
    let stats = server.purge_ok(source).await;
    assert_eq!(stats["blobs_deleted"], 1);
    assert_eq!(stats["indexes_deleted"], 1);
    assert!(!index.exists());
    assert!(!blocked_blob.exists());
    server.stop().await;
}

#[tokio::test]
async fn purge_fences_ingest_across_restart_without_affecting_siblings() {
    const SIBLING: &str = "22222222-2222-2222-2222-222222222222";
    let server = TestServer::start(true, "detritus/").await;
    let root = server.root.path().to_path_buf();
    let tmp = root.join("tmp");
    fs::remove_dir(&tmp).await.unwrap();
    let zeros =
        json!({"logs_deleted": 0, "indexes_deleted": 0, "blobs_deleted": 0, "bytes_freed": 0});
    assert_eq!(server.purge_ok(CRASH_SOURCE).await, zeros);
    assert_eq!(server.purge_ok(CRASH_SOURCE).await, zeros);
    assert_ingest_fenced(&server).await;
    assert!(!tmp.exists(), "late upload must not create staging");
    let server = TestServer::start_with_root(server.stop().await, true, "detritus/").await;
    assert_ingest_fenced(&server).await;
    for path in [
        tmp,
        root.join("crashes/by-hash"),
        root.join("crashes/by-source"),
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
    let mut logs = LogsServiceClient::connect(server.url.clone())
        .await
        .unwrap();
    logs.export(log_request(SIBLING, 1)).await.unwrap();
    assert_eq!(server.crash(SIBLING).await.status(), StatusCode::CREATED);
    drop(logs);
    let _root = server.stop().await;
    assert!(!root.join(format!("logs/{PROJECT}/{CRASH_SOURCE}")).exists());
    assert!(root.join(format!("logs/{PROJECT}/{SIBLING}")).exists());
}

async fn assert_ingest_fenced(server: &TestServer) {
    let mut logs = LogsServiceClient::connect(server.url.clone())
        .await
        .unwrap();
    let error = logs.export(log_request(CRASH_SOURCE, 1)).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(error.message(), "source has been purged");
    let crash = server.crash(CRASH_SOURCE).await;
    assert_eq!(crash.status(), StatusCode::GONE);
    assert_eq!(
        crash
            .headers()
            .get("x-detritus-error")
            .and_then(|value| value.to_str().ok()),
        Some("source_purged")
    );
    assert_eq!(
        crash.json::<Value>().await.unwrap(),
        json!({"error": {"code": 410, "message": "source has been purged"}})
    );
}

#[cfg(unix)]
#[tokio::test]
async fn storage_root_is_exclusive_until_graceful_shutdown() {
    let server = TestServer::start(true, "detritus/").await;
    assert_storage_root_contended(&server).await;
    let root = server.stop().await;
    TestServer::start_with_root(root, true, "detritus/")
        .await
        .stop()
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn contending_startup_does_not_restore_missing_fence_directory() {
    let server = TestServer::start(true, "detritus/").await;
    let fences = server.root.path().join("purged-sources");
    fs::remove_dir(&fences).await.unwrap();

    assert_storage_root_contended(&server).await;
    assert!(!fences.exists());
    let mut logs = LogsServiceClient::connect(server.url.clone())
        .await
        .unwrap();
    assert_eq!(
        logs.export(log_request(CRASH_SOURCE, 1))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Internal
    );
    assert_eq!(
        server.crash(CRASH_SOURCE).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        server
            .purge(PROJECT, CRASH_SOURCE, Some(BEARER))
            .await
            .status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(!fences.exists());
    server.stop().await;
}

#[cfg(unix)]
async fn assert_storage_root_contended(server: &TestServer) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = ServerConfig {
        bind: listener.local_addr().unwrap(),
        data_dir: server.root.path().to_path_buf(),
        max_dump_bytes: 1024 * 1024,
        token_store: TokenStore::load(&server.root.path().join("tokens.toml"))
            .await
            .unwrap(),
        rate_limit: RateLimitConfig::default(),
        retention: RetentionConfig::default(),
        schema_registry: SchemaRegistry::empty(),
    };
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        serve_with_shutdown(listener, config, std::future::pending()),
    )
    .await
    .expect("contended startup must not wait for the lock")
    .expect_err("second server must not serve from the same root");
    let detritus_server::ServerError::Storage(error) = error else {
        panic!("expected storage error, got {error}");
    };
    assert_eq!(
        std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .map(std::io::Error::kind),
        Some(std::io::ErrorKind::WouldBlock)
    );
}

#[tokio::test]
async fn fence_storage_error_blocks_ingest_and_purge() {
    let server = TestServer::start(true, "detritus/").await;
    let root = server.root.path();
    let digest = hex::encode(Sha256::digest(format!("{PROJECT}\0{CRASH_SOURCE}")));
    write(
        &root.join("purged-sources").join(digest),
        b"not a directory",
    )
    .await;
    let log = root.join(format!("logs/{PROJECT}/{CRASH_SOURCE}/one.ndjson"));
    write(&log, b"one\n").await;
    assert_eq!(
        server
            .purge(PROJECT, CRASH_SOURCE, Some(BEARER))
            .await
            .status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(fs::read(&log).await.unwrap(), b"one\n");
    let mut logs = LogsServiceClient::connect(server.url.clone())
        .await
        .unwrap();
    assert_eq!(
        logs.export(log_request(CRASH_SOURCE, 1))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Internal
    );
    assert_eq!(
        server.crash(CRASH_SOURCE).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    drop(logs);
    server.stop().await;
}

#[tokio::test]
async fn noncanonical_uuid_requests_are_rejected_without_affecting_the_canonical_source() {
    let server = TestServer::start(true, "detritus/").await;
    let source = uuid::Uuid::parse_str("abcdef01-2345-6789-abcd-ef0123456789").unwrap();
    let canonical = source.to_string();
    let existing = server
        .root
        .path()
        .join(format!("logs/{PROJECT}/{canonical}/kept.ndjson"));
    write(&existing, b"existing log\n").await;
    let mut logs = LogsServiceClient::connect(server.url.clone())
        .await
        .unwrap();
    for alias in [
        canonical.to_uppercase(),
        source.simple().to_string(),
        source.braced().to_string(),
        source.urn().to_string(),
    ] {
        assert_eq!(
            server.purge(PROJECT, &alias, Some(BEARER)).await.status(),
            StatusCode::BAD_REQUEST,
            "{alias}"
        );
        assert_eq!(
            logs.export(log_request(&alias, 1))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument,
            "{alias}"
        );
    }

    assert!(
        fs::read_dir(server.root.path().join("purged-sources"))
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fs::read(&existing).await.unwrap(), b"existing log\n");
    logs.export(log_request(&canonical, 2)).await.unwrap();
    assert_eq!(server.crash(&canonical).await.status(), StatusCode::CREATED);
    server.stop().await;
}

#[tokio::test]
async fn purge_removes_a_crash_uploaded_over_http_with_an_attachment() {
    let source = CRASH_SOURCE;
    let server = TestServer::start(true, "detritus/").await;
    let root = server.root.path();
    fs::remove_dir(root.join("tmp")).await.unwrap();
    assert_eq!(
        server.crash(source).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(!root.join("tmp").exists());
    fs::create_dir(root.join("tmp")).await.unwrap();
    let response = server.crash(source).await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text().await.unwrap()
    );
    assert!(
        fs::read_dir(root.join("tmp"))
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .is_none()
    );
    let indexes = root.join(format!("crashes/by-source/{PROJECT}/{source}"));
    let index = fs::read_dir(&indexes)
        .await
        .unwrap()
        .next_entry()
        .await
        .unwrap()
        .unwrap();
    let index_bytes = index.metadata().await.unwrap().len();
    let blobs = [b"dump".as_slice(), b"attachment"].map(|bytes| {
        let hash = hex::encode(Sha256::digest(bytes));
        let path = root.join(format!("crashes/by-hash/{}/{hash}.bin", &hash[..2]));
        assert!(path.exists());
        path
    });
    assert_eq!(
        server.purge_ok(source).await,
        json!({"logs_deleted": 0, "indexes_deleted": 1, "blobs_deleted": 2, "bytes_freed": index_bytes + 14})
    );
    assert!(!indexes.exists());
    assert!(blobs.iter().all(|path| !path.exists()));
    server.stop().await;
}

#[tokio::test]
async fn purge_fails_closed_when_blob_root_is_missing_and_retries_after_restore() {
    let source = CRASH_SOURCE;
    let server = TestServer::start(true, "detritus/").await;
    let root = server.root.path();
    assert_eq!(server.crash(source).await.status(), StatusCode::CREATED);
    let indexes = root.join(format!("crashes/by-source/{PROJECT}/{source}"));
    let blobs = [b"dump".as_slice(), b"attachment"].map(|bytes| {
        let hash = hex::encode(Sha256::digest(bytes));
        let path = root.join(format!("crashes/by-hash/{}/{hash}.bin", &hash[..2]));
        assert!(path.exists());
        path
    });
    let blob_root = root.join("crashes/by-hash");
    let hidden = root.join("crashes/by-hash.hidden");
    fs::rename(&blob_root, &hidden).await.unwrap();

    assert_eq!(
        server.purge(PROJECT, source, Some(BEARER)).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(indexes.exists());
    assert!(
        fs::read_dir(&indexes)
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .is_some()
    );

    fs::rename(&hidden, &blob_root).await.unwrap();
    let stats = server.purge_ok(source).await;
    assert_eq!(stats["indexes_deleted"], 1);
    assert_eq!(stats["blobs_deleted"], 2);
    assert!(!indexes.exists());
    assert!(blobs.iter().all(|path| !path.exists()));
    server.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn purge_refuses_a_symlinked_project_directory() {
    let server = TestServer::start(true, "detritus/").await;
    let outside = TempDir::new().unwrap();
    let kept = outside.path().join(format!("{A}/kept.ndjson"));
    write(&kept, b"outside\n").await;
    fs::symlink(
        outside.path(),
        server.root.path().join(format!("logs/{PROJECT}")),
    )
    .await
    .unwrap();
    assert_eq!(
        server.purge(PROJECT, A, Some(BEARER)).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(fs::read(&kept).await.unwrap(), b"outside\n");
    server.stop().await;
}

#[tokio::test]
async fn purge_closes_the_writer_and_audits_without_reopening() {
    const SOURCE: &str = "audit-source";
    let audit = tempfile::NamedTempFile::new().expect("audit file");
    let writer = audit.reopen().expect("audit writer");
    tracing_subscriber::fmt()
        .json()
        .with_writer(writer)
        .try_init()
        .expect("audit subscriber");
    let server = TestServer::start(true, "detritus/").await;
    let logs = server.root.path().join(format!("logs/{PROJECT}/{SOURCE}"));
    let mut client = LogsServiceClient::connect(server.url.clone())
        .await
        .expect("OTLP connect");
    client
        .export(log_request(SOURCE, 1))
        .await
        .expect("first export");
    assert!(
        server
            .metrics()
            .await
            .contains(&format!("source_id=\"{PROJECT}/{SOURCE}\""))
    );
    client
        .export(log_request(SOURCE, 1))
        .await
        .expect("second export");
    assert_eq!(
        client
            .export(log_request(SOURCE, 1))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::ResourceExhausted
    );
    let stats = server.purge_ok(SOURCE).await;
    assert!(!server.metrics().await.contains(SOURCE));
    assert_eq!(stats["logs_deleted"], 1);
    assert!(stats["bytes_freed"].as_u64().unwrap() > 0);
    assert!(!logs.exists());
    let events = fs::read_to_string(audit.path()).await.unwrap();
    let events = events
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["fields"]["source_id"] == SOURCE)
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["target"], "detritus::audit");
    assert_eq!(
        events[0]["fields"],
        json!({
            "event": "purge_source",
            "token_id": "purge-test",
            "project": PROJECT,
            "source_id": SOURCE,
            "logs_deleted": 1,
            "indexes_deleted": 0,
            "blobs_deleted": 0,
            "bytes_freed": stats["bytes_freed"],
            "result": "ok",
        })
    );

    let error = client.export(log_request(SOURCE, 2)).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(error.message(), "source has been purged");
    drop(client);
    let _root = server.stop().await;
    assert!(!logs.exists());
}

fn log_request(source: &str, time_unix_nano: u64) -> tonic::Request<ExportLogsServiceRequest> {
    let attributes = [
        ("source.project", PROJECT),
        ("source.platform", "linux"),
        ("source.version", "0.1.0"),
        ("source.install_id", source),
    ]
    .into_iter()
    .map(|(key, value)| KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.to_owned())),
        }),
    })
    .collect();
    let mut request = tonic::Request::new(ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes,
                ..Resource::default()
            }),
            scope_logs: vec![ScopeLogs {
                log_records: vec![LogRecord {
                    time_unix_nano,
                    ..LogRecord::default()
                }],
                ..ScopeLogs::default()
            }],
            ..ResourceLogs::default()
        }],
    });
    request.metadata_mut().insert(
        GRPC_VERSION_KEY,
        PROTOCOL_VERSION.to_string().parse().unwrap(),
    );
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {BEARER}").parse().unwrap());
    request
}

struct TestServer {
    root: TempDir,
    url: String,
    client: reqwest::Client,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<Result<(), detritus_server::ServerError>>,
}

impl TestServer {
    async fn start(can_purge: bool, source_prefix: &str) -> Self {
        Self::start_with_root(TempDir::new().expect("storage"), can_purge, source_prefix).await
    }

    async fn start_with_root(root: TempDir, can_purge: bool, source_prefix: &str) -> Self {
        static CRYPTO: std::sync::Once = std::sync::Once::new();
        CRYPTO.call_once(|| {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        });
        let tokens = root.path().join("tokens.toml");
        let hash = include_str!("fixtures/legacy-token.phc").trim();
        let capability = if can_purge { "can_purge = true" } else { "" };
        let config = format!(
            "[[token]]\nid = 'purge-test'\nsecret = '{hash}'\nproject = '{PROJECT}'\nsource_prefix = '{source_prefix}'\n{capability}\n",
        );
        write(&tokens, config.as_bytes()).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let bind = listener.local_addr().expect("address");
        let (shutdown, rx) = oneshot::channel();
        let task = tokio::spawn(serve_with_shutdown(
            listener,
            ServerConfig {
                bind,
                data_dir: root.path().to_path_buf(),
                max_dump_bytes: 1024 * 1024,
                token_store: TokenStore::load(&tokens).await.expect("tokens"),
                rate_limit: RateLimitConfig {
                    logs_burst: 2,
                    logs_per_minute: 0,
                    ..RateLimitConfig::default()
                },
                retention: RetentionConfig::default(),
                schema_registry: SchemaRegistry::empty(),
            },
            async {
                let _ = rx.await;
            },
        ));
        let server = Self {
            root,
            url: format!("http://{bind}"),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .expect("client"),
            shutdown,
            task,
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            // Wait for the initial janitor pass before populating fixtures.
            loop {
                if server
                    .metrics()
                    .await
                    .contains("detritus_janitor_cycles_total 1")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("initial janitor pass");
        server
    }

    async fn crash(&self, source: &str) -> Response {
        let metadata = json!({
            "schema_version": PROTOCOL_VERSION,
            "source": {"project": PROJECT, "platform": "linux", "version": "0.1.0", "install_id": source},
            "timestamp": "2026-05-19T00:00:00Z",
            "kind": "PanicTarball",
            "build": {"git_sha": "test", "profile": "dev", "target_triple": "x86_64-unknown-linux-gnu"},
            "context": null,
            "attachments": [{"key": "log", "content_type": "application/octet-stream", "len": 10}],
        });
        let body = format!(
            "--upload\r\nContent-Disposition: form-data; name=\"metadata\"\r\n\r\n{metadata}\r\n\
             --upload\r\nContent-Disposition: form-data; name=\"dump\"\r\n\r\ndump\r\n\
             --upload\r\nContent-Disposition: form-data; name=\"attach:log\"\r\n\r\nattachment\r\n\
             --upload--\r\n"
        );
        self.client
            .post(format!("{}/v1/crashes", self.url))
            .bearer_auth(BEARER)
            .header("content-type", "multipart/form-data; boundary=upload")
            .body(body)
            .send()
            .await
            .unwrap()
    }

    async fn purge(&self, project: &str, install_id: &str, token: Option<&str>) -> Response {
        let request = self
            .client
            .post(format!("{}/v1/admin/purge-source", self.url))
            .json(&json!({"project": project, "install_id": install_id}));
        let request = match token {
            Some(token) => request.bearer_auth(token),
            None => request,
        };
        request.send().await.expect("purge request")
    }

    async fn purge_ok(&self, install_id: &str) -> Value {
        let response = self.purge(PROJECT, install_id, Some(BEARER)).await;
        assert_eq!(response.status(), StatusCode::OK);
        response.json().await.expect("purge response")
    }

    async fn metrics(&self) -> String {
        self.client
            .get(format!("{}/metrics", self.url))
            .send()
            .await
            .expect("metrics")
            .text()
            .await
            .expect("metrics text")
    }

    async fn stop(self) -> TempDir {
        self.shutdown.send(()).expect("send shutdown");
        self.task
            .await
            .expect("server task")
            .expect("server shutdown");
        self.root
    }
}

async fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().expect("parent"))
        .await
        .expect("mkdir");
    fs::write(path, bytes).await.expect("write");
}
