use super::*;
use crate::*;

/// An S3 error document, as a store would send one.
fn s3_error_body(code: &str) -> String {
    format!("<?xml version=\"1.0\"?><Error><Code>{code}</Code><Message>no</Message></Error>")
}

fn credentials() -> S3Credentials {
    S3Credentials {
        access_key_id: "AKIDEXAMPLE".into(),
        secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
        session_token: None,
    }
}

fn config(server: &mockito::ServerGuard) -> S3RemoteCacheConfig {
    S3RemoteCacheConfig {
        bucket: "cache-bucket".into(),
        prefix: String::new(),
        namespace: "acme".into(),
        region: "us-east-1".into(),
        endpoint: Some(server.url().parse().unwrap()),
        force_path_style: None,
        conditional_writes: S3ConditionalWrites::Auto,
        compression: S3Compression::None,
        compression_level: DEFAULT_S3_COMPRESSION_LEVEL,
        credentials: Some(credentials()),
        connect_timeout: Duration::from_secs(1),
        read_timeout: Duration::from_secs(1),
        download_timeout: Duration::from_secs(1),
        retries: 0,
    }
}

fn test_store(server: &mockito::ServerGuard) -> S3RemoteCache {
    S3RemoteCache::new(config(server)).unwrap()
}

fn test_store_with(
    server: &mockito::ServerGuard,
    download_timeout: Duration,
    retries: i64,
) -> S3RemoteCache {
    S3RemoteCache::new(S3RemoteCacheConfig {
        download_timeout,
        retries,
        ..config(server)
    })
    .unwrap()
}

/// The key a blob of these bytes lands on, under the test configuration.
fn blob_path(digest: &CacheDigest) -> String {
    format!(
        "/cache-bucket/acme/v1/blobs/{}/{}/{}",
        digest.algorithm, digest.hash, digest.size
    )
}

#[tokio::test]
async fn a_blob_round_trips_through_its_content_addressed_key() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"a cached object file";
    let digest = CacheDigest::blake3(contents);
    let request = server
        .mock("GET", blob_path(&digest).as_str())
        .match_header("x-amz-content-sha256", mockito::Matcher::Any)
        .match_header("x-amz-date", mockito::Matcher::Any)
        .match_header(
            "authorization",
            mockito::Matcher::Regex(
                "^AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/[0-9]{8}/us-east-1/s3/aws4_request, \
                 SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=[0-9a-f]{64}$"
                    .into(),
            ),
        )
        .with_status(200)
        .with_body(contents)
        .expect(1)
        .create_async()
        .await;
    let staging = tempfile::tempdir().unwrap();

    let file = test_store(&server)
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap();

    assert_eq!(fs::read(file.path()).unwrap(), contents);
    request.assert_async().await;
}

#[tokio::test]
async fn a_blob_that_fails_verification_is_refused() {
    let mut server = mockito::Server::new_async().await;
    let digest = CacheDigest::blake3(b"what was asked for");
    // The same length as what was asked for, so the size guard cannot reject it
    // first and verification is what does.
    server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(200)
        .with_body(b"something else!!!!")
        .create_async()
        .await;
    let staging = tempfile::tempdir().unwrap();

    let error = test_store(&server)
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap_err();

    assert!(error.to_string().contains("failed digest verification"));
}

#[tokio::test]
async fn a_blob_larger_than_its_digest_stops_being_read() {
    let mut server = mockito::Server::new_async().await;
    let digest = CacheDigest::blake3(b"small");
    server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(200)
        .with_body(vec![b'x'; 4096])
        .create_async()
        .await;
    let staging = tempfile::tempdir().unwrap();

    let error = test_store(&server)
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("exceeded the size of its digest")
    );
}

#[tokio::test]
async fn storing_a_blob_writes_it_create_only() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"a published object";
    let digest = CacheDigest::blake3(contents);
    let request = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("if-none-match", "*")
        .match_body(contents.to_vec())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;

    test_store(&server)
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();

    request.assert_async().await;
}

#[tokio::test]
async fn a_blob_the_store_already_holds_is_not_an_error() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"already stored";
    let digest = CacheDigest::blake3(contents);
    server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(412)
        .with_body(s3_error_body("PreconditionFailed"))
        .create_async()
        .await;

    // The key is the content address of these bytes, so an object already
    // sitting there holds exactly what this upload would have written.
    test_store(&server)
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_conflicting_conditional_write_is_retried() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"contended object";
    let digest = CacheDigest::blake3(contents);
    let conflict = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(409)
        .with_body(s3_error_body("ConditionalRequestConflict"))
        .expect(1)
        .create_async()
        .await;
    let stored = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let mut settings = config(&server);
    settings.retries = 1;

    S3RemoteCache::new(settings)
        .unwrap()
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();

    conflict.assert_async().await;
    stored.assert_async().await;
}

#[tokio::test]
async fn a_file_backed_blob_is_streamed_with_its_length() {
    let mut server = mockito::Server::new_async().await;
    let contents = vec![b'z'; 128 * 1024];
    let digest = CacheDigest::blake3(&contents);
    let request = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("content-length", contents.len().to_string().as_str())
        // A streamed body is not hashed, so the signature covers everything
        // about the request except bytes TLS and the content address stand
        // behind.
        .match_header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .match_body(contents.to_vec())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let file = tempfile::NamedTempFile::new().unwrap();
    fs::write(file.path(), &contents).unwrap();

    test_store(&server)
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Path(file.path().to_path_buf()),
        })
        .await
        .unwrap();

    request.assert_async().await;
}

#[tokio::test]
async fn a_missing_action_result_is_a_miss_rather_than_an_error() {
    let mut server = mockito::Server::new_async().await;
    let action = CacheDigest::blake3(b"an action");
    server
        .mock(
            "GET",
            format!(
                "/cache-bucket/acme/v1/action-results/blake3/{}/{}",
                action.hash, action.size
            )
            .as_str(),
        )
        .with_status(404)
        .with_body(s3_error_body("NoSuchKey"))
        .create_async()
        .await;

    assert!(
        test_store(&server)
            .get_action_result(&action)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn an_action_result_naming_another_action_is_refused() {
    let mut server = mockito::Server::new_async().await;
    let action = CacheDigest::blake3(b"an action");
    let other = CacheDigest::blake3(b"a different action");
    server
        .mock(
            "GET",
            format!(
                "/cache-bucket/acme/v1/action-results/blake3/{}/{}",
                action.hash, action.size
            )
            .as_str(),
        )
        .with_status(200)
        .with_body(
            serde_json::to_vec(&RemoteActionResult {
                action: other,
                metadata: None,
                output_root: None,
                version: 1,
            })
            .unwrap(),
        )
        .create_async()
        .await;

    let error = test_store(&server)
        .get_action_result(&action)
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("does not match requested action")
    );
}

/// The key a task action manifest lands on.
fn manifest_path(key: &CacheDigest) -> String {
    format!(
        "/cache-bucket/acme/v1/action-manifests/blake3/{}/{}",
        key.hash, key.size
    )
}

#[tokio::test]
async fn a_manifest_carries_the_entity_tag_its_update_must_send_back() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"a task");
    server
        .mock("GET", manifest_path(&key).as_str())
        .with_status(200)
        .with_header("etag", "\"d41d8cd98f00b204e9800998ecf8427e\"")
        .with_body("{}")
        .create_async()
        .await;
    let update = server
        .mock("PUT", manifest_path(&key).as_str())
        .match_header("if-match", "\"d41d8cd98f00b204e9800998ecf8427e\"")
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let store = test_store(&server);

    let manifest = store.get_action_manifest(&key).await.unwrap().unwrap();
    assert_eq!(manifest.etag, "d41d8cd98f00b204e9800998ecf8427e");

    let outcome = store
        .put_action_manifest(&key, b"{}", Some(&manifest.etag))
        .await
        .unwrap();

    assert_eq!(outcome, ManifestPutOutcome::Stored);
    update.assert_async().await;
}

#[tokio::test]
async fn a_manifest_that_moved_reports_a_precondition_failure() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"a contended task");
    server
        .mock("PUT", manifest_path(&key).as_str())
        .match_header("if-match", "\"stale\"")
        .with_status(412)
        .with_body(s3_error_body("PreconditionFailed"))
        .create_async()
        .await;

    let outcome = test_store(&server)
        .put_action_manifest(&key, b"{}", Some("stale"))
        .await
        .unwrap();

    // The agent answers this by re-reading, merging, and trying again, which is
    // what keeps a concurrent writer's predictions.
    assert_eq!(outcome, ManifestPutOutcome::PreconditionFailed);
}

#[tokio::test]
async fn a_first_manifest_is_written_create_only() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"a new task");
    let request = server
        .mock("PUT", manifest_path(&key).as_str())
        .match_header("if-none-match", "*")
        .with_status(200)
        .expect(1)
        .create_async()
        .await;

    let outcome = test_store(&server)
        .put_action_manifest(&key, b"{}", None)
        .await
        .unwrap();

    assert_eq!(outcome, ManifestPutOutcome::Stored);
    request.assert_async().await;
}

#[tokio::test]
async fn a_retryable_status_is_retried() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"an object the store was too busy for";
    let digest = CacheDigest::blake3(contents);
    // S3 answers 503 SlowDown for a prefix under load and asks the client to
    // try again. The protocol backend retries these; so must this one.
    let busy = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(503)
        .with_body(s3_error_body("SlowDown"))
        .expect(1)
        .create_async()
        .await;
    let stored = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let mut settings = config(&server);
    settings.retries = 1;

    S3RemoteCache::new(settings)
        .unwrap()
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();

    busy.assert_async().await;
    stored.assert_async().await;
}

