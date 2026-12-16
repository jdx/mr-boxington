use super::*;
use crate::BlobUpload;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A registry small enough to drive the client: token challenge, blob upload,
/// and manifests addressed by tag.
struct Registry {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    manifests: Mutex<HashMap<String, (Vec<u8>, String)>>,
    token: &'static str,
}

impl Registry {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            blobs: Mutex::new(HashMap::new()),
            manifests: Mutex::new(HashMap::new()),
            token: "registry-token",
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
            return if authorized {
                response(200, &[], b"")
            } else {
                response(
                    401,
                    &[(
                        "WWW-Authenticate",
                        &format!("Bearer realm=\"{realm}\",service=\"test\""),
                    )],
                    b"",
                )
            };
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
            return response(
                200,
                &[("Content-Type", "application/json")],
                br#"{"token":"registry-token"}"#,
            );
        }
        if !authorized {
            return response(
                401,
                &[(
                    "WWW-Authenticate",
                    &format!("Bearer realm=\"{realm}\",service=\"test\""),
                )],
                b"",
            );
        }
        if method == "POST" && path.ends_with("/blobs/uploads/") {
            return response(202, &[("Location", "/upload/1")], b"");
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
            let blobs = self.blobs.lock().unwrap();
            return match blobs.get(digest) {
                Some(_) if method == "HEAD" => response(200, &[], b""),
                Some(bytes) => response(200, &[], bytes),
                None => response(404, &[], b""),
            };
        }
        if let Some(reference) = path.strip_prefix("/v2/acme/cache/manifests/") {
            let mut manifests = self.manifests.lock().unwrap();
            return match method {
                "GET" | "HEAD" => match manifests.get(reference) {
                    Some((bytes, digest)) => response(
                        200,
                        &[
                            ("Content-Type", MANIFEST_MEDIA_TYPE),
                            ("Docker-Content-Digest", digest),
                        ],
                        if method == "HEAD" { b"" } else { bytes },
                    ),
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
