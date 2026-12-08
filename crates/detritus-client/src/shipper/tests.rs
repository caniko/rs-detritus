use super::*;

#[tokio::test]
async fn successive_scans_reuse_one_http1_connection_with_streamed_responses() {
    let root = tempfile::tempdir().unwrap();
    let entry = root.path().join("pending/first");
    fs::create_dir_all(&entry).unwrap();
    let encoded = test_metadata_json();
    fs::write(entry.join("metadata.json"), &encoded).unwrap();
    fs::write(entry.join("dump.bin"), b"dump").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint: Url = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let server = serve_uploads(listener, ["201 Created"; 2]);
    crate::install_default_crypto_provider();
    let client = reqwest::Client::builder()
        .http1_only()
        .timeout(Duration::from_secs(2))
        .retry(reqwest::retry::never())
        .build()
        .unwrap();
    let shipper = CrashShipper::with_client(client, SecretString::from("token"));
    assert_eq!(
        shipper
            .ship_pending(root.path(), endpoint.clone())
            .await
            .unwrap(),
        1
    );
    let second = root.path().join("pending/second");
    fs::create_dir_all(&second).unwrap();
    fs::write(second.join("metadata.json"), encoded).unwrap();
    fs::write(second.join("dump.bin"), b"second dump").unwrap();
    assert_eq!(
        shipper.ship_pending(root.path(), endpoint).await.unwrap(),
        1
    );
    server.await.unwrap();
    assert_eq!(pending_entries(&root.path().join("sent")).unwrap().len(), 2);
}

#[tokio::test]
async fn explicit_endpoint_discards_fenced_crash_and_ships_next_entry() {
    assert_fenced_entry_is_discarded(false).await;
}

#[tokio::test]
async fn stored_config_discards_fenced_crash_and_ships_next_entry() {
    assert_fenced_entry_is_discarded(true).await;
}

async fn assert_fenced_entry_is_discarded(stored_config: bool) {
    let root = tempfile::tempdir().unwrap();
    let residue = root
        .path()
        .join("discarded/detritus-fenced-11111111-1111-4111-8111-111111111111");
    fs::create_dir_all(&residue).unwrap();
    fs::write(residue.join("dump.bin"), b"partially removed report").unwrap();
    let unhyphenated_prefixed = root
        .path()
        .join("discarded/detritus-fenced-22222222222242228222222222222222");
    fs::create_dir_all(&unhyphenated_prefixed).unwrap();
    let non_rfc4122_prefixed = root
        .path()
        .join("discarded/detritus-fenced-11111111-1111-4111-1111-111111111111");
    fs::create_dir_all(&non_rfc4122_prefixed).unwrap();
    let unrelated_dir = root.path().join("discarded/user-notes");
    fs::create_dir_all(&unrelated_dir).unwrap();
    let unrelated_file = root.path().join("discarded/keep.txt");
    fs::write(&unrelated_file, b"keep").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint: Url = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let metadata = test_metadata_json();
    for name in ["01-fenced", "02-live"] {
        let entry = root.path().join("pending").join(name);
        fs::create_dir_all(&entry).unwrap();
        fs::write(entry.join("metadata.json"), &metadata).unwrap();
        fs::write(entry.join("dump.bin"), name).unwrap();
        if stored_config {
            let config = StoredUploadConfig {
                endpoint: endpoint.to_string(),
                sent_retention_days: 7,
            };
            fs::write(
                entry.join("sdk-config.json"),
                serde_json::to_vec(&config).unwrap(),
            )
            .unwrap();
        }
    }

    let server = serve_uploads(
        listener,
        ["410 Gone\r\nx-detritus-error: source_purged", "201 Created"],
    );
    let token = SecretString::from("token");
    let shipped = tokio::time::timeout(Duration::from_secs(5), async {
        if stored_config {
            ship_pending_crashes_using_stored_config(root.path(), token).await
        } else {
            ship_pending_crashes(root.path(), endpoint, token).await
        }
    })
    .await
    .unwrap()
    .unwrap();
    server.await.unwrap();
    assert_eq!(shipped, 1);
    assert!(!residue.exists());
    assert!(unhyphenated_prefixed.is_dir());
    assert!(non_rfc4122_prefixed.is_dir());
    assert!(unrelated_dir.is_dir());
    assert_eq!(fs::read(&unrelated_file).unwrap(), b"keep");
    assert!(!root.path().join("pending/01-fenced").exists());
    assert!(!root.path().join("sent/01-fenced").exists());
    assert!(!root.path().join("pending/02-live").exists());
    assert_eq!(
        fs::read(root.path().join("sent/02-live/dump.bin")).unwrap(),
        b"02-live"
    );
}