#[tokio::test]
async fn a_store_that_does_not_implement_something_else_is_not_retried_forever() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"a task");
    // 501 is not transient: a store that does not implement something will not
    // implement it a moment later.
    let refusals = server
        .mock("PUT", manifest_path(&key).as_str())
        .with_status(501)
        .with_body(s3_error_body("NotImplemented"))
        .expect(2)
        .create_async()
        .await;
    let mut settings = config(&server);
    settings.retries = 3;
    let store = S3RemoteCache::new(settings).unwrap();

    assert_eq!(
        store.put_action_manifest(&key, b"{}", None).await.unwrap(),
        ManifestPutOutcome::ConditionsUnsupported
    );
    let error = store
        .put_action_manifest_unconditionally(&key, || async { Ok(b"{}".to_vec()) })
        .await
        .unwrap_err();

    // One conditional attempt, one unconditional write, and no more.
    refusals.assert_async().await;
    assert!(error.to_string().contains("failed to update"));
}

#[tokio::test]
async fn a_store_without_conditional_writes_is_used_without_them() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"a task");
    let refused = server
        .mock("PUT", manifest_path(&key).as_str())
        .match_header("if-none-match", "*")
        .with_status(501)
        .with_body(s3_error_body("NotImplemented"))
        .expect(1)
        .create_async()
        .await;
    let unconditional = server
        .mock("PUT", manifest_path(&key).as_str())
        .match_header("if-none-match", mockito::Matcher::Missing)
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let store = test_store(&server);

    // Nothing is written on the refusal, so the caller can re-read the
    // manifest before it overwrites it.
    assert_eq!(
        store.put_action_manifest(&key, b"{}", None).await.unwrap(),
        ManifestPutOutcome::ConditionsUnsupported
    );
    assert!(store.manifest_writes_are_conditional());
    store
        .put_action_manifest_unconditionally(&key, || async { Ok(b"{}".to_vec()) })
        .await
        .unwrap();
    assert!(!store.manifest_writes_are_conditional());
    // Having learned it once, the store stops asking for the rest of the
    // session rather than spending a refused round trip on every write, and
    // hands each later write back to be re-read and sent unconditionally.
    assert_eq!(
        store.put_action_manifest(&key, b"{}", None).await.unwrap(),
        ManifestPutOutcome::ConditionsUnsupported
    );

    refused.assert_async().await;
    unconditional.assert_async().await;
}

#[tokio::test]
async fn a_manifest_write_queued_behind_the_fallback_is_not_sent_stale() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"a task");
    server
        .mock("PUT", manifest_path(&key).as_str())
        .match_header("if-none-match", "*")
        .with_status(501)
        .with_body(s3_error_body("NotImplemented"))
        .create_async()
        .await;
    let unconditional = server
        .mock("PUT", manifest_path(&key).as_str())
        .match_header("if-none-match", mockito::Matcher::Missing)
        .match_header("if-match", mockito::Matcher::Missing)
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let store = test_store(&server);
    store.put_action_manifest(&key, b"{}", None).await.unwrap();
    store
        .put_action_manifest_unconditionally(&key, || async { Ok(b"{}".to_vec()) })
        .await
        .unwrap();

    // A write that checked before the fallback and only now gets to send must
    // go back to its caller to be re-read, not go out with its old bytes.
    assert_eq!(
        store
            .put_action_manifest(&key, b"{}", Some("etag"))
            .await
            .unwrap(),
        ManifestPutOutcome::ConditionsUnsupported
    );
    unconditional.assert_async().await;
}

#[tokio::test]
async fn an_unconditional_manifest_retry_rebuilds_its_bytes() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"a task");
    let busy = server
        .mock("PUT", manifest_path(&key).as_str())
        .match_body("first")
        .with_status(503)
        .with_body(s3_error_body("SlowDown"))
        .expect(1)
        .create_async()
        .await;
    let stored = server
        .mock("PUT", manifest_path(&key).as_str())
        .match_body("second")
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let store = test_store_with(&server, Duration::from_secs(1), 1);
    let attempts = std::sync::atomic::AtomicUsize::new(0);

    // Another writer can publish during the retry delay, so each attempt asks
    // for fresh bytes rather than resending the first attempt's.
    store
        .put_action_manifest_unconditionally(&key, || async {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(if attempt == 0 {
                b"first".to_vec()
            } else {
                b"second".to_vec()
            })
        })
        .await
        .unwrap();

    busy.assert_async().await;
    stored.assert_async().await;
}

#[tokio::test]
async fn conditionals_stay_on_when_dropping_them_does_not_help() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"a task");
    // An intermediary answers 501 for a reason that has nothing to do with the
    // condition, so the unconditional retry fails too. Concluding the store
    // cannot do conditional writes would turn every later manifest update into
    // a last-writer-wins one on no evidence.
    server
        .mock("PUT", manifest_path(&key).as_str())
        .with_status(501)
        .with_body(s3_error_body("NotImplemented"))
        .expect_at_least(2)
        .create_async()
        .await;
    let store = test_store(&server);

    assert_eq!(
        store.put_action_manifest(&key, b"{}", None).await.unwrap(),
        ManifestPutOutcome::ConditionsUnsupported
    );
    assert!(
        store
            .put_action_manifest_unconditionally(&key, || async { Ok(b"{}".to_vec()) })
            .await
            .is_err()
    );

    assert!(store.conditionals_enabled());
}

#[tokio::test]
async fn a_store_that_dislikes_a_request_is_not_mistaken_for_one_without_conditionals() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"a task");
    server
        .mock("PUT", manifest_path(&key).as_str())
        .with_status(400)
        .with_body(s3_error_body("InvalidRequest"))
        .create_async()
        .await;
    let store = test_store(&server);

    let error = store
        .put_action_manifest(&key, b"{}", None)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("InvalidRequest"));
    assert!(store.conditionals_enabled());
}

#[tokio::test]
async fn requiring_conditional_writes_refuses_a_store_without_them() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"a task");
    server
        .mock("PUT", manifest_path(&key).as_str())
        .with_status(501)
        .with_body(s3_error_body("NotImplemented"))
        .create_async()
        .await;
    let mut settings = config(&server);
    settings.conditional_writes = S3ConditionalWrites::Required;

    let error = S3RemoteCache::new(settings)
        .unwrap()
        .put_action_manifest(&key, b"{}", None)
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("conditional writes are required")
    );
}

#[tokio::test]
async fn a_reachable_bucket_passes_the_connection_probe() {
    let mut server = mockito::Server::new_async().await;
    let request = server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .with_status(404)
        .expect(1)
        .create_async()
        .await;

    // A bucket that answers at all has proved the endpoint, the credentials,
    // and its own existence. Whether this key is present says nothing.
    test_store(&server).check_connection().await.unwrap();

    request.assert_async().await;
}

#[tokio::test]
async fn connection_probe_waits_for_retry_after_before_retrying() {
    let mut server = mockito::Server::new_async().await;
    let path = "/cache-bucket/acme/v1/connectivity-probe";
    let throttled = server
        .mock("GET", path)
        .with_status(503)
        .with_body(s3_error_body("SlowDown"))
        .with_header("Retry-After", "1")
        .expect(1)
        .create_async()
        .await;
    let reachable = server
        .mock("GET", path)
        .with_status(404)
        .expect(1)
        .create_async()
        .await;

    let store = test_store_with(&server, Duration::from_secs(1), 1);
    let start = Instant::now();
    store.check_connection().await.unwrap();

    assert!(start.elapsed() >= Duration::from_secs(1));
    throttled.assert_async().await;
    reachable.assert_async().await;
}

#[test]
fn retry_after_accepts_http_dates_and_ignores_invalid_values() {
    let now = httpdate::parse_http_date("Sun, 06 Nov 1994 08:50:00 GMT").unwrap();
    assert_eq!(
        parse_retry_after("Sun, 06 Nov 1994 08:51:00 GMT", now),
        Some(Duration::from_secs(60))
    );
    assert_eq!(parse_retry_after("60", now), Some(Duration::from_secs(60)));

    for value in [
        "",
        "-1",
        "+1",
        "1.5",
        "soon",
        "Sun, 06 Nov 1994 08:49:37 GMT",
    ] {
        assert_eq!(parse_retry_after(value, now), None, "{value}");
    }
}

#[tokio::test]
async fn rejected_credentials_are_named_in_the_connection_probe() {
    let mut server = mockito::Server::new_async().await;
    server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .with_status(403)
        .with_body(s3_error_body("SignatureDoesNotMatch"))
        .create_async()
        .await;

    let error = test_store(&server).check_connection().await.unwrap_err();

    assert!(error.to_string().contains("AWS_ACCESS_KEY_ID"));
}

#[tokio::test]
async fn a_least_privilege_policy_still_passes_the_connection_probe() {
    let mut server = mockito::Server::new_async().await;
    // Without s3:ListBucket, S3 refuses a read of an absent object rather than
    // reporting it absent -- and the probe key is never written. A working
    // configuration must not be reported as broken credentials.
    server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .with_status(403)
        .with_body(s3_error_body("AccessDenied"))
        .create_async()
        .await;

    test_store(&server).check_connection().await.unwrap();
}

