use super::*;
use crate::BlobUpload;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A registry small enough to drive the client: token challenge, blob upload,
/// and manifests addressed by tag.
struct Registry {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    manifests: Mutex<HashMap<String, (Vec<u8>, String)>>,
    token: &'static str,
    redirect_blobs: AtomicBool,
    ranged_gets: Mutex<usize>,
    blob_gets: Mutex<usize>,
    inflate_layer_size: AtomicBool,
    hang_upload_start: AtomicBool,
    foreign_realm: AtomicBool,
    token_realm: Mutex<Option<String>>,
    placeholder_scope: AtomicBool,
    upload_location: Mutex<Option<String>>,
}

impl Registry {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            blobs: Mutex::new(HashMap::new()),
            manifests: Mutex::new(HashMap::new()),
            token: "registry-token",
            redirect_blobs: AtomicBool::new(false),
            ranged_gets: Mutex::new(0),
            blob_gets: Mutex::new(0),
            inflate_layer_size: AtomicBool::new(false),
            hang_upload_start: AtomicBool::new(false),
            foreign_realm: AtomicBool::new(false),
            token_realm: Mutex::new(None),
            placeholder_scope: AtomicBool::new(false),
            upload_location: Mutex::new(None),
        })
    }
}

fn find_headers(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 4)
}

fn content_length(headers: &str) -> usize {
    headers
        .lines()
        .find_map(|line| {
            line.split_once(':').and_then(|(name, value)| {
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())
                    .flatten()
            })
        })
        .unwrap_or(0)
}

impl Registry {
    fn challenge_realm(&self, realm: &str) -> String {
        if let Some(token_realm) = self.token_realm.lock().unwrap().clone() {
            return token_realm;
        }
        if self.foreign_realm.load(Ordering::Relaxed) {
            "https://tokens.example/token".to_string()
        } else {
            realm.to_string()
        }
    }

    fn challenge_header(&self, realm: &str) -> String {
        if self.placeholder_scope.load(Ordering::Relaxed) {
            format!(
                "Bearer realm=\"{realm}\",service=\"test\",scope=\"repository:user/image:pull\""
            )
        } else {
            format!("Bearer realm=\"{realm}\",service=\"test\"")
        }
    }