#[test]
fn marked_410_drain_decision_requires_known_small_body() {
    assert!(!should_drain_gone_body(None));
    assert!(should_drain_gone_body(Some(0)));
    assert!(should_drain_gone_body(Some(MAX_DRAIN_BYTES as u64)));
    assert!(!should_drain_gone_body(Some(MAX_DRAIN_BYTES as u64 + 1)));
}

#[tokio::test]
async fn stalled_marked_410_body_does_not_block_the_next_report() {
    assert_stalled_410_does_not_block("Content-Length: 100", Duration::from_secs(2)).await;
}

#[tokio::test]
async fn unknown_length_marked_410_is_not_drained() {
    assert_stalled_410_does_not_block("Transfer-Encoding: chunked", Duration::from_secs(2)).await;
}

async fn assert_stalled_410_does_not_block(framing: &str, next_upload_timeout: Duration) {
    use tokio::io::{AsyncWriteExt, BufReader};

    let root = tempfile::tempdir().unwrap();
    let metadata = test_metadata_json();
    for name in ["01-fenced", "02-live"] {
        let entry = root.path().join("pending").join(name);
        fs::create_dir_all(&entry).unwrap();
        fs::write(entry.join("metadata.json"), &metadata).unwrap();
        fs::write(entry.join("dump.bin"), name).unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let server = async {
        let mut first = BufReader::new(listener.accept().await.unwrap().0);
        read_upload_request(&mut first).await;
        let headers =
            format!("HTTP/1.1 410 Gone\r\nx-detritus-error: source_purged\r\n{framing}\r\n\r\n");
        first.get_mut().write_all(headers.as_bytes()).await.unwrap();
        // Keep the first socket open without sending any body. Only answer
        // the next report when the shipper makes progress on a new socket.
        let (socket, _) = tokio::time::timeout(next_upload_timeout, listener.accept())
            .await
            .expect("next report must not wait for a drain on an unknown-length response")
            .unwrap();
        let mut second = BufReader::new(socket);
        read_upload_request(&mut second).await;
        second
            .get_mut()
            .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        drop(first);
    };
    crate::install_default_crypto_provider();
    let shipper = CrashShipper::with_client(reqwest::Client::new(), SecretString::from("token"));
    let ((), shipped) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(server, shipper.ship_pending(root.path(), endpoint))
    })
    .await
    .expect("stalled 410 body must not block shipping");
    assert_eq!(shipped.unwrap(), 1);
    assert!(!root.path().join("pending/01-fenced").exists());
    assert!(!root.path().join("sent/01-fenced").exists());
    assert_eq!(
        pending_entries(&root.path().join("discarded")).unwrap(),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        fs::read(root.path().join("sent/02-live/dump.bin")).unwrap(),
        b"02-live"
    );
}

#[tokio::test]
async fn bare_410_without_detritus_marker_keeps_pending_report() {
    let root = tempfile::tempdir().unwrap();
    let entry = root.path().join("pending/01-live");
    fs::create_dir_all(&entry).unwrap();
    fs::write(entry.join("metadata.json"), test_metadata_json()).unwrap();
    fs::write(entry.join("dump.bin"), b"live").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint: Url = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let server = serve_uploads_list(listener, vec!["410 Gone"]);
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        ship_pending_crashes(root.path(), endpoint, SecretString::from("token")),
    )
    .await
    .unwrap()
    .unwrap_err();
    server.await.unwrap();
    assert!(matches!(err, ShipError::Status(reqwest::StatusCode::GONE)));
    assert!(entry.exists());
    assert!(!root.path().join("discarded").exists());
}