#[tokio::test]
async fn a_refused_read_is_a_miss_rather_than_a_failed_build() {
    let mut server = mockito::Server::new_async().await;
    let action = CacheDigest::blake3(b"an action");
    let path = format!(
        "/cache-bucket/acme/v1/action-results/blake3/{}/{}",
        action.hash, action.size
    );
    server
        .mock("GET", path.as_str())
        .with_status(403)
        .with_body(s3_error_body("AccessDenied"))
        .create_async()
        .await;

    // Every cold lookup under a least-privilege policy arrives this way, so
    // reporting them as errors would make such a policy unusable.
    assert!(
        test_store(&server)
            .get_action_result(&action)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn credentials_s3_itself_rejected_are_not_mistaken_for_a_miss() {
    let mut server = mockito::Server::new_async().await;
    let action = CacheDigest::blake3(b"an action");
    let path = format!(
        "/cache-bucket/acme/v1/action-results/blake3/{}/{}",
        action.hash, action.size
    );
    server
        .mock("GET", path.as_str())
        .with_status(403)
        .with_body(s3_error_body("InvalidAccessKeyId"))
        .create_async()
        .await;

    // A request that never authenticated says nothing about the object, and
    // swallowing it would leave a permanently cold cache with no explanation.
    let error = test_store(&server)
        .get_action_result(&action)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("InvalidAccessKeyId"));
}

#[tokio::test]
async fn a_bucket_in_another_region_says_which_one() {
    let mut server = mockito::Server::new_async().await;
    server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .with_status(301)
        .with_header("x-amz-bucket-region", "eu-west-1")
        .create_async()
        .await;

    let error = test_store(&server).check_connection().await.unwrap_err();

    assert!(error.to_string().contains("eu-west-1"));
}

#[tokio::test]
async fn temporary_credentials_send_their_session_token() {
    let mut server = mockito::Server::new_async().await;
    let request = server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .match_header("x-amz-security-token", "session-token")
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let mut settings = config(&server);
    settings.credentials.as_mut().unwrap().session_token = Some("session-token".into());

    S3RemoteCache::new(settings)
        .unwrap()
        .check_connection()
        .await
        .unwrap();

    request.assert_async().await;
}

#[tokio::test]
async fn extensions_a_bucket_cannot_serve_report_themselves_absent() {
    let server = mockito::Server::new_async().await;
    let store = test_store(&server);
    let digest = CacheDigest::blake3(b"anything");
    let staging = tempfile::tempdir().unwrap();

    // Reporting absence is what routes the agent and the upload queue to the
    // per-object requests every version of the protocol has made.
    assert!(store.action_batch_limit().await.unwrap().is_none());
    assert!(store.blob_pack_upload_limits().await.unwrap().is_none());
    assert!(
        store
            .get_action_results(std::slice::from_ref(&digest))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_blob_pack(std::slice::from_ref(&digest), staging.path())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .put_blob_pack(&[BlobUpload {
                digest,
                source: BlobSource::Bytes(Vec::new()),
            }])
            .await
            .unwrap()
            .is_none()
    );

    // An empty request is answered rather than declined, matching the protocol
    // client, so a caller with nothing to do does not fall back for no reason.
    assert_eq!(
        store.get_action_results(&[]).await.unwrap(),
        Some(Vec::new())
    );
    assert!(store.put_blob_pack(&[]).await.unwrap().is_some());
}

#[test]
fn buckets_are_addressed_by_host_on_aws_and_by_path_elsewhere() {
    let addressed = |bucket: &str, endpoint: Option<&str>, force: Option<bool>| {
        base_url(&S3RemoteCacheConfig {
            bucket: bucket.into(),
            endpoint: endpoint.map(|endpoint| endpoint.parse().unwrap()),
            force_path_style: force,
            ..S3RemoteCacheConfig {
                bucket: bucket.into(),
                prefix: String::new(),
                namespace: "acme".into(),
                region: "us-west-2".into(),
                endpoint: None,
                force_path_style: None,
                conditional_writes: S3ConditionalWrites::Auto,
                compression: S3Compression::None,
                compression_level: DEFAULT_S3_COMPRESSION_LEVEL,
                credentials: Some(credentials()),
                connect_timeout: Duration::from_secs(1),
                read_timeout: Duration::from_secs(1),
                download_timeout: Duration::from_secs(1),
                retries: 0,
            }
        })
        .unwrap()
        .to_string()
    };

    assert_eq!(
        addressed("cache", None, None),
        "https://cache.s3.us-west-2.amazonaws.com/"
    );
    // A dot in the name is not covered by the wildcard certificate that makes
    // host addressing work, so such a bucket is addressed by path.
    assert_eq!(
        addressed("cache.example.com", None, None),
        "https://s3.us-west-2.amazonaws.com/cache.example.com/"
    );
    assert_eq!(
        addressed("cache", None, Some(true)),
        "https://s3.us-west-2.amazonaws.com/cache/"
    );
    assert_eq!(
        addressed("cache", Some("http://127.0.0.1:9000"), None),
        "http://127.0.0.1:9000/cache/"
    );
    assert_eq!(
        addressed(
            "cache",
            Some("https://account.r2.cloudflarestorage.com"),
            None
        ),
        "https://account.r2.cloudflarestorage.com/cache/"
    );
    assert_eq!(
        addressed("cache", Some("https://store.example.com"), Some(false)),
        "https://cache.store.example.com/"
    );
    // An endpoint's own path survives being addressed by host.
    assert_eq!(
        addressed("cache", Some("https://gateway.example.com/s3"), Some(false)),
        "https://cache.gateway.example.com/s3/"
    );
    assert_eq!(
        addressed("cache", Some("https://gateway.example.com/s3"), None),
        "https://gateway.example.com/s3/cache/"
    );
}

#[test]
fn keys_are_laid_out_under_the_prefix_namespace_and_layout_version() {
    let server = mockito::Server::new();
    let mut settings = config(&server);
    settings.prefix = "/teams/backend/".into();
    let store = S3RemoteCache::new(settings).unwrap();
    let digest = CacheDigest {
        algorithm: "blake3".into(),
        hash: "a".repeat(64),
        size: 7,
    };

    assert!(
        store
            .object_url(ObjectKind::Blob, &digest)
            .unwrap()
            .path()
            .ends_with(&format!(
                "/cache-bucket/teams/backend/acme/v1/blobs/blake3/{}/7",
                digest.hash
            ))
    );
}

#[test]
fn a_namespace_that_could_escape_its_prefix_is_refused() {
    let server = mockito::Server::new();
    let refused = |namespace: &str| {
        let mut settings = config(&server);
        settings.namespace = namespace.into();
        match S3RemoteCache::new(settings) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("namespace {namespace:?} should have been refused"),
        }
    };

    // The protocol carries the namespace in a header a server interprets. In a
    // bucket it is part of the key, so it has to stay inside its own prefix.
    assert!(refused("../other").contains("relative path segment"));
    assert!(refused("acme//backend").contains("empty path segment"));
    assert!(refused("/acme").contains("must not start or end with a slash"));
    assert!(refused("").contains("must not be empty"));
    assert!(refused("acme backend").contains("must use only letters"));
    // A namespace naming more than one level is ordinary and stays allowed.
    let mut settings = config(&server);
    settings.namespace = "acme/backend".into();
    assert!(S3RemoteCache::new(settings).map(drop).is_ok());
}

#[test]
fn error_codes_are_read_out_of_an_s3_error_document() {
    assert_eq!(error_code(&s3_error_body("NoSuchKey")), Some("NoSuchKey"));
    assert_eq!(error_code("not xml at all"), None);
    assert_eq!(error_code("<Error><Code></Code></Error>"), None);
    // A code at the very end of the document is still found: nothing may trim
    // the tail off a body before scanning it.
    assert_eq!(
        error_code("<Code>AccessDenied</Code>"),
        Some("AccessDenied")
    );
    assert_eq!(error_code(&"é".repeat(16 * 1024)), None);
}

/// The bucket backend reads `download_timeout` exactly as the protocol backend
/// does: a deadline for the whole download, not a budget each attempt gets
/// afresh. A `503` is what a store sends for a prefix under load and is
/// retryable, so four retries would otherwise sleep at least
/// 100ms + 500ms + 2s + 7.5s; returning well inside that shows the deadline cut
/// the retry loop short instead of restarting with every attempt.
#[tokio::test]
async fn blob_download_timeout_spans_retries_rather_than_one_attempt() {
    let mut server = mockito::Server::new_async().await;
    let digest = CacheDigest::blake3(b"retried blob");
    let request = server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(503)
        .with_body(s3_error_body("SlowDown"))
        .expect_at_least(1)
        .create_async()
        .await;
    let store = test_store_with(&server, Duration::from_millis(200), 4);
    let staging = tempfile::tempdir().unwrap();

    let started = Instant::now();
    let error = store
        .get_blob_file(&digest, staging.path())
        .await
        .err()
        .unwrap();
    let elapsed = started.elapsed();

    assert!(
        error
            .to_string()
            .contains("exceeded its 200ms budget across all attempts"),
        "{error}"
    );
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
    request.assert_async().await;
}

/// The control for the test above: the same store, given a budget large enough
/// to cover the whole retry loop, spends every retry and fails with the store's
/// own error rather than a timeout.
#[tokio::test]
async fn transient_failures_exhaust_retries_within_a_generous_deadline() {
    let mut server = mockito::Server::new_async().await;
    let digest = CacheDigest::blake3(b"retried blob");
    let request = server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(503)
        .with_body(s3_error_body("SlowDown"))
        .expect(2)
        .create_async()
        .await;
    let store = test_store_with(&server, Duration::from_secs(30), 1);
    let staging = tempfile::tempdir().unwrap();

    let error = store
        .get_blob_file(&digest, staging.path())
        .await
        .err()
        .unwrap();

    assert!(!error.to_string().contains("budget"), "{error}");
    request.assert_async().await;
}

/// A metadata service double whose role credentials stay valid for centuries.
/// The second value is the credentials lookup, which should happen once.
async fn metadata_service() -> (mockito::ServerGuard, mockito::Mock) {
    let mut server = mockito::Server::new_async().await;
    server
        .mock("PUT", "/latest/api/token")
        .with_body("session-token")
        .create_async()
        .await;
    server
        .mock("GET", "/latest/meta-data/iam/security-credentials/")
        .with_body("build-runner")
        .create_async()
        .await;
    let lookup = server
        .mock(
            "GET",
            "/latest/meta-data/iam/security-credentials/build-runner",
        )
        .with_body(
            r#"{"Code":"Success","AccessKeyId":"ASIARENEWED","SecretAccessKey":"renewed-secret","Token":"renewed-token","Expiration":"2999-01-01T00:00:00Z"}"#,
        )
        .expect(1)
        .create_async()
        .await;
    (server, lookup)
}

fn signed_with(access_key_id: &str) -> mockito::Matcher {
    mockito::Matcher::Regex(format!("Credential={access_key_id}/"))
}

/// The instance role credentials the store currently signs with.
async fn signing_key(store: &S3RemoteCache) -> String {
    store.credentials.current().await.unwrap().access_key_id
}

/// Wait for something a background renewal does, which no request waits for.
async fn eventually(mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the background renewal did not finish");
}