    fn respond(&self, headers: &str, body: &[u8], realm: &str) -> Vec<u8> {
        let mut lines = headers.lines();
        let request = lines.next().unwrap_or_default();
        let mut parts = request.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or("/");
        let path = target.split('?').next().unwrap_or(target);
        let authorized = headers.lines().any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("authorization")
                    && value.trim() == format!("Bearer {}", self.token)
            })
        });

        if path == "/v2/" || path == "/v2" {
            let challenge_realm = self.challenge_realm(realm);
            return if authorized {
                response(200, &[], b"")
            } else {
                response(
                    401,
                    &[("WWW-Authenticate", &self.challenge_header(&challenge_realm))],
                    b"",
                )
            };
        }
        if let Some(digest) = path.strip_prefix("/storage/") {
            let digest = digest.replace("%3A", ":").replace("%3a", ":");
            let blobs = self.blobs.lock().unwrap();
            let Some(bytes) = blobs.get(&digest) else {
                return response(404, &[], b"");
            };
            if headers.lines().any(|line| {
                line.split_once(':')
                    .is_some_and(|(name, _)| name.eq_ignore_ascii_case("range"))
            }) {
                *self.ranged_gets.lock().unwrap() += 1;
                return response(
                    206,
                    &[("Content-Range", &format!("bytes 0-0/{}", bytes.len()))],
                    bytes.get(..1).unwrap_or(b""),
                );
            }
            return response(200, &[], bytes);
        }
        if path == "/token" {
            let basic = headers.lines().any(|line| {
                line.split_once(':').is_some_and(|(name, value)| {
                    name.eq_ignore_ascii_case("authorization") && value.trim().starts_with("Basic ")
                })
            });
            if !basic {
                return response(401, &[], b"denied");
            }
            if self.placeholder_scope.load(Ordering::Relaxed)
                && (target.contains("repository%3Auser%2Fimage")
                    || target.contains("repository:user/image"))
            {
                return response(403, &[], b"placeholder scope");
            }
            return response(
                200,
                &[("Content-Type", "application/json")],
                br#"{"token":"registry-token"}"#,
            );
        }
        if !authorized {
            let challenge_realm = self.challenge_realm(realm);
            return response(
                401,
                &[("WWW-Authenticate", &self.challenge_header(&challenge_realm))],
                b"",
            );
        }
        if method == "POST" && path.ends_with("/blobs/uploads/") {
            let location = self
                .upload_location
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "/upload/1".to_string());
            return response(202, &[("Location", &location)], b"");
        }
        if method == "PUT" && path.starts_with("/upload/") {
            let digest = target
                .split("digest=")
                .nth(1)
                .unwrap_or_default()
                .replace("%3A", ":")
                .replace("%3a", ":");
            self.blobs.lock().unwrap().insert(digest, body.to_vec());
            return response(201, &[], b"");
        }
        if let Some(digest) = path.strip_prefix("/v2/acme/cache/blobs/") {
            if self.redirect_blobs.load(Ordering::Relaxed) {
                return response(307, &[("Location", &format!("/storage/{digest}"))], b"");
            }
            let blobs = self.blobs.lock().unwrap();
            return match blobs.get(digest) {
                Some(_) if method == "HEAD" => response(200, &[], b""),
                Some(bytes) => {
                    if method == "GET" {
                        *self.blob_gets.lock().unwrap() += 1;
                    }
                    response(200, &[], bytes)
                }
                None => response(404, &[], b""),
            };
        }
        if let Some(reference) = path.strip_prefix("/v2/acme/cache/manifests/") {
            let mut manifests = self.manifests.lock().unwrap();
            return match method {
                "GET" | "HEAD" => match manifests.get(reference) {
                    Some((bytes, digest)) => {
                        let body =
                            if self.inflate_layer_size.load(Ordering::Relaxed) && method == "GET" {
                                inflate_layer_size(bytes)
                            } else {
                                bytes.clone()
                            };
                        response(
                            200,
                            &[
                                ("Content-Type", MANIFEST_MEDIA_TYPE),
                                ("Docker-Content-Digest", digest),
                            ],
                            if method == "HEAD" { b"" } else { &body },
                        )
                    }
                    None => response(404, &[], b""),
                },
                "PUT" => {
                    if headers.lines().any(|line| {
                        line.split_once(':')
                            .is_some_and(|(name, _)| name.eq_ignore_ascii_case("if-none-match"))
                    }) && manifests.contains_key(reference)
                    {
                        return response(412, &[], b"");
                    }
                    if let Some(expected) = headers.lines().find_map(|line| {
                        line.split_once(':').and_then(|(name, value)| {
                            name.eq_ignore_ascii_case("if-match")
                                .then(|| value.trim().trim_matches('"').to_string())
                        })
                    }) && manifests
                        .get(reference)
                        .is_none_or(|(_, digest)| digest != &expected)
                    {
                        return response(412, &[], b"");
                    }
                    let digest = sha256_digest(body);
                    manifests.insert(reference.to_string(), (body.to_vec(), digest.clone()));
                    response(201, &[("Docker-Content-Digest", &digest)], b"")
                }
                _ => response(405, &[], b""),
            };
        }
        response(404, &[], b"")
    }
}

fn response(status: u16, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        206 => "Partial Content",
        307 => "Temporary Redirect",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        412 => "Precondition Failed",
        _ => "Error",
    };
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("Connection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn inflate_layer_size(bytes: &[u8]) -> Vec<u8> {
    let mut manifest: serde_json::Value = serde_json::from_slice(bytes).unwrap();
    manifest["layers"][0]["size"] = serde_json::json!(MAX_REMOTE_JSON_BYTES + 1);
    serde_json::to_vec(&manifest).unwrap()
}