#[tokio::test]
async fn cross_origin_marked_410_keeps_pending_report() {
    use tokio::io::{AsyncWriteExt, BufReader};

    let root = tempfile::tempdir().unwrap();
    let entry = root.path().join("pending/first");
    fs::create_dir_all(&entry).unwrap();
    fs::write(entry.join("metadata.json"), test_metadata_json()).unwrap();
    fs::write(entry.join("dump.bin"), b"dump").unwrap();
    let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirected = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", origin.local_addr().unwrap())
        .parse()
        .unwrap();
    let location = format!("http://{}/v1/crashes", redirected.local_addr().unwrap());
    let server = async {
        let mut original = BufReader::new(origin.accept().await.unwrap().0);
        read_upload_request(&mut original).await;
        original
            .get_mut()
            .write_all(
                format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n").as_bytes(),
            )
            .await
            .unwrap();
        let mut redirected = BufReader::new(redirected.accept().await.unwrap().0);
        read_upload_request(&mut redirected).await;
        redirected
            .get_mut()
            .write_all(b"HTTP/1.1 410 Gone\r\nx-detritus-error: source_purged\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    };
    crate::install_default_crypto_provider();
    let shipper = CrashShipper::with_client(reqwest::Client::new(), SecretString::from("token"));
    let ((), result) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(server, shipper.ship_pending(root.path(), endpoint))
    })
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(ShipError::Status(reqwest::StatusCode::GONE))
    ));
    assert_eq!(fs::read(entry.join("dump.bin")).unwrap(), b"dump");
}

fn test_metadata_json() -> Vec<u8> {
    serde_json::to_vec(&CrashMetadata::new(
        detritus_protocol::SourceId {
            project: "tests".into(),
            platform: "linux".into(),
            version: "1".into(),
            install_id: uuid::Uuid::nil(),
        },
        chrono::Utc::now(),
        detritus_protocol::CrashKind::PanicTarball,
        detritus_protocol::BuildInfo {
            git_sha: "test".into(),
            profile: "test".into(),
            target_triple: "test".into(),
        },
        serde_json::json!({}),
    ))
    .unwrap()
}

fn serve_uploads(
    listener: tokio::net::TcpListener,
    statuses: [&'static str; 2],
) -> tokio::task::JoinHandle<()> {
    serve_uploads_list(listener, statuses.into_iter().collect())
}

fn serve_uploads_list(
    listener: tokio::net::TcpListener,
    statuses: Vec<&'static str>,
) -> tokio::task::JoinHandle<()> {
    use tokio::io::{AsyncWriteExt, BufReader};
    tokio::spawn(async move {
        // A second TCP connection is deliberately never accepted.
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        for status in statuses {
            read_upload_request(&mut reader).await;
            reader
                .get_mut()
                .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 8\r\n\r\n").as_bytes())
                .await
                .unwrap();
            // Deliver the body after headers to ensure the client must drain it.
            tokio::time::sleep(Duration::from_millis(20)).await;
            reader.get_mut().write_all(b"response").await.unwrap();
        }
    })
}

async fn read_upload_request(reader: &mut tokio::io::BufReader<tokio::net::TcpStream>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};

    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).await.unwrap();
}