#[tokio::test]
async fn lapsed_instance_role_credentials_are_renewed_before_signing() {
    let (metadata, lookup) = metadata_service().await;
    let mut server = mockito::Server::new_async().await;
    let request = server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .match_header("authorization", signed_with("ASIARENEWED"))
        .match_header("x-amz-security-token", "renewed-token")
        .with_status(200)
        .expect(2)
        .create_async()
        .await;
    // Already expired: nothing valid is left to sign with, so the first
    // request waits for the renewal.
    let expires_at = SystemTime::now() - Duration::from_secs(1);
    let store = test_store(&server).with_instance_role(
        InstanceRoleCredentials::new(metadata.url().parse().unwrap()).unwrap(),
        expires_at,
    );

    store.check_connection().await.unwrap();
    // The renewed credentials are good for far longer, so no second lookup.
    store.check_connection().await.unwrap();

    request.assert_async().await;
    lookup.assert_async().await;
}

#[tokio::test]
async fn credentials_inside_the_renewal_margin_are_renewed_in_the_background() {
    let (metadata, lookup) = metadata_service().await;
    let mut server = mockito::Server::new_async().await;
    let request = server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .match_header("authorization", signed_with("AKIDEXAMPLE"))
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let store = test_store(&server).with_instance_role(
        InstanceRoleCredentials::new(metadata.url().parse().unwrap()).unwrap(),
        SystemTime::now() + Duration::from_secs(60),
    );

    // Still valid, so this request signs with what is held.
    store.check_connection().await.unwrap();
    request.assert_async().await;

    eventually(async || lookup.matched_async().await).await;
    eventually(async || signing_key(&store).await == "ASIARENEWED").await;
}

#[tokio::test]
async fn a_metadata_service_that_hangs_does_not_stall_requests() {
    // Accepts connections and never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let held = tokio::spawn(async move {
        let mut connections = Vec::new();
        while let Ok((connection, _)) = listener.accept().await {
            connections.push(connection);
        }
    });
    let mut server = mockito::Server::new_async().await;
    let request = server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .match_header("authorization", signed_with("AKIDEXAMPLE"))
        .with_status(200)
        .expect(3)
        .create_async()
        .await;
    let store = test_store(&server).with_instance_role(
        InstanceRoleCredentials::new(format!("http://{address}").parse().unwrap()).unwrap(),
        SystemTime::now() + Duration::from_secs(60),
    );

    let started = Instant::now();
    for _ in 0..3 {
        store.check_connection().await.unwrap();
    }
    held.abort();

    // A lookup takes seconds to give up on a service like this one.
    assert!(started.elapsed() < Duration::from_millis(900));
    request.assert_async().await;
}

#[tokio::test]
async fn credentials_with_time_left_are_not_renewed() {
    let mut metadata = mockito::Server::new_async().await;
    let lookup = metadata
        .mock("PUT", "/latest/api/token")
        .expect(0)
        .create_async()
        .await;
    let mut server = mockito::Server::new_async().await;
    let request = server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .match_header("authorization", signed_with("AKIDEXAMPLE"))
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let store = test_store(&server).with_instance_role(
        InstanceRoleCredentials::new(metadata.url().parse().unwrap()).unwrap(),
        SystemTime::now() + Duration::from_secs(3_600),
    );

    store.check_connection().await.unwrap();

    request.assert_async().await;
    lookup.assert_async().await;
}

#[tokio::test]
async fn a_failed_renewal_keeps_the_current_credentials_and_backs_off() {
    let mut metadata = mockito::Server::new_async().await;
    // The lookup itself retries a failing service before giving up.
    let lookup = metadata
        .mock("PUT", "/latest/api/token")
        .with_status(500)
        .expect(3)
        .create_async()
        .await;
    let mut server = mockito::Server::new_async().await;
    let request = server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .match_header("authorization", signed_with("AKIDEXAMPLE"))
        .with_status(200)
        .expect(4)
        .create_async()
        .await;
    let store = test_store(&server).with_instance_role(
        InstanceRoleCredentials::new(metadata.url().parse().unwrap()).unwrap(),
        SystemTime::now() + Duration::from_secs(60),
    );

    for _ in 0..3 {
        store.check_connection().await.unwrap();
    }
    eventually(async || lookup.matched_async().await).await;
    // Once the failed renewal is over, the service is left alone for a while.
    eventually(async || {
        let CredentialSource::InstanceRole(role) = &store.credentials else {
            unreachable!()
        };
        role.state.lock().unwrap().retry_at.is_some()
    })
    .await;
    store.check_connection().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    request.assert_async().await;
    lookup.assert_async().await;
}

#[tokio::test]
async fn rejected_credentials_name_where_they_came_from() {
    let mut server = mockito::Server::new_async().await;
    server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .with_status(403)
        .with_body(s3_error_body("InvalidAccessKeyId"))
        .create_async()
        .await;

    let from_environment = test_store(&server)
        .check_connection()
        .await
        .unwrap_err()
        .to_string();
    assert!(
        from_environment.contains("AWS_ACCESS_KEY_ID"),
        "{from_environment}"
    );

    let (metadata, _) = metadata_service().await;
    let from_role = test_store(&server)
        .with_instance_role(
            InstanceRoleCredentials::new(metadata.url().parse().unwrap()).unwrap(),
            SystemTime::now() + Duration::from_secs(3_600),
        )
        .check_connection()
        .await
        .unwrap_err()
        .to_string();
    assert!(from_role.contains("instance role"), "{from_role}");
    assert!(!from_role.contains("AWS_ACCESS_KEY_ID"), "{from_role}");
}

#[tokio::test]
async fn bad_request_token_errors_are_rejected_with_environment_hint() {
    for code in ["ExpiredToken", "TokenRefreshRequired", "InvalidToken"] {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
            .with_status(400)
            .with_body(s3_error_body(code))
            .create_async()
            .await;
        let error = test_store(&server)
            .check_connection()
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(code), "{code}: {error}");
        assert!(error.contains("AWS_ACCESS_KEY_ID"), "{code}: {error}");
    }
}

#[tokio::test]
async fn unrelated_bad_request_fails_the_connection_probe_without_a_credential_hint() {
    let mut server = mockito::Server::new_async().await;
    server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .with_status(400)
        .with_body(s3_error_body("InvalidRequest"))
        .create_async()
        .await;

    let error = test_store(&server)
        .check_connection()
        .await
        .unwrap_err()
        .to_string();

    assert!(error.contains("failed to connect to"), "{error}");
    assert!(error.contains("400"), "{error}");
    assert!(error.contains("InvalidRequest"), "{error}");
    assert!(!error.contains("rejected these credentials"), "{error}");
    assert!(!error.contains("AWS_ACCESS_KEY_ID"), "{error}");
}

#[tokio::test]
async fn expired_role_credentials_name_renewal_and_clocks_not_permissions() {
    for status in [400, 403] {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
            .with_status(status)
            .with_body(s3_error_body("ExpiredToken"))
            .create_async()
            .await;
        let (metadata, _) = metadata_service().await;
        let store = test_store(&server).with_instance_role(
            InstanceRoleCredentials::new(metadata.url().parse().unwrap()).unwrap(),
            SystemTime::now() + Duration::from_secs(3_600),
        );

        let error = store.check_connection().await.unwrap_err().to_string();

        // The message must not depend on the credentials held now, which a
        // renewal may have replaced since the rejected request was signed.
        assert!(error.contains("renewal warning"), "{status}: {error}");
        assert!(error.contains("clocks"), "{status}: {error}");
        assert!(!error.contains("permissions"), "{status}: {error}");
    }
}

#[tokio::test]
async fn renewal_resumes_once_the_backoff_ends() {
    let mut metadata = mockito::Server::new_async().await;
    let failing = metadata
        .mock("PUT", "/latest/api/token")
        .with_status(500)
        .expect(3)
        .create_async()
        .await;
    metadata
        .mock("PUT", "/latest/api/token")
        .with_body("session-token")
        .create_async()
        .await;
    metadata
        .mock("GET", "/latest/meta-data/iam/security-credentials/")
        .with_body("build-runner")
        .create_async()
        .await;
    metadata
        .mock(
            "GET",
            "/latest/meta-data/iam/security-credentials/build-runner",
        )
        .with_body(
            r#"{"Code":"Success","AccessKeyId":"ASIARENEWED","SecretAccessKey":"renewed-secret","Token":"renewed-token","Expiration":"2999-01-01T00:00:00Z"}"#,
        )
        .create_async()
        .await;
    let server = mockito::Server::new_async().await;
    let store = test_store(&server).with_instance_role(
        InstanceRoleCredentials::new(metadata.url().parse().unwrap()).unwrap(),
        SystemTime::now() + Duration::from_secs(60),
    );
    let CredentialSource::InstanceRole(role) = &store.credentials else {
        unreachable!()
    };

    // The first renewal fails and starts the backoff.
    assert_eq!(signing_key(&store).await, "AKIDEXAMPLE");
    eventually(async || failing.matched_async().await).await;
    eventually(async || {
        !role.renewing.load(Ordering::Acquire) && role.state.lock().unwrap().retry_at.is_some()
    })
    .await;
    // During the backoff nothing is asked, so the failed set is still held.
    assert_eq!(signing_key(&store).await, "AKIDEXAMPLE");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(signing_key(&store).await, "AKIDEXAMPLE");

    // Once the backoff has passed, the next request renews again.
    role.state.lock().unwrap().retry_at = Some(Instant::now());
    signing_key(&store).await;
    eventually(async || signing_key(&store).await == "ASIARENEWED").await;
}

#[tokio::test]
async fn a_failed_manifest_refresh_is_not_retried_again() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"a task");
    let never = server
        .mock("PUT", manifest_path(&key).as_str())
        .expect(0)
        .create_async()
        .await;
    let store = test_store_with(&server, Duration::from_secs(1), 3);
    let attempts = std::sync::atomic::AtomicUsize::new(0);

    // The refresh retries its own read. A failure that survives that must not
    // start the read over once per remaining PUT retry.
    let error = store
        .put_action_manifest_unconditionally(&key, || async {
            attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Err(jdx_err::Report::new(TransientRequest::Other(
                "refresh timed out",
            )))
        })
        .await
        .unwrap_err();

    assert!(error.to_string().contains("refresh timed out"));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);
    never.assert_async().await;
    assert!(store.conditionals_enabled());
}