fn config(registry: &str, token: Option<&str>) -> OciRemoteCacheConfig {
    OciRemoteCacheConfig {
        registry: registry.parse().unwrap(),
        repository: "acme/cache".into(),
        namespace: "acme".into(),
        token: token.map(str::to_string),
        connect_timeout: Duration::from_secs(2),
        read_timeout: Duration::from_secs(2),
        download_timeout: Duration::from_secs(2),
        retries: 0,
    }
}

#[test]
fn a_bearer_challenge_keeps_a_comma_inside_a_quoted_scope() {
    let challenge = BearerChallenge::parse(
        r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:acme/cache:pull,push""#,
    )
    .unwrap();
    assert_eq!(challenge.realm.as_str(), "https://ghcr.io/token");
    assert_eq!(challenge.service.as_deref(), Some("ghcr.io"));
    assert_eq!(
        challenge.scope.as_deref(),
        Some("repository:acme/cache:pull,push")
    );
}

#[test]
fn an_oci_url_names_the_registry_and_repository() {
    let (registry, repository) =
        parse_oci_url(&"oci://ghcr.io/acme/app-cache".parse().unwrap()).unwrap();
    assert_eq!(registry.as_str(), "https://ghcr.io/");
    assert_eq!(repository, "acme/app-cache");

    let (registry, repository) =
        parse_oci_url(&"oci://127.0.0.1:5000/acme/cache".parse().unwrap()).unwrap();
    assert_eq!(registry.as_str(), "http://127.0.0.1:5000/");
    assert_eq!(repository, "acme/cache");

    let error = reject_oci_parent_segments("oci://ghcr.io/acme/../other").unwrap_err();
    assert!(error.to_string().contains("repository"));
    // Parsing folds `..` into the parent, so the raw URL is what has to be checked.
    let (registry, repository) =
        parse_oci_url(&"oci://ghcr.io/acme/../other".parse().unwrap()).unwrap();
    assert_eq!(registry.as_str(), "https://ghcr.io/");
    assert_eq!(repository, "other");
}