#[tokio::test]
async fn custom_transport_timeout_keeps_pending_crashes_and_redacts_token() {
    let root = tempfile::tempdir().unwrap();
    let entry = root.path().join("pending/stalled");
    fs::create_dir_all(&entry).unwrap();
    let metadata = CrashMetadata::new(
        detritus_protocol::SourceId {
            project: "tests".into(),
            platform: "linux".into(),
            version: "1".into(),
            install_id: uuid::Uuid::nil(),
        },
        chrono::Utc::now(),
        detritus_protocol::CrashKind::PanicTarball,
        detritus_protocol::BuildInfo {
            git_sha: "test".into(),
            profile: "test".into(),
            target_triple: "test".into(),
        },
        serde_json::json!({}),
    );
    fs::write(
        entry.join("metadata.json"),
        serde_json::to_vec(&metadata).unwrap(),
    )
    .unwrap();
    fs::write(entry.join("dump.bin"), b"dump").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    crate::install_default_crypto_provider();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(50))
        .build()
        .unwrap();
    let shipper = CrashShipper::with_client(client, SecretString::from("private-token"))
        .with_config(ShipConfig::default().with_dump_compression_level(1));
    assert!(!format!("{shipper:?}").contains("private-token"));
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        shipper.ship_pending(
            root.path(),
            format!("http://{}", listener.local_addr().unwrap())
                .parse()
                .unwrap(),
        ),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(ShipError::Http(error)) if error.is_timeout()));
    assert!(entry.exists());
    assert_eq!(
        pending_entries(&root.path().join("sent")).unwrap(),
        Vec::<PathBuf>::new()
    );
    let shipper = CrashShipper::new(SecretString::from("private\ninvalid")).unwrap();
    assert!(matches!(
        shipper
            .ship_pending(root.path(), "http://localhost:1".parse().unwrap())
            .await,
        Err(ShipError::InvalidToken)
    ));
}

#[test]
fn retention_removes_only_expired_directories_and_saturates_extreme_values() {
    let dir = tempfile::tempdir().unwrap();
    let expired = dir.path().join("expired");
    let current = dir.path().join("current");
    fs::create_dir(&expired).unwrap();
    fs::create_dir(&current).unwrap();
    fs::File::open(&expired)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
        .unwrap();
    fs::write(dir.path().join("unrelated-file"), b"keep").unwrap();
    cleanup_sent(dir.path(), u64::MAX).unwrap();
    assert!(expired.exists());
    cleanup_sent(dir.path(), 7).unwrap();
    assert!(!expired.exists());
    assert!(current.exists());
    assert!(dir.path().join("unrelated-file").exists());
    cleanup_sent(dir.path(), 0).unwrap();
    assert!(!current.exists());
    assert_eq!(
        pending_entries(&dir.path().join("missing")).unwrap(),
        Vec::<PathBuf>::new()
    );
    assert!(pending_entries(&dir.path().join("unrelated-file")).is_err());
}

#[test]
fn compression_options_and_crash_url_respect_explicit_paths() {
    let config = ShipConfig::default()
        .with_dump_compression_level(1)
        .with_attachment_compression(false);
    assert_eq!(config.dump_compression_level, 1);
    assert!(!config.attachment_compression);
    assert_eq!(
        crash_url(&"http://localhost/v1/crashes".parse().unwrap()).path(),
        "/v1/crashes"
    );
    assert_eq!(
        crash_url(&"http://localhost/nested".parse().unwrap()).path(),
        "/v1/crashes"
    );
    let opaque: Url = "mailto:user@example.test".parse().unwrap();
    assert_eq!(crash_url(&opaque), opaque);
}

#[tokio::test]
async fn invalid_pending_metadata_aborts_shipping_without_moving_entry() {
    let root = tempfile::tempdir().unwrap();
    let entry = root.path().join("pending/invalid");
    fs::create_dir_all(&entry).unwrap();
    fs::write(entry.join("metadata.json"), b"bad JSON").unwrap();
    assert!(matches!(
        ship_pending_crashes(
            root.path(),
            "http://localhost:1".parse().unwrap(),
            SecretString::from("token")
        )
        .await,
        Err(ShipError::Json(_))
    ));
    assert!(entry.exists());
    assert_eq!(
        pending_entries(&root.path().join("sent")).unwrap(),
        Vec::<PathBuf>::new()
    );
    assert!(matches!(
        read_envelope(&entry.join("missing")),
        Err(ShipError::Io(_))
    ));
}

#[cfg(unix)]
#[test]
fn ensure_discarded_dir_rejects_symlink() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let discarded = root.path().join("discarded");
    std::os::unix::fs::symlink(outside.path(), &discarded).unwrap();
    assert!(ensure_discarded_dir(&discarded).is_err());
    // cleanup_discarded must remain non-fatal even when discarded/ is a symlink.
    cleanup_discarded(&discarded);
    assert!(outside.path().exists());
}