/// A store whose endpoint is not running.
fn refusing_store(retries: i64) -> S3RemoteCache {
    S3RemoteCache::new(S3RemoteCacheConfig {
        bucket: "cache-bucket".into(),
        prefix: String::new(),
        namespace: "acme".into(),
        region: "us-east-1".into(),
        endpoint: Some(crate::reachability::tests::refusing_url()),
        force_path_style: None,
        conditional_writes: S3ConditionalWrites::Auto,
        compression: S3Compression::None,
        compression_level: DEFAULT_S3_COMPRESSION_LEVEL,
        credentials: Some(credentials()),
        connect_timeout: Duration::from_secs(1),
        read_timeout: Duration::from_secs(1),
        download_timeout: Duration::from_secs(1),
        retries,
    })
    .unwrap()
}

/// The S3 side of `a_cache_server_whose_connections_hang_stops_being_asked`.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_endpoint_whose_connections_hang_stops_being_asked() {
    let timeout = Duration::from_millis(300);
    let store = S3RemoteCache::new(S3RemoteCacheConfig {
        bucket: "cache-bucket".into(),
        prefix: String::new(),
        namespace: "acme".into(),
        region: "us-east-1".into(),
        endpoint: Some(crate::reachability::tests::hanging_url().await),
        force_path_style: None,
        conditional_writes: S3ConditionalWrites::Auto,
        compression: S3Compression::None,
        compression_level: DEFAULT_S3_COMPRESSION_LEVEL,
        credentials: Some(credentials()),
        connect_timeout: timeout,
        read_timeout: timeout,
        download_timeout: Duration::from_secs(1),
        retries: 0,
    })
    .unwrap();
    let action = CacheDigest::blake3(b"an action nobody can serve");

    for _ in 0..2 {
        let error = store.get_action_result(&action).await.unwrap_err();
        assert!(!is_remote_unreachable(&error), "{error:#}");
    }
    let error = store.get_action_result(&action).await.unwrap_err();
    assert!(is_remote_unreachable(&error), "{error:#}");
    assert!(store.is_unreachable());
}

#[tokio::test]
async fn an_endpoint_that_refuses_connections_stops_being_asked() {
    let store = refusing_store(0);
    let action = CacheDigest::blake3(b"an action nobody can serve");

    // Without retries each lookup is one connection. Two refusals are still
    // two failed requests; the third is an outage.
    for _ in 0..2 {
        let error = store.get_action_result(&action).await.unwrap_err();
        assert!(!is_remote_unreachable(&error), "{error:#}");
        assert!(!store.is_unreachable());
    }
    let error = store.get_action_result(&action).await.unwrap_err();
    assert!(is_remote_unreachable(&error), "{error:#}");
    assert!(store.is_unreachable());

    // From here every kind of request is turned away before it is sent.
    let error = store.get_action_result(&action).await.unwrap_err();
    assert!(is_remote_unreachable(&error), "{error:#}");
    let error = store
        .put_blob(&BlobUpload {
            digest: action.clone(),
            source: BlobSource::Bytes(b"an action nobody can serve".to_vec()),
        })
        .await
        .unwrap_err();
    assert!(is_remote_unreachable(&error), "{error:#}");
    let error = store.check_connection().await.unwrap_err();
    assert!(is_remote_unreachable(&error), "{error:#}");
}

#[tokio::test]
async fn one_lookup_s_retries_are_enough_to_find_the_outage() {
    // The first request of a build meets a dead endpoint with its retries
    // still to spend. The third refused connection ends them.
    let store = refusing_store(5);
    let action = CacheDigest::blake3(b"an action nobody can serve");

    let error = store.get_action_result(&action).await.unwrap_err();

    assert!(is_remote_unreachable(&error), "{error:#}");
    assert!(store.is_unreachable());
}

#[tokio::test]
async fn a_store_that_answers_with_misses_and_errors_stays_reachable() {
    let mut server = mockito::Server::new_async().await;
    let missing = CacheDigest::blake3(b"a miss");
    let failing = CacheDigest::blake3(b"a server error");
    let path = |action: &CacheDigest| {
        format!(
            "/cache-bucket/acme/v1/action-results/blake3/{}/{}",
            action.hash, action.size
        )
    };
    server
        .mock("GET", path(&missing).as_str())
        .with_status(404)
        .with_body(s3_error_body("NoSuchKey"))
        .create_async()
        .await;
    server
        .mock("GET", path(&failing).as_str())
        .with_status(503)
        .with_body(s3_error_body("SlowDown"))
        .create_async()
        .await;
    let store = test_store(&server);

    for _ in 0..5 {
        assert!(store.get_action_result(&missing).await.unwrap().is_none());
        assert!(store.get_action_result(&failing).await.is_err());
    }

    assert!(!store.is_unreachable());
}

#[tokio::test]
async fn a_skipped_request_does_not_renew_its_credentials() {
    let mut metadata = mockito::Server::new_async().await;
    let lookup = metadata
        .mock("PUT", "/latest/api/token")
        .expect(0)
        .create_async()
        .await;
    let store = refusing_store(0).with_instance_role(
        InstanceRoleCredentials::new(metadata.url().parse().unwrap()).unwrap(),
        SystemTime::now() + Duration::from_secs(3_600),
    );
    let action = CacheDigest::blake3(b"an action nobody can serve");
    for _ in 0..3 {
        assert!(store.get_action_result(&action).await.is_err());
    }
    assert!(store.is_unreachable());

    // The credentials run out during the outage. A request that is not going
    // to be sent has no use for new ones.
    {
        let CredentialSource::InstanceRole(role) = &store.credentials else {
            unreachable!()
        };
        role.state.lock().unwrap().expires_at = SystemTime::now();
    }
    let error = store.get_action_result(&action).await.unwrap_err();
    assert!(is_remote_unreachable(&error), "{error:#}");

    lookup.assert_async().await;
}

#[tokio::test]
async fn a_slow_upload_to_a_bucket_outlasts_the_read_timeout() {
    let mockito = mockito::Server::new_async().await;
    let read_timeout = Duration::from_secs(2);
    let store = S3RemoteCache::new(S3RemoteCacheConfig {
        endpoint: Some(crate::upload_timer::test_server::upload_server(
            crate::upload_timer::test_server::OnUpload::Pace(Duration::from_millis(100)),
        )),
        read_timeout,
        ..config(&mockito)
    })
    .unwrap();
    let payload = vec![7; 48 * 1024 * 1024];
    let started_at = Instant::now();

    store
        .put_blob(&BlobUpload {
            digest: CacheDigest::blake3(&payload),
            source: BlobSource::Bytes(payload),
        })
        .await
        .unwrap();

    assert!(started_at.elapsed() > read_timeout);
}

#[tokio::test]
async fn a_bucket_rejection_whose_body_stalls_keeps_its_status() {
    let mockito = mockito::Server::new_async().await;
    let store = S3RemoteCache::new(S3RemoteCacheConfig {
        endpoint: Some(crate::upload_timer::test_server::upload_server(
            crate::upload_timer::test_server::OnUpload::RejectWithoutBody,
        )),
        ..config(&mockito)
    })
    .unwrap();
    let payload = b"refused".to_vec();

    let error = store
        .put_blob(&BlobUpload {
            digest: CacheDigest::blake3(&payload),
            source: BlobSource::Bytes(payload),
        })
        .await
        .unwrap_err();

    assert!(!is_transient(&error), "{error:?}");
    assert!(error.to_string().contains("403"), "{error:?}");
}

#[tokio::test]
async fn stops_reading_once_failed_reads_exhaust_the_stall_budget() {
    let mut server = mockito::Server::new_async().await;
    let digest = CacheDigest::blake3(b"unavailable blob");
    // `expect(1)` is the assertion: the second read must not reach the store.
    // Without a stall budget every object pays the download deadline again, so
    // a store that keeps failing can outlast the build it is meant to speed up.
    let request = server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(503)
        .with_body(s3_error_body("ServiceUnavailable"))
        .expect(1)
        .create_async()
        .await;
    let mut store = test_store(&server);
    store.set_read_stall_budget(Duration::from_nanos(1));
    let staging = tempfile::tempdir().unwrap();

    let _ = store
        .get_blob_file(&digest, staging.path())
        .await
        .expect_err("the first read fails against a 503");
    let error = store
        .get_blob_file(&digest, staging.path())
        .await
        .expect_err("the second read is abandoned rather than attempted");

    assert!(
        error.to_string().contains("reads were abandoned"),
        "{error}"
    );
    request.assert_async().await;
}

#[tokio::test]
async fn stops_uploading_once_failed_uploads_exhaust_the_stall_budget() {
    let mut server = mockito::Server::new_async().await;
    let first = CacheDigest::blake3(b"first upload");
    let second = CacheDigest::blake3(b"second upload");
    // `expect(1)` is the assertion: once the first upload has spent the budget
    // the second must not reach the store.
    let request = server
        .mock("PUT", blob_path(&first).as_str())
        .with_status(503)
        .with_body(s3_error_body("ServiceUnavailable"))
        .expect(1)
        .create_async()
        .await;
    let mut store = test_store(&server);
    store.set_write_stall_budget(Duration::from_nanos(1));
    let upload = |digest: &CacheDigest, bytes: &[u8]| BlobUpload {
        digest: digest.clone(),
        source: BlobSource::Bytes(bytes.to_vec()),
    };

    let _ = store
        .put_blob(&upload(&first, b"first upload"))
        .await
        .expect_err("the first upload fails against a 503");
    assert!(store.writes_abandoned());
    let error = store
        .put_blob(&upload(&second, b"second upload"))
        .await
        .expect_err("the second upload is abandoned rather than attempted");

    assert!(
        error.to_string().contains("uploads were abandoned"),
        "{error}"
    );
    // Action results and manifests are uploads too, and stop with the blobs.
    let action = RemoteActionResult {
        action: CacheDigest::blake3(b"action"),
        metadata: None,
        output_root: None,
        version: 1,
    };
    let error = store
        .put_action_result(&action)
        .await
        .expect_err("the action result is abandoned rather than attempted");
    assert!(
        error.to_string().contains("uploads were abandoned"),
        "{error}"
    );
    request.assert_async().await;
}