#[tokio::test]
async fn a_blob_round_trips_through_a_registry() {
    let registry = Registry::new();
    let url = serve_with_realm(Arc::clone(&registry)).await;
    let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    let contents = b"a cached object file";
    let digest = CacheDigest::blake3(contents);

    store
        .put_blob(&BlobUpload {
            digest: digest.clone(),
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();

    let staging = tempfile::tempdir().unwrap();
    let file = store.get_blob_file(&digest, staging.path()).await.unwrap();
    assert_eq!(std::fs::read(file.path()).unwrap(), contents);
    store.check_connection().await.unwrap();

    let path = staging.path().join("object");
    std::fs::write(&path, b"a file stored from disk").unwrap();
    let from_disk = CacheDigest::blake3(b"a file stored from disk");
    store
        .put_blob(&BlobUpload {
            digest: from_disk.clone(),
            source: crate::BlobSource::Path(path),
        })
        .await
        .unwrap();
    let restored = store
        .get_blob_file(&from_disk, staging.path())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(restored.path()).unwrap(),
        b"a file stored from disk"
    );
}

#[tokio::test]
async fn a_missing_action_result_is_a_miss() {
    let registry = Registry::new();
    let url = serve_with_realm(registry).await;
    let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    let action = CacheDigest::blake3(b"action");
    assert!(store.get_action_result(&action).await.unwrap().is_none());
}

#[tokio::test]
async fn an_oversized_layer_is_rejected_before_the_blob_is_downloaded() {
    let registry = Registry::new();
    let url = serve_with_realm(Arc::clone(&registry)).await;
    let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    let contents = b"small object";
    let digest = CacheDigest::blake3(contents);
    store
        .put_blob(&BlobUpload {
            digest: digest.clone(),
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();
    registry.inflate_layer_size.store(true, Ordering::Relaxed);
    let staging = tempfile::tempdir().unwrap();
    let error = store
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("size") || error.to_string().contains("over the"),
        "{error:#}"
    );
    assert_eq!(*registry.blob_gets.lock().unwrap(), 0);
}

#[tokio::test]
async fn a_missing_layer_is_recorded_as_absent() {
    let registry = Registry::new();
    let url = serve_with_realm(Arc::clone(&registry)).await;
    let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    let contents = b"vanishing object";
    let digest = CacheDigest::blake3(contents);
    store
        .put_blob(&BlobUpload {
            digest: digest.clone(),
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();
    registry.blobs.lock().unwrap().clear();
    let staging = tempfile::tempdir().unwrap();
    let error = store
        .get_blob_file(&digest, staging.path())
        .await
        .unwrap_err();
    assert!(error.downcast_ref::<RemoteBlobAbsent>().is_some());
}

#[tokio::test]
async fn a_redirected_existence_check_asks_for_one_byte() {
    let registry = Registry::new();
    registry.redirect_blobs.store(true, Ordering::Relaxed);
    let url = serve_with_realm(Arc::clone(&registry)).await;
    let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    let contents = b"redirected object";
    store
        .put_blob(&BlobUpload {
            digest: CacheDigest::blake3(contents),
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();
    // A new client has not latched the empty config blob, so its next publish
    // checks a blob the registry already holds.
    let fresh = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    let later = b"another redirected object";
    fresh
        .put_blob(&BlobUpload {
            digest: CacheDigest::blake3(later),
            source: BlobSource::Bytes(later.to_vec()),
        })
        .await
        .unwrap();
    assert!(*registry.ranged_gets.lock().unwrap() > 0);
}

#[tokio::test]
async fn a_delegated_upload_does_not_receive_the_registry_token() {
    let storage = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let storage_addr = storage.local_addr().unwrap();
    let saw_authorization = Arc::new(Mutex::new(false));
    let saw = Arc::clone(&saw_authorization);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = storage.accept().await else {
                return;
            };
            let saw = Arc::clone(&saw);
            tokio::spawn(async move {
                let mut buf = vec![0; 64 * 1024];
                let mut filled = 0;
                loop {
                    let read = stream.read(&mut buf[filled..]).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    filled += read;
                    if let Some(end) = find_headers(&buf[..filled]) {
                        let headers = String::from_utf8_lossy(&buf[..end]);
                        if headers.lines().any(|line| {
                            line.split_once(':')
                                .is_some_and(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                        }) {
                            *saw.lock().unwrap() = true;
                        }
                        let length = content_length(&headers);
                        if filled >= end + length {
                            let _ = stream.write_all(&response(201, &[], b"")).await;
                            return;
                        }
                    }
                }
            });
        }
    });

    let registry = Registry::new();
    *registry.upload_location.lock().unwrap() = Some(format!("http://{storage_addr}/upload/1"));
    let url = serve_with_realm(Arc::clone(&registry)).await;
    let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    let contents = b"delegated object";
    store
        .put_blob(&BlobUpload {
            digest: CacheDigest::blake3(contents),
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();
    assert!(!*saw_authorization.lock().unwrap());
    assert!(registry.blobs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_upload_start_that_never_answers_times_out() {
    let registry = Registry::new();
    registry.hang_upload_start.store(true, Ordering::Relaxed);
    let url = serve_with_realm(registry).await;
    let mut settings = config(&url, Some("secret"));
    settings.read_timeout = Duration::from_millis(200);
    let store = OciRemoteCache::new(settings).unwrap();
    let started = std::time::Instant::now();
    let error = store
        .put_blob(&BlobUpload {
            digest: CacheDigest::blake3(b"late"),
            source: BlobSource::Bytes(b"late".to_vec()),
        })
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        crate::is_transient(&error),
        "an upload start that never answers should be retried and charged: {error:#}"
    );
}

#[tokio::test]
async fn a_spent_read_budget_still_allows_manifest_lookups() {
    let registry = Registry::new();
    let url = serve_with_realm(registry).await;
    let mut store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    let key = CacheDigest::blake3(b"task");
    store
        .put_action_manifest_unconditionally(&key, || async { Ok(b"{\"version\":1}".to_vec()) })
        .await
        .unwrap();

    store.set_read_stall_budget(Duration::from_nanos(1));
    let missing = CacheDigest::blake3(b"missing blob");
    let staging = tempfile::tempdir().unwrap();
    let first = store
        .get_blob_file(&missing, staging.path())
        .await
        .unwrap_err();
    assert!(!first.to_string().is_empty());
    let error = store
        .get_blob_file(&missing, staging.path())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("abandoned"), "{error:#}");

    let manifest = store.get_action_manifest(&key).await.unwrap().unwrap();
    assert_eq!(manifest.bytes, b"{\"version\":1}");
}

#[tokio::test]
async fn a_token_realm_on_another_host_can_issue_a_bearer() {
    let token_realm = serve_token_realm().await;
    let registry = Registry::new();
    *registry.token_realm.lock().unwrap() = Some(token_realm);
    let url = serve_with_realm(registry).await;
    let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    store.check_connection().await.unwrap();
}

#[tokio::test]
async fn a_placeholder_root_scope_does_not_block_the_configured_repository() {
    let registry = Registry::new();
    registry.placeholder_scope.store(true, Ordering::Relaxed);
    let url = serve_with_realm(registry).await;
    let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    store.check_connection().await.unwrap();
}

#[tokio::test]
async fn a_tag_whose_layer_is_gone_is_published_again() {
    let registry = Registry::new();
    let url = serve_with_realm(Arc::clone(&registry)).await;
    let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    let contents = b"repair me";
    let digest = CacheDigest::blake3(contents);
    store
        .put_blob(&BlobUpload {
            digest: digest.clone(),
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();
    registry.blobs.lock().unwrap().clear();
    store
        .put_blob(&BlobUpload {
            digest: digest.clone(),
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap();
    let staging = tempfile::tempdir().unwrap();
    let restored = store.get_blob_file(&digest, staging.path()).await.unwrap();
    assert_eq!(std::fs::read(restored.path()).unwrap(), contents);
}

#[test]
fn a_remote_registry_cannot_send_credentials_to_loopback() {
    let registry: Url = "https://ghcr.io/".parse().unwrap();
    let http_realm: Url = "http://127.0.0.1:9/token".parse().unwrap();
    let error = validate_token_realm(&registry, &http_realm).unwrap_err();
    assert!(error.to_string().contains("HTTPS"), "{error:#}");

    let https_realm: Url = "https://127.0.0.1/token".parse().unwrap();
    let error = validate_token_realm(&registry, &https_realm).unwrap_err();
    assert!(error.to_string().contains("loopback"), "{error:#}");

    for realm in ["https://[::1]/token", "https://[::ffff:127.0.0.1]/token"] {
        let realm: Url = realm.parse().unwrap();
        let error = validate_token_realm(&registry, &realm).unwrap_err();
        assert!(error.to_string().contains("loopback"), "{error:#}");
    }

    let local: Url = "http://127.0.0.1:5000/".parse().unwrap();
    validate_token_realm(&local, &http_realm).unwrap();
    let local_v6: Url = "http://[::1]:5000/".parse().unwrap();
    let realm_v6: Url = "http://[::1]:9/token".parse().unwrap();
    validate_token_realm(&local_v6, &realm_v6).unwrap();
}

#[tokio::test]
async fn a_plaintext_token_realm_is_refused() {
    let registry = Registry::new();
    registry.foreign_realm.store(true, Ordering::Relaxed);
    *registry.token_realm.lock().unwrap() = Some("http://tokens.example/token".to_string());
    let url = serve_with_realm(registry).await;
    let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    let error = store.check_connection().await.unwrap_err();
    assert!(error.to_string().contains("HTTPS"), "{error:#}");
}

#[tokio::test]
async fn a_task_manifest_is_written_without_conditional_headers() {
    let registry = Registry::new();
    let url = serve_with_realm(registry).await;
    let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
    let key = CacheDigest::blake3(b"task");
    assert!(!store.manifest_writes_are_conditional());
    assert_eq!(
        store
            .put_action_manifest(&key, b"{\"version\":1}", None)
            .await
            .unwrap(),
        ManifestPutOutcome::ConditionsUnsupported
    );
    store
        .put_action_manifest_unconditionally(&key, || async { Ok(b"{\"version\":1}".to_vec()) })
        .await
        .unwrap();
    let manifest = store.get_action_manifest(&key).await.unwrap().unwrap();
    assert_eq!(manifest.bytes, b"{\"version\":1}");
}

#[tokio::test]
async fn publishing_without_a_token_is_refused() {
    let registry = Registry::new();
    let url = serve_with_realm(registry).await;
    let store = OciRemoteCache::new(config(&url, None)).unwrap();
    let contents = b"object";
    let error = store
        .put_blob(&BlobUpload {
            digest: CacheDigest::blake3(contents),
            source: BlobSource::Bytes(contents.to_vec()),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("registry token"));
}

async fn serve_token_realm() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0; 64 * 1024];
                let mut filled = 0;
                loop {
                    let read = stream.read(&mut buf[filled..]).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    filled += read;
                    if let Some(end) = find_headers(&buf[..filled]) {
                        let headers = String::from_utf8_lossy(&buf[..end]);
                        let length = content_length(&headers);
                        if filled >= end + length {
                            let basic = headers.lines().any(|line| {
                                line.split_once(':').is_some_and(|(name, value)| {
                                    name.eq_ignore_ascii_case("authorization")
                                        && value.trim().starts_with("Basic ")
                                })
                            });
                            let response = if basic {
                                response(
                                    200,
                                    &[("Content-Type", "application/json")],
                                    br#"{"token":"registry-token"}"#,
                                )
                            } else {
                                response(401, &[], b"denied")
                            };
                            let _ = stream.write_all(&response).await;
                            return;
                        }
                    }
                    if filled == buf.len() {
                        return;
                    }
                }
            });
        }
    });
    format!("http://{addr}/token")
}

async fn serve_with_realm(registry: Arc<Registry>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let realm = format!("http://{addr}/token");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let registry = Arc::clone(&registry);
            let realm = realm.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 1024 * 1024];
                let mut filled = 0;
                loop {
                    let read = stream.read(&mut buf[filled..]).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    filled += read;
                    if let Some(end) = find_headers(&buf[..filled]) {
                        let headers = String::from_utf8_lossy(&buf[..end]).into_owned();
                        let length = content_length(&headers);
                        if filled >= end + length {
                            let request = headers.lines().next().unwrap_or_default();
                            if registry.hang_upload_start.load(Ordering::Relaxed)
                                && request.starts_with("POST ")
                                && request.contains("/blobs/uploads/")
                            {
                                tokio::time::sleep(Duration::from_secs(30)).await;
                                return;
                            }
                            let body = buf[end..end + length].to_vec();
                            let response = registry.respond(&headers, &body, &realm);
                            let _ = stream.write_all(&response).await;
                            return;
                        }
                    }
                    if filled == buf.len() {
                        return;
                    }
                }
            });
        }
    });
    format!("http://{addr}/")
}