#[tokio::test]
async fn rejected_uploads_do_not_spend_the_upload_stall_budget() {
    let mut server = mockito::Server::new_async().await;
    let digest = CacheDigest::blake3(b"rejected upload");
    let request = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(403)
        .with_body(s3_error_body("AccessDenied"))
        .expect(2)
        .create_async()
        .await;
    let mut store = test_store(&server);
    store.set_write_stall_budget(Duration::from_nanos(1));
    let upload = BlobUpload {
        digest: digest.clone(),
        source: BlobSource::Bytes(b"rejected upload".to_vec()),
    };

    for _ in 0..2 {
        let _ = store
            .put_blob(&upload)
            .await
            .expect_err("a 403 fails the upload");
    }

    assert!(!store.writes_abandoned());
    request.assert_async().await;
}

#[tokio::test]
async fn conflicting_writes_do_not_spend_the_upload_stall_budget() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"contended object";
    let digest = CacheDigest::blake3(contents);
    // Another writer winning the race on a shared bucket says nothing about the
    // store's health, so the retry must still be sent under a spent-at-once
    // budget.
    let conflict = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(409)
        .with_body(s3_error_body("ConditionalRequestConflict"))
        .expect(1)
        .create_async()
        .await;
    let stored = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let mut store = test_store_with(&server, Duration::from_secs(1), 1);
    store.set_write_stall_budget(Duration::from_nanos(1));

    store
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();

    assert!(!store.writes_abandoned());
    conflict.assert_async().await;
    stored.assert_async().await;
}

#[tokio::test]
async fn a_requested_wait_longer_than_the_upload_budget_spends_it_at_once() {
    let mut server = mockito::Server::new_async().await;
    let digest = CacheDigest::blake3(b"throttled upload");
    // The retry loop honours `Retry-After`, so without charging the wait a
    // store asking for an hour would hold the build open for that hour on
    // every upload, however little the failed attempts themselves took.
    let request = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(503)
        .with_header("retry-after", "3600")
        .with_body(s3_error_body("SlowDown"))
        .expect(1)
        .create_async()
        .await;
    let mut store = test_store_with(&server, Duration::from_secs(1), 3);
    store.set_write_stall_budget(Duration::from_secs(30));

    let error = tokio::time::timeout(
        Duration::from_secs(10),
        store.put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(b"throttled upload".to_vec()),
        }),
    )
    .await
    .expect("the upload gives up instead of sleeping out the requested wait")
    .expect_err("the upload is abandoned");

    assert!(
        error.to_string().contains("uploads were abandoned"),
        "{error}"
    );
    assert!(store.writes_abandoned());
    request.assert_async().await;
}

#[tokio::test]
async fn a_requested_wait_with_no_retry_left_does_not_spend_the_upload_budget() {
    let mut server = mockito::Server::new_async().await;
    let digest = CacheDigest::blake3(b"last attempt");
    // With no retry left the wait is never slept out, so one quick refusal
    // must not stop every later upload in the build.
    let request = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(503)
        .with_header("retry-after", "3600")
        .with_body(s3_error_body("SlowDown"))
        .expect(1)
        .create_async()
        .await;
    let mut store = test_store_with(&server, Duration::from_secs(1), 0);
    store.set_write_stall_budget(Duration::from_secs(30));

    let error = store
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(b"last attempt".to_vec()),
        })
        .await
        .expect_err("the upload fails against a 503");

    assert!(!error.to_string().contains("abandoned"), "{error}");
    assert!(!store.writes_abandoned());
    request.assert_async().await;
}

#[tokio::test]
async fn a_manifest_refresh_is_not_charged_to_the_upload_budget() {
    let mut server = mockito::Server::new_async().await;
    let key = CacheDigest::blake3(b"refreshed manifest");
    let request = server
        .mock("PUT", manifest_path(&key).as_str())
        .with_status(503)
        .with_body(s3_error_body("ServiceUnavailable"))
        .expect(1)
        .create_async()
        .await;
    let mut store = test_store(&server);
    store.set_write_stall_budget(Duration::from_millis(200));

    // The refresh is a read that may itself wait on retries. Only the PUT
    // after it is an upload, so a slow refresh followed by a quick failure
    // must leave the budget unspent.
    let error = store
        .put_action_manifest_unconditionally(&key, || async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            Ok(b"{}".to_vec())
        })
        .await
        .expect_err("the PUT fails against a 503");

    assert!(!error.to_string().contains("abandoned"), "{error}");
    assert!(!store.writes_abandoned());
    request.assert_async().await;
}

/// A blob the store already holds, last written `age` before the store's clock.
/// Returns the digest and the refused create-only write and `HEAD` mocks.
async fn held_blob(
    server: &mut mockito::ServerGuard,
    contents: &[u8],
    age: Duration,
) -> (CacheDigest, mockito::Mock, mockito::Mock) {
    let digest = CacheDigest::blake3(contents);
    let now = SystemTime::now();
    let create = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("if-none-match", "*")
        .with_status(412)
        .with_body(s3_error_body("PreconditionFailed"))
        .expect(1)
        .create_async()
        .await;
    let head = server
        .mock("HEAD", blob_path(&digest).as_str())
        .with_status(200)
        .with_header("date", &httpdate::fmt_http_date(now))
        .with_header("last-modified", &httpdate::fmt_http_date(now - age))
        .expect(1)
        .create_async()
        .await;
    (digest, create, head)
}

#[tokio::test]
async fn an_old_blob_the_store_holds_is_written_again() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"shared by many results";
    let (digest, create, head) = held_blob(&mut server, contents, BLOB_RENEWAL_AGE * 2).await;
    let rewrite = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("if-none-match", mockito::Matcher::Missing)
        .match_body(contents.to_vec())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;

    test_store(&server)
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();

    create.assert_async().await;
    head.assert_async().await;
    rewrite.assert_async().await;
}

#[tokio::test]
async fn an_old_blob_backed_by_a_file_is_written_again_from_it() {
    let mut server = mockito::Server::new_async().await;
    let contents = vec![b'r'; 128 * 1024];
    let (digest, _create, _head) = held_blob(&mut server, &contents, BLOB_RENEWAL_AGE * 2).await;
    let rewrite = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("if-none-match", mockito::Matcher::Missing)
        .match_header("content-length", contents.len().to_string().as_str())
        .match_body(contents.clone())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("blob");
    fs::write(&path, &contents).unwrap();

    test_store(&server)
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Path(path),
        })
        .await
        .unwrap();

    rewrite.assert_async().await;
}

#[tokio::test]
async fn a_recently_written_blob_is_left_alone() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"written a moment ago";
    let (digest, _create, head) = held_blob(&mut server, contents, BLOB_RENEWAL_AGE / 2).await;
    let rewrite = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("if-none-match", mockito::Matcher::Missing)
        .expect(0)
        .create_async()
        .await;

    test_store(&server)
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();

    head.assert_async().await;
    rewrite.assert_async().await;
}

#[tokio::test]
async fn a_refused_rewrite_leaves_the_blob_stored() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"may only be written once";
    let (digest, _create, _head) = held_blob(&mut server, contents, BLOB_RENEWAL_AGE * 2).await;
    let rewrite = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("if-none-match", mockito::Matcher::Missing)
        .with_status(403)
        .with_body(s3_error_body("AccessDenied"))
        .expect(1)
        .create_async()
        .await;

    test_store(&server)
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();

    rewrite.assert_async().await;
}

#[tokio::test]
async fn a_download_of_an_expired_blob_says_it_is_absent() {
    let mut server = mockito::Server::new_async().await;
    let digest = CacheDigest::blake3(b"expired");
    server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(404)
        .with_body(s3_error_body("NoSuchKey"))
        .create_async()
        .await;
    let staging = tempfile::tempdir().unwrap();

    let error = test_store(&server)
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap_err();

    assert!(
        error.downcast_ref::<RemoteBlobAbsent>().is_some(),
        "{error:#}"
    );
}

#[tokio::test]
async fn a_renewal_the_store_cannot_answer_is_charged_to_the_upload_budget() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"held by a struggling bucket";
    let digest = CacheDigest::blake3(contents);
    server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(412)
        .with_body(s3_error_body("PreconditionFailed"))
        .create_async()
        .await;
    server
        .mock("HEAD", blob_path(&digest).as_str())
        .with_status(503)
        .create_async()
        .await;
    let mut store = test_store(&server);
    store.set_write_stall_budget(Duration::from_nanos(1));

    store
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();

    assert!(store.writes_abandoned());
}

#[tokio::test]
async fn a_record_another_build_already_replaced_is_left_alone() {
    let mut server = mockito::Server::new_async().await;
    let action = CacheDigest::blake3(b"contended action");
    let record = |metadata: &[u8]| RemoteActionResult {
        action: action.clone(),
        metadata: Some(CacheDigest::blake3(metadata)),
        output_root: None,
        version: 1,
    };
    let path = format!(
        "/cache-bucket/acme/v1/action-results/{}/{}/{}",
        action.algorithm, action.hash, action.size
    );
    server
        .mock("GET", path.as_str())
        .with_status(200)
        .with_header("etag", "\"repaired\"")
        .with_body(serde_json::to_vec(&record(b"already repaired")).unwrap())
        .create_async()
        .await;
    let write = server
        .mock("PUT", path.as_str())
        .expect(0)
        .create_async()
        .await;

    test_store(&server)
        .replace_action_result(&record(b"rebuilt"), &[record(b"broken")])
        .await
        .unwrap();

    write.assert_async().await;
}

#[tokio::test]
async fn a_damaged_local_copy_never_overwrites_a_stored_blob() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"as it was published";
    let (digest, _create, _head) = held_blob(&mut server, contents, BLOB_RENEWAL_AGE * 2).await;
    let rewrite = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("if-none-match", mockito::Matcher::Missing)
        .expect(0)
        .create_async()
        .await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("blob");
    fs::write(&path, b"as it is damaged now").unwrap();

    test_store(&server)
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Path(path),
        })
        .await
        .unwrap();

    rewrite.assert_async().await;
}

#[tokio::test]
async fn a_blob_that_expired_and_cannot_be_stored_again_is_not_published() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"gone between two requests";
    let digest = CacheDigest::blake3(contents);
    let found = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(412)
        .with_body(s3_error_body("PreconditionFailed"))
        .expect(1)
        .create_async()
        .await;
    let refused = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("if-none-match", "*")
        .with_status(503)
        .expect(1)
        .create_async()
        .await;
    server
        .mock("HEAD", blob_path(&digest).as_str())
        .with_status(404)
        .create_async()
        .await;

    let upload = BlobUpload {
        digest,
        source: BlobSource::Bytes(contents.to_vec()),
    };
    assert!(test_store(&server).put_blob(&upload).await.is_err());

    found.assert_async().await;
    refused.assert_async().await;
}

/// Match a zstd upload by what it decodes to, not by its exact bytes.
///
/// Streaming a file through the zstd encoder does not always frame its blocks
/// the same way: depending on how the reads of the file are split, the last
/// block of data is sometimes followed by an empty final block. Both are valid
/// frames of the same contents, so a test that compares compressed bytes fails
/// at random. The request must still declare the length it sends, and the body
/// must actually be compressed.
fn zstd_body_decoding_to(contents: Vec<u8>) -> impl Fn(&mockito::Request) -> bool + Send + Sync {
    move |request| {
        let Ok(body) = request.body() else {
            return false;
        };
        let declared = request
            .header("content-length")
            .first()
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok());
        declared == Some(body.len())
            && body.len() < contents.len()
            && zstd::decode_all(body.as_slice()).is_ok_and(|decoded| decoded == contents)
    }
}

fn zstd_store(server: &mockito::ServerGuard, level: i32) -> S3RemoteCache {
    S3RemoteCache::new(S3RemoteCacheConfig {
        compression: S3Compression::Zstd,
        compression_level: level,
        ..config(server)
    })
    .unwrap()
}

#[test]
fn s3_compression_level_is_validated_on_construction() {
    let server = mockito::Server::new();
    for invalid in [0, -1, 23, 100] {
        let error = match S3RemoteCache::new(S3RemoteCacheConfig {
            compression: S3Compression::Zstd,
            compression_level: invalid,
            ..config(&server)
        }) {
            Ok(_) => panic!("expected level {invalid} to be rejected"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("compression level"),
            "unexpected error for level {invalid}: {error:#}"
        );
    }
    for valid in [1, 3, 22] {
        assert!(
            S3RemoteCache::new(S3RemoteCacheConfig {
                compression: S3Compression::Zstd,
                compression_level: valid,
                ..config(&server)
            })
            .is_ok()
        );
    }
}

#[tokio::test]
async fn zstd_blob_bytes_and_file_round_trip_with_content_encoding_zstd() {
    let mut server = mockito::Server::new_async().await;
    // Highly compressible payload so we can verify wire compression.
    let contents: Vec<u8> = b"reproducible rust object bytes\n".repeat(256);
    let digest = CacheDigest::blake3(&contents);
    let expected_compressed = compress_zstd_bytes(&contents, 1).await.unwrap();
    assert!(expected_compressed.len() < contents.len() / 2);
    assert_eq!(
        zstd::decode_all(expected_compressed.as_slice()).unwrap(),
        contents
    );

    // 1. Upload in-memory bytes with zstd compression enabled.
    let put_bytes = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("content-encoding", "zstd")
        .match_header(
            "content-length",
            mockito::Matcher::Exact(expected_compressed.len().to_string()),
        )
        .match_header("if-none-match", "*")
        .match_body(expected_compressed.clone())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;

    let store = zstd_store(&server, 1);
    store
        .put_blob(&BlobUpload {
            digest: digest.clone(),
            source: BlobSource::Bytes(contents.clone()),
        })
        .await
        .unwrap();
    put_bytes.assert_async().await;
    drop(put_bytes);

    // 2. Upload from file path with zstd compression enabled (streamed unsigned payload).
    let file_contents: Vec<u8> = b"streamed rust rlib artifact bytes\n".repeat(256);
    let file_digest = CacheDigest::blake3(&file_contents);
    let file_dir = tempfile::tempdir().unwrap();
    let file_path = file_dir.path().join("artifact.rlib");
    std::fs::write(&file_path, &file_contents).unwrap();
    let (mut compressed_file, compressed_len, verified) =
        compress_zstd_file(&file_path, &file_digest, 1)
            .await
            .unwrap();
    assert!(verified);
    let mut expected_file_compressed = Vec::new();
    std::io::Seek::seek(&mut compressed_file, std::io::SeekFrom::Start(0)).unwrap();
    std::io::Read::read_to_end(&mut compressed_file, &mut expected_file_compressed).unwrap();
    assert_eq!(expected_file_compressed.len() as u64, compressed_len);
    assert!(expected_file_compressed.len() < file_contents.len() / 2);
    assert_eq!(
        zstd::decode_all(expected_file_compressed.as_slice()).unwrap(),
        file_contents
    );
    let put_file = server
        .mock("PUT", blob_path(&file_digest).as_str())
        .match_header("content-encoding", "zstd")
        .match_header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .match_request(zstd_body_decoding_to(file_contents.clone()))
        .with_status(200)
        .expect(1)
        .create_async()
        .await;

    store
        .put_blob(&BlobUpload {
            digest: file_digest.clone(),
            source: BlobSource::Path(file_path),
        })
        .await
        .unwrap();
    put_file.assert_async().await;

    // 3. Download via get_blob and get_blob_file with Content-Encoding: zstd (case-insensitive).
    let get_bytes = server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(200)
        .with_header("content-encoding", "ZSTD")
        .with_body(expected_compressed.clone())
        .expect(1)
        .create_async()
        .await;
    let downloaded = store
        .get_blob(&digest, "application/octet-stream")
        .await
        .unwrap();
    assert_eq!(downloaded, contents);
    get_bytes.assert_async().await;

    let get_file = server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(200)
        .with_header("content-encoding", "zstd")
        .with_body(expected_compressed)
        .expect(1)
        .create_async()
        .await;
    let staging = tempfile::tempdir().unwrap();
    let downloaded_file = store.get_blob_file(&digest, staging.path()).await.unwrap();
    assert_eq!(std::fs::read(downloaded_file.path()).unwrap(), contents);
    get_file.assert_async().await;
}

#[tokio::test]
async fn zstd_and_uncompressed_clients_are_mutually_backward_compatible() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"shared build artifact across mixed clients\n".repeat(64);
    let digest = CacheDigest::blake3(&contents);
    let compressed = zstd::encode_all(contents.as_slice(), 3).unwrap();

    // A client with zstd enabled reads an uncompressed blob (no Content-Encoding).
    let raw_get = server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(200)
        .with_body(contents.clone())
        .expect(2)
        .create_async()
        .await;
    let zstd_client = zstd_store(&server, 3);
    assert_eq!(
        zstd_client
            .get_blob(&digest, "application/octet-stream")
            .await
            .unwrap(),
        contents
    );
    let staging = tempfile::tempdir().unwrap();
    let file = zstd_client
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap();
    assert_eq!(std::fs::read(file.path()).unwrap(), contents);
    raw_get.assert_async().await;

    // A client with compression=none reads a zstd-compressed blob (Content-Encoding: zstd).
    let zstd_get = server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(200)
        .with_header("content-encoding", "zstd")
        .with_body(compressed)
        .expect(2)
        .create_async()
        .await;
    let plain_client = test_store(&server);
    assert_eq!(
        plain_client
            .get_blob(&digest, "application/octet-stream")
            .await
            .unwrap(),
        contents
    );
    let file = plain_client
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap();
    assert_eq!(std::fs::read(file.path()).unwrap(), contents);
    zstd_get.assert_async().await;
}

#[tokio::test]
async fn zstd_bomb_expanding_past_digest_size_is_rejected() {
    let mut server = mockito::Server::new_async().await;
    let expected = b"tiny blob";
    let digest = CacheDigest::blake3(expected);
    // Compress 256 KiB of zeroes into a few dozen bytes; claims to be `digest` (9 bytes).
    let bomb = zstd::encode_all(vec![0u8; 256 * 1024].as_slice(), 1).unwrap();
    assert!(bomb.len() < 1024);

    let mock = server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(200)
        .with_header("content-encoding", "zstd")
        .with_body(bomb)
        .expect(2)
        .create_async()
        .await;

    let store = test_store(&server);
    let bytes_err = store
        .get_blob(&digest, "application/octet-stream")
        .await
        .unwrap_err();
    assert!(
        bytes_err
            .to_string()
            .contains("exceeded the size of its digest"),
        "{bytes_err:#}"
    );

    let staging = tempfile::tempdir().unwrap();
    let file_err = store
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap_err();
    assert!(
        file_err
            .to_string()
            .contains("exceeded the size of its digest"),
        "{file_err:#}"
    );
    mock.assert_async().await;
}

#[tokio::test]
async fn zstd_renewal_overwrite_keeps_content_encoding_and_compressed_body() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"old blob needing lifecycle renewal\n".repeat(64);
    let digest = CacheDigest::blake3(&contents);
    let compressed = compress_zstd_bytes(&contents, 1).await.unwrap();
    assert_eq!(zstd::decode_all(compressed.as_slice()).unwrap(), contents);

    let create = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("if-none-match", "*")
        .match_header("content-encoding", "zstd")
        .match_body(compressed.clone())
        .with_status(412)
        .with_body(s3_error_body("PreconditionFailed"))
        .expect(1)
        .create_async()
        .await;
    let head = server
        .mock("HEAD", blob_path(&digest).as_str())
        .with_status(200)
        .with_header("last-modified", "Mon, 01 Jan 2024 00:00:00 GMT")
        .with_header("date", "Tue, 02 Jan 2024 00:00:00 GMT")
        .expect(1)
        .create_async()
        .await;
    let overwrite = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("if-none-match", mockito::Matcher::Missing)
        .match_header("content-encoding", "zstd")
        .match_header(
            "content-length",
            mockito::Matcher::Exact(compressed.len().to_string()),
        )
        .match_body(compressed)
        .with_status(200)
        .expect(1)
        .create_async()
        .await;

    zstd_store(&server, 1)
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Bytes(contents),
        })
        .await
        .unwrap();

    create.assert_async().await;
    head.assert_async().await;
    overwrite.assert_async().await;
}