/// A registry can put a signature or a session token in the query of the
/// upload address, and these errors end up in build logs.
#[tokio::test]
async fn a_failed_upload_does_not_print_the_query_of_its_address() {
    let refusing = crate::reachability::tests::refusing_url();
    for (location, shown, answered) in [
        // Answered with 404, then not answered at all.
        ("/refused/1?sig=canary".to_string(), "/refused/1", true),
        (
            refusing.join("/gone/1?sig=canary").unwrap().to_string(),
            "/gone/1",
            false,
        ),
    ] {
        let registry = Registry::new();
        *registry.upload_location.lock().unwrap() = Some(location);
        let url = serve_with_realm(registry).await;
        let store = OciRemoteCache::new(config(&url, Some("secret"))).unwrap();
        let contents = b"refused object";
        let error = store
            .put_blob(&BlobUpload {
                digest: CacheDigest::blake3(contents),
                source: BlobSource::Bytes(contents.to_vec()),
            })
            .await
            .unwrap_err();
        for text in [format!("{error:#}"), format!("{error:?}")] {
            assert!(!text.contains("canary"), "{text}");
        }
        assert!(format!("{error:#}").contains(shown), "{error:#}");
        assert_eq!(
            error.chain().any(|cause| cause.is::<reqwest::Error>()),
            !answered,
            "{error:?}"
        );
    }
}