#[tokio::test]
async fn zstd_damaged_local_file_never_overwrites_a_stored_blob_on_renewal() {
    let mut server = mockito::Server::new_async().await;
    let original = b"original healthy artifact bytes\n".repeat(64);
    let (digest, _create, _head) = held_blob(&mut server, &original, BLOB_RENEWAL_AGE * 2).await;
    let overwrite = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("if-none-match", mockito::Matcher::Missing)
        .expect(0)
        .create_async()
        .await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("damaged.rlib");
    std::fs::write(&path, b"corrupted local artifact bytes\n".repeat(64)).unwrap();

    zstd_store(&server, 1)
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Path(path),
        })
        .await
        .unwrap();

    overwrite.assert_async().await;
}

#[tokio::test]
async fn zstd_staging_file_is_anonymous_and_invisible_to_directory_walks() {
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("artifact.rlib");
    let contents = b"private staging check\n".repeat(32);
    let digest = CacheDigest::blake3(&contents);
    std::fs::write(&source_path, &contents).unwrap();

    let (staged, length, verified) = compress_zstd_file(&source_path, &digest, 1).await.unwrap();
    assert!(verified);
    assert!(length > 0);
    // No staging entry may appear in the source directory while the file is
    // open, so concurrent CAS garbage collection can never walk or delete it.
    let entries: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("artifact.rlib")]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let staged_meta = staged.metadata().unwrap();
        let source_meta = std::fs::metadata(&source_path).unwrap();
        assert_eq!(
            staged_meta.permissions().mode() & 0o777,
            0o600,
            "staging file must be private (0600)"
        );
        assert_eq!(staged_meta.nlink(), 0, "staging file must be unlinked");
        assert_eq!(
            staged_meta.dev(),
            source_meta.dev(),
            "staging file must live on the source filesystem"
        );
    }
    drop(staged);
}

#[tokio::test]
async fn zstd_file_upload_rewinds_and_sends_full_body_on_retry() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"retried zstd file upload payload\n".repeat(128);
    let digest = CacheDigest::blake3(&contents);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("artifact.rlib");
    std::fs::write(&path, &contents).unwrap();

    // The retry has to resend the very frame the first attempt sent, from the
    // start of the staged file, so the first body is kept to compare.
    let first_body = Arc::new(std::sync::OnceLock::<Vec<u8>>::new());
    let first_matches = zstd_body_decoding_to(contents.clone());
    let recorded = Arc::clone(&first_body);
    let retry_matches = zstd_body_decoding_to(contents.clone());
    let first_attempt = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("content-encoding", "zstd")
        .match_header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .match_request(move |request| {
            if !first_matches(request) {
                return false;
            }
            if let Ok(body) = request.body() {
                let _ = recorded.set(body.clone());
            }
            true
        })
        .with_status(503)
        .with_body(s3_error_body("ServiceUnavailable"))
        .expect(1)
        .create_async()
        .await;
    let retry_attempt = server
        .mock("PUT", blob_path(&digest).as_str())
        .match_header("content-encoding", "zstd")
        .match_header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .match_request(move |request| {
            retry_matches(request)
                && request
                    .body()
                    .is_ok_and(|body| first_body.get() == Some(body))
        })
        .with_status(200)
        .expect(1)
        .create_async()
        .await;

    let store = S3RemoteCache::new(S3RemoteCacheConfig {
        compression: S3Compression::Zstd,
        compression_level: 1,
        retries: 1,
        ..config(&server)
    })
    .unwrap();
    store
        .put_blob(&BlobUpload {
            digest,
            source: BlobSource::Path(path),
        })
        .await
        .unwrap();

    first_attempt.assert_async().await;
    retry_attempt.assert_async().await;
}

#[tokio::test]
async fn zstd_stream_padded_with_excessive_skippable_frames_is_rejected() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"tiny blob";
    let digest = CacheDigest::blake3(contents);

    // Build a valid zstd stream whose decompressed output is only 9 bytes
    // (never exceeding `digest.size`), preceded by a 128 KiB zstd skippable
    // frame so total compressed wire bytes exceed `max_compressed_bytes(9)`.
    let padding_len: u32 = 128 * 1024;
    let mut padded = Vec::with_capacity(8 + padding_len as usize + 64);
    padded.extend_from_slice(&0x184D_2A50u32.to_le_bytes()); // zstd skippable frame magic
    padded.extend_from_slice(&padding_len.to_le_bytes());
    padded.resize(8 + padding_len as usize, 0);
    padded.extend_from_slice(&zstd::encode_all(contents.as_slice(), 1).unwrap());
    assert!(padded.len() as u64 > max_compressed_bytes(digest.size));

    let mock = server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(200)
        .with_header("content-encoding", "zstd")
        .with_body(padded)
        .expect(2)
        .create_async()
        .await;

    let store = test_store(&server);
    let bytes_err = store
        .get_blob(&digest, "application/octet-stream")
        .await
        .unwrap_err();
    assert!(
        format!("{bytes_err:#}").contains("compressed input limit"),
        "{bytes_err:#}"
    );

    let staging = tempfile::tempdir().unwrap();
    let file_err = store
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap_err();
    assert!(
        format!("{file_err:#}").contains("compressed input limit"),
        "{file_err:#}"
    );
    mock.assert_async().await;
}

fn anonymous_store(server: &mockito::ServerGuard) -> S3RemoteCache {
    S3RemoteCache::new(S3RemoteCacheConfig {
        credentials: None,
        ..config(server)
    })
    .unwrap()
}

#[tokio::test]
async fn an_anonymous_store_reads_with_unsigned_requests() {
    let mut server = mockito::Server::new_async().await;
    let contents = b"a cached object file";
    let digest = CacheDigest::blake3(contents);
    let request = server
        .mock("GET", blob_path(&digest).as_str())
        .match_header("authorization", mockito::Matcher::Missing)
        .match_header("x-amz-content-sha256", mockito::Matcher::Missing)
        .match_header("x-amz-date", mockito::Matcher::Missing)
        .match_header("x-amz-security-token", mockito::Matcher::Missing)
        .with_body(contents)
        .expect(1)
        .create_async()
        .await;
    let staging = tempfile::tempdir().unwrap();

    let file = anonymous_store(&server)
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap();

    assert_eq!(fs::read(file.path()).unwrap(), contents);
    request.assert_async().await;
}

/// What a public bucket holds is not trusted more for being public.
#[tokio::test]
async fn an_anonymous_store_verifies_what_it_reads() {
    let mut server = mockito::Server::new_async().await;
    let digest = CacheDigest::blake3(b"what was asked for");
    server
        .mock("GET", blob_path(&digest).as_str())
        .with_body(b"something else!!!!")
        .create_async()
        .await;
    let staging = tempfile::tempdir().unwrap();

    let error = anonymous_store(&server)
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap_err();

    assert!(error.to_string().contains("failed digest verification"));
}

#[tokio::test]
async fn an_anonymous_store_never_sends_a_write() {
    let mut server = mockito::Server::new_async().await;
    // A bucket that would take the write, which is why the client refuses it.
    let accepted = server
        .mock("PUT", mockito::Matcher::Any)
        .with_status(200)
        .expect(0)
        .create_async()
        .await;
    let store = anonymous_store(&server);
    let contents = b"a compiled object";
    let digest = CacheDigest::blake3(contents);
    let action = CacheDigest::blake3(b"an action");

    let refusals = [
        store
            .put_blob(&BlobUpload {
                digest: digest.clone(),
                source: BlobSource::Bytes(contents.to_vec()),
            })
            .await
            .unwrap_err(),
        store
            .put_action_manifest(&action, b"{}", None)
            .await
            .map(drop)
            .unwrap_err(),
        store
            .put_action_manifest_unconditionally(&action, || async { Ok(b"{}".to_vec()) })
            .await
            .unwrap_err(),
    ];

    for refusal in refusals {
        assert!(format!("{refusal:#}").contains("read-only"), "{refusal:#}");
    }
    accepted.assert_async().await;
}

#[tokio::test]
async fn an_object_missing_from_a_public_bucket_is_a_miss() {
    // 404 where everyone may list the bucket, 403 where they may not.
    for (status, code) in [(404, "NoSuchKey"), (403, "AccessDenied")] {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", mockito::Matcher::Any)
            .with_status(status)
            .with_body(s3_error_body(code))
            .create_async()
            .await;
        let store = anonymous_store(&server);
        let action = CacheDigest::blake3(b"an action nobody has built");

        assert!(store.get_action_result(&action).await.unwrap().is_none());
        assert!(store.get_action_manifest(&action).await.unwrap().is_none());
        store.check_connection().await.unwrap();
    }
}

#[tokio::test]
async fn a_store_that_takes_no_unsigned_requests_says_so() {
    for (status, code) in [(400, "InvalidArgument"), (401, "Unauthorized")] {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", mockito::Matcher::Any)
            .with_status(status)
            .with_body(s3_error_body(code))
            .create_async()
            .await;
        let store = anonymous_store(&server);
        let action = CacheDigest::blake3(b"an action");

        for error in [
            store.check_connection().await.unwrap_err(),
            store.get_action_result(&action).await.unwrap_err(),
        ] {
            let error = format!("{error:#}");
            assert!(error.contains("without credentials"), "{error}");
            assert!(error.contains(code), "{error}");
        }
    }
}
