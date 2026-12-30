//! The remote cache backed by an OCI registry.
//!
//! A registry stores content-addressed blobs and names them from manifests.
//! That is the same shape as the S3 backend: blobs and action results are
//! immutable, and the task action manifest is the one record updated in place.
//! The registry addresses blobs by SHA-256, so each mbx object is published as
//! a one-layer artifact under a tag derived from the mbx digest. A later lookup
//! reads that tag, fetches the layer, and verifies the bytes against the mbx
//! digest.
//!
//! What a registry cannot do it declines rather than approximates. Blob packs,
//! batched lookups, and negotiated compression all report themselves absent,
//! which is the same answer the client already handles from a server that does
//! not implement them.

use crate::reachability::Reachability;
use crate::remote_client::{client_builder, is_loopback_http};
use crate::stall::{LOOKUP_DEADLINE, LookupDeadline, StallBudget};
use crate::upload_timer::{UploadTimer, diagnostic_chunk};
use crate::{
    BlobPackReceipt, BlobSource, BlobUpload, CacheDigest, MAX_REMOTE_BLOB_BYTES,
    MAX_REMOTE_JSON_BYTES, ManifestPutOutcome, RemoteActionManifest, RemoteActionResult,
    RemoteBlobAbsent, RemoteBlobPack, TransientRequest, parse_strong_etag, read_bounded_json,
    retry_async, retry_async_throttled, retry_async_within,
};
use base64::Engine as _;
use jdx_err::{Result, bail, err};
use log::warn;
use reqwest::StatusCode;
use reqwest::header::{
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, ETAG, LOCATION, RANGE, RETRY_AFTER,
    WWW_AUTHENTICATE,
};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::io::Read;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::AsyncWriteExt;
use url::Url;

/// Layout version in every tag. Changing how a tag is formed starts a new
/// series, so an older client does not read a record it cannot interpret.
const LAYOUT: &str = "m1";
/// Media type of the artifact that carries one mbx object.
const ARTIFACT_TYPE: &str = "application/vnd.mbx.cache.v1";
/// Media type of an OCI image manifest. Registries accept this for artifacts.
const MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
/// The empty OCI config every artifact references.
const EMPTY_CONFIG_MEDIA_TYPE: &str = "application/vnd.oci.empty.v1+json";
/// Bytes of `{}`.
const EMPTY_CONFIG: &[u8] = b"{}";
/// SHA-256 of [`EMPTY_CONFIG`].
const EMPTY_CONFIG_DIGEST: &str =
    "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
/// Media type of the layer that holds the mbx object.
const LAYER_MEDIA_TYPE: &str = "application/vnd.mbx.object.v1";
/// Bytes of an error body read before giving up on a diagnosis.
/// The longest an action-result lookup waits out a throttling registry.
const LOOKUP_THROTTLE_DEADLINE: Duration = Duration::from_secs(60);
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
/// Redirects followed while fetching one blob.
const MAX_BLOB_REDIRECTS: usize = 4;
/// Tag used only to prove the repository answers. It is never written.
const CONNECTIVITY_PROBE_TAG: &str = "mbx-connectivity-probe";

/// Connection and credential settings for an OCI remote cache.
pub struct OciRemoteCacheConfig {
    /// Registry origin, such as `https://ghcr.io`.
    pub registry: Url,
    /// Repository inside the registry, such as `acme/app-cache`.
    pub repository: String,
    /// Namespace isolating one project's cache. It is part of every tag.
    pub namespace: String,
    /// Registry password or token. Absent means anonymous pulls.
    pub token: Option<String>,
    /// Maximum time allowed to establish a connection.
    pub connect_timeout: Duration,
    /// Maximum time without response progress for ordinary requests.
    pub read_timeout: Duration,
    /// Deadline for one blob download, spanning every retry attempt and the
    /// backoff between them rather than bounding a single attempt.
    pub download_timeout: Duration,
    /// Number of attempts after the initial request for retryable failures.
    pub retries: i64,
}

/// Kinds of object the cache stores. The letter is the one used in a tag.
#[derive(Clone, Copy)]
enum ObjectKind {
    Blob,
    ActionResult,
    ActionManifest,
}

impl ObjectKind {
    fn tag_letter(self) -> char {
        match self {
            Self::Blob => 'b',
            Self::ActionResult => 'r',
            Self::ActionManifest => 'm',
        }
    }
}

/// A registry bearer token and the scope it was issued for.
struct Bearer {
    token: String,
}

/// A client for ordinary requests, and one for uploads, which may take longer
/// to send than the read timeout of the first.
#[derive(Clone)]
struct ClientPair {
    ordinary: reqwest::Client,
    upload: reqwest::Client,
}

pub(crate) struct OciRemoteCache {
    /// For ordinary requests to the registry itself.
    client: reqwest::Client,
    /// For plain HTTP to this machine and for anything else. All of these are
    /// the same clients unless the registry itself is on loopback, since no
    /// other registry may send this one's credential to a loopback URL.
    loopback: ClientPair,
    outside: ClientPair,
    upload_idle_timeout: Duration,
    registry: Url,
    repository: String,
    namespace: String,
    /// First 16 hex digits of the namespace digest, which keeps tags short
    /// and inside the OCI tag alphabet.
    namespace_tag: String,
    token: Option<String>,
    bearer: Mutex<Option<Bearer>>,
    /// Latched once the empty config blob has been uploaded this session.
    config_uploaded: AtomicBool,
    /// Latched once a registry has refused a conditional manifest write.
    conditionals_disabled: AtomicBool,
    download_timeout: Duration,
    retries: i64,
    read_stall: StallBudget,
    write_stall: StallBudget,
    reachability: Reachability,
}

impl OciRemoteCache {
    fn upload_stays_on_registry(&self, url: &Url) -> bool {
        url.origin() == self.registry.origin()
    }

    /// The client for a URL the registry named, which may be on another host.
    pub(crate) fn client_for(&self, url: &Url) -> &reqwest::Client {
        &self.clients_for(url).ordinary
    }

    /// [`Self::client_for`] for an upload.
    fn upload_client_for(&self, url: &Url) -> &reqwest::Client {
        &self.clients_for(url).upload
    }

    fn clients_for(&self, url: &Url) -> &ClientPair {
        if is_loopback_http(url) {
            &self.loopback
        } else {
            &self.outside
        }
    }

    pub(crate) fn new(config: OciRemoteCacheConfig) -> Result<Self> {
        validate_registry(&config.registry)?;
        validate_repository(&config.repository)?;
        if config.namespace.trim().is_empty() {
            bail!("a remote cache namespace is required when a URL is set");
        }
        let registry = config.registry;
        let clients = |destination: &Url| -> Result<_> {
            let builder =
                || client_builder(destination, config.connect_timeout, config.read_timeout);
            Ok(ClientPair {
                ordinary: builder().read_timeout(config.read_timeout).build()?,
                upload: builder().build()?,
            })
        };
        // A loopback registry can still name a token service or blob storage
        // elsewhere, which may only be reachable through a proxy, and one that
        // uses HTTPS can name a token service on plain HTTP beside it.
        let outside = clients(&"https://outside.invalid".parse()?)?;
        let loopback = if registry.host_str().is_some_and(is_loopback_host) {
            clients(&"http://localhost".parse()?)?
        } else {
            outside.clone()
        };
        let client = if is_loopback_http(&registry) {
            loopback.ordinary.clone()
        } else {
            outside.ordinary.clone()
        };
        Ok(Self {
            reachability: Reachability::new(client.clone(), registry.clone()),
            client,
            loopback,
            outside,
            upload_idle_timeout: config.read_timeout,
            registry,
            repository: config.repository,
            namespace_tag: namespace_tag(&config.namespace),
            namespace: config.namespace,
            token: config.token.filter(|token| !token.trim().is_empty()),
            bearer: Mutex::new(None),
            config_uploaded: AtomicBool::new(false),
            conditionals_disabled: AtomicBool::new(false),
            download_timeout: config.download_timeout,
            retries: config.retries,
            read_stall: StallBudget::new("reads"),
            write_stall: StallBudget::new("uploads"),
        })
    }

    pub(crate) fn set_read_stall_budget(&mut self, budget: Duration) {
        self.read_stall.set_budget(budget);
    }

    pub(crate) fn set_write_stall_budget(&mut self, budget: Duration) {
        self.write_stall.set_budget(budget);
    }

    pub(crate) fn writes_abandoned(&self) -> bool {
        self.write_stall.abandoned()
    }

    pub(crate) fn is_unreachable(&self) -> bool {
        self.reachability.is_unreachable()
    }

    async fn write_attempt<T>(&self, attempt: impl Future<Output = Result<T>>) -> Result<T> {
        self.write_stall.attempt(attempt).await
    }

    async fn read_with_budget<T>(&self, read: impl Future<Output = Result<T>>) -> Result<T> {
        self.read_stall.check()?;
        let started_at = Instant::now();
        let result = read.await;
        if result.is_err() {
            self.read_stall.charge(started_at.elapsed());
        }
        result
    }

    fn tag(&self, kind: ObjectKind, digest: &CacheDigest) -> Result<String> {
        digest.validate()?;
        if matches!(kind, ObjectKind::ActionResult | ObjectKind::ActionManifest)
            && digest.algorithm != "blake3"
        {
            bail!("remote cache action keys must use blake3");
        }
        let tag = format!(
            "{LAYOUT}-{}-{}-{}-{}",
            self.namespace_tag,
            kind.tag_letter(),
            digest.hash,
            digest.size
        );
        if tag.len() > 128 {
            bail!("remote cache tag {tag} is longer than an OCI tag");
        }
        Ok(tag)
    }

    fn registry_url(&self, path: &str) -> Result<Url> {
        self.registry
            .join(path)
            .map_err(|error| err!("invalid registry URL for {path}: {error}"))
    }

    fn repo_url(&self, suffix: &str) -> Result<Url> {
        self.registry_url(&format!("v2/{}/{suffix}", self.repository))
    }

    fn wants_push(&self) -> bool {
        self.token.is_some()
    }

    fn scope(&self) -> String {
        let actions = if self.wants_push() {
            "pull,push"
        } else {
            "pull"
        };
        format!("repository:{}:{actions}", self.repository)
    }

    /// Prove the registry answers and this client can read the repository.
    pub(crate) async fn check_connection(&self) -> Result<()> {
        let url = self.repo_url(&format!("manifests/{CONNECTIVITY_PROBE_TAG}"))?;
        retry_async("GET", &url, self.retries, || async {
            let response = self
                .registry_request(
                    &self.client,
                    reqwest::Method::GET,
                    &url,
                    MANIFEST_MEDIA_TYPE,
                    None,
                )
                .await?;
            match response.status() {
                StatusCode::OK | StatusCode::NOT_FOUND => Ok(()),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    let failure = FailedRequest::read(response, self.upload_idle_timeout).await;
                    bail!(
                        "the OCI registry refused access to {url}: {}. {}",
                        failure.status,
                        self.access_hint()
                    );
                }
                _ => Err(FailedRequest::read(response, self.upload_idle_timeout)
                    .await
                    .report("connect to", &url)),
            }
        })
        .await
    }

    fn access_hint(&self) -> &'static str {
        if self.token.is_some() {
            "Check the registry token and that it can read this repository"
        } else {
            "This client has no registry token, so only a public repository can be read. \
             Set MBX_REMOTE_TOKEN, or GITHUB_TOKEN for ghcr.io"
        }
    }

    pub(crate) async fn get_blob(
        &self,
        digest: &CacheDigest,
        _media_type: &'static str,
    ) -> Result<Vec<u8>> {
        if digest.size > MAX_REMOTE_JSON_BYTES {
            bail!(
                "remote cache in-memory blob declared {} bytes, over the {} byte limit",
                digest.size,
                MAX_REMOTE_JSON_BYTES
            );
        }
        let bytes = self
            .read_with_budget(self.fetch_object(ObjectKind::Blob, digest))
            .await?
            .ok_or_else(|| {
                err!("remote cache blob {} is absent", digest.hash).wrap_err(RemoteBlobAbsent)
            })?;
        if !digest.matches_bytes(&bytes)? {
            bail!("remote cache blob failed digest verification");
        }
        Ok(bytes)
    }

    pub(crate) async fn get_blob_file(
        &self,
        digest: &CacheDigest,
        staging_dir: &Path,
    ) -> Result<tempfile::NamedTempFile> {
        self.read_stall.check()?;
        if digest.size > MAX_REMOTE_BLOB_BYTES {
            bail!(
                "remote cache blob declared {} bytes, over the {} byte limit",
                digest.size,
                MAX_REMOTE_BLOB_BYTES
            );
        }
        let url = self.repo_url(&format!(
            "manifests/{}",
            self.tag(ObjectKind::Blob, digest)?
        ))?;
        let download = retry_async("GET", &url, self.retries, || async {
            let Some(manifest) = self.fetch_manifest(ObjectKind::Blob, digest).await? else {
                return Err(
                    err!("failed to read {url}: 404 Not Found").wrap_err(crate::RemoteBlobAbsent)
                );
            };
            self.write_layer_file(&manifest, digest, staging_dir).await
        });
        let download_timeout = self.download_timeout;
        let started_at = Instant::now();
        let result = tokio::time::timeout(download_timeout, download)
            .await
            .map_err(|_| {
                err!(
                    "remote cache blob download for {url} exceeded its {download_timeout:?} budget across all attempts"
                )
            })
            .and_then(|result| result);
        if result.is_err() {
            self.read_stall.charge(started_at.elapsed());
        }
        result
    }

    pub(crate) async fn get_action_result(
        &self,
        action: &CacheDigest,
    ) -> Result<Option<RemoteActionResult>> {
        // Action results and task manifests stay readable after failed blob
        // downloads spend the read budget. Those lookups repair records and
        // merge predictions, and the other backends leave them outside it.
        let Some(bytes) = self.fetch_object(ObjectKind::ActionResult, action).await? else {
            return Ok(None);
        };
        if bytes.len() as u64 > MAX_REMOTE_JSON_BYTES {
            bail!("remote action result is larger than the JSON limit");
        }
        let result = serde_json::from_slice::<RemoteActionResult>(&bytes)?;
        if result.version != 1 || result.action != *action {
            bail!("remote action result does not match requested action");
        }
        Ok(Some(result))
    }

    pub(crate) async fn put_action_result(&self, result: &RemoteActionResult) -> Result<()> {
        let body = serde_json::to_vec(result)?;
        let url = self.repo_url("manifests/action-result")?;
        retry_async_within(Some(&self.write_stall), "PUT", &url, self.retries, || {
            self.write_attempt(self.publish_named(
                ObjectKind::ActionResult,
                &result.action,
                &body,
                false,
            ))
        })
        .await
    }

    pub(crate) async fn replace_action_result(
        &self,
        result: &RemoteActionResult,
        broken: &[RemoteActionResult],
    ) -> Result<()> {
        let url = self.repo_url("manifests/replace")?;
        retry_async_within(Some(&self.write_stall), "PUT", &url, self.retries, || {
            self.write_attempt(async {
                if let Some(current) = self.get_action_result(&result.action).await?
                    && !broken.contains(&current)
                {
                    return Ok(());
                }
                let body = serde_json::to_vec(result)?;
                self.publish_named(ObjectKind::ActionResult, &result.action, &body, true)
                    .await
            })
        })
        .await
    }

    /// Run a lookup that shares the uploads' pause: it waits the pause out
    /// before each attempt, retries 429s without spending its ordinary
    /// retries, and gives up as a whole after [`LOOKUP_THROTTLE_DEADLINE`].
    /// A lookup holds a transfer permit and a compile may be waiting on it,
    /// and a miss only costs a local build, so pauses are bounded too. It is a
    /// read, so it stays available after uploads are abandoned.
    async fn throttled_lookup<T, F, Fut>(
        &self,
        url: &Url,
        deadline: Duration,
        attempt: F,
    ) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        // The deadline bounds the time since the registry first throttled this
        // lookup, not the whole read: a healthy download that keeps making
        // progress is not what it is for. It is checked before every wait and
        // attempt, so it ends waits and never a request on the wire.
        let limit = LookupDeadline::new(deadline);
        let result = LOOKUP_DEADLINE
            .scope(limit, async {
                retry_async_throttled("GET", url, self.retries, || async {
                    // Before each attempt, whether or not a pause is left to
                    // wait out, so a lookup past its deadline stops even after
                    // uploads were abandoned.
                    LOOKUP_DEADLINE.with(LookupDeadline::check)?;
                    self.write_stall.pause_remaining().await?;
                    let outcome = attempt().await;
                    if let Err(error) = &outcome
                        && crate::is_registry_throttled(error)
                    {
                        LOOKUP_DEADLINE.with(LookupDeadline::note_throttled);
                    }
                    outcome
                })
                .await
            })
            .await;
        if result.is_ok() {
            self.write_stall.succeeded();
        }
        result
    }

    pub(crate) async fn get_action_manifest(
        &self,
        key: &CacheDigest,
    ) -> Result<Option<RemoteActionManifest>> {
        let tag = self.tag(ObjectKind::ActionManifest, key)?;
        let url = self.repo_url(&format!("manifests/{tag}"))?;
        // The read that rebuilds a task manifest also feeds its publication, so
        // it may use the whole throttle allowance that the uploads have.
        let deadline = self
            .write_stall
            .throttle_allowance()
            .max(LOOKUP_THROTTLE_DEADLINE);
        self.throttled_lookup(&url, deadline, || async {
            let response = self
                .registry_request(
                    &self.client,
                    reqwest::Method::GET,
                    &url,
                    MANIFEST_MEDIA_TYPE,
                    None,
                )
                .await?;
            if response.status() == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !response.status().is_success() {
                return Err(FailedRequest::read(response, self.upload_idle_timeout)
                    .await
                    .report("read", &url));
            }
            let etag = manifest_etag(response.headers())?;
            let manifest = read_manifest(response).await?;
            self.write_stall.pause_remaining().await?;
            let Some(bytes) = self.fetch_layer(&manifest, MAX_REMOTE_JSON_BYTES).await? else {
                return Ok(None);
            };
            Ok(Some(RemoteActionManifest { bytes, etag }))
        })
        .await
    }

    pub(crate) async fn put_action_manifest(
        &self,
        _key: &CacheDigest,
        _bytes: &[u8],
        _expected_etag: Option<&str>,
    ) -> Result<ManifestPutOutcome> {
        // A registry can accept the PUT and ignore If-Match or If-None-Match.
        // A later read cannot tell that from a write nobody raced, and the
        // overwrite has already replaced the newer manifest. The caller
        // re-reads and merges immediately before an unconditional write.
        Ok(ManifestPutOutcome::ConditionsUnsupported)
    }

    pub(crate) fn manifest_writes_are_conditional(&self) -> bool {
        false
    }

    pub(crate) async fn put_action_manifest_unconditionally<F, Fut>(
        &self,
        key: &CacheDigest,
        manifest: F,
    ) -> Result<()>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<u8>>>,
    {
        let tag = self.tag(ObjectKind::ActionManifest, key)?;
        let url = self.repo_url(&format!("manifests/{tag}"))?;
        let manifest = &manifest;
        retry_async_within(
            Some(&self.write_stall),
            "PUT",
            &url,
            self.retries,
            || async {
                self.write_stall.check()?;
                // The read that rebuilds the manifest is a GET, which the
                // pause does not gate, so wait it out here.
                self.write_stall.wait_out_pause().await?;
                let body = match manifest().await {
                    Ok(body) => body,
                    Err(error) => return Ok(Err(error)),
                };
                self.write_attempt(async {
                    self.publish_named(ObjectKind::ActionManifest, key, &body, true)
                        .await
                })
                .await
                .map(Ok)
            },
        )
        .await??;
        if !self.conditionals_disabled.swap(true, Ordering::Relaxed) {
            warn!(
                "OCI task manifests are updated by re-reading and merging just before each write; \
                 a registry can ignore conditional headers and still accept the write. \
                 Blobs and action results are content-addressed, so this is safe; \
                 concurrent task manifest updates can lose predictions, which costs prefetch \
                 coverage on later builds"
            );
        }
        Ok(())
    }

    pub(crate) async fn put_blob(&self, upload: &BlobUpload) -> Result<()> {
        upload.digest.validate()?;
        let url = self.repo_url("blobs/uploads")?;
        retry_async_within(Some(&self.write_stall), "PUT", &url, self.retries, || {
            self.write_attempt(self.publish_blob(upload))
        })
        .await
    }

    async fn publish_blob(&self, upload: &BlobUpload) -> Result<()> {
        self.require_token()?;
        if self
            .published_layer_present(ObjectKind::Blob, &upload.digest)
            .await?
        {
            return Ok(());
        }
        let layer = match &upload.source {
            BlobSource::Bytes(bytes) => {
                if !upload.digest.matches_bytes(bytes)? {
                    bail!(
                        "the local copy of {} no longer matches it",
                        upload.digest.hash
                    );
                }
                let digest = sha256_digest(bytes);
                if !self.blob_exists(&digest).await? {
                    self.upload_blob(&digest, RegistryBody::Bytes(bytes))
                        .await?;
                }
                digest
            }
            BlobSource::File(file) => self.publish_blob_file(file.path(), &upload.digest).await?,
            BlobSource::Path(path) => self.publish_blob_file(path, &upload.digest).await?,
        };
        self.ensure_config().await?;
        let tag = self.tag(ObjectKind::Blob, &upload.digest)?;
        let url = self.repo_url(&format!("manifests/{tag}"))?;
        let size = upload.digest.size;
        let manifest = artifact_manifest_for(&self.namespace, "blob", &layer, size);
        let response = self
            .registry_request_headers(
                &self.client,
                reqwest::Method::PUT,
                &url,
                &[(CONTENT_TYPE, MANIFEST_MEDIA_TYPE.to_string())],
                Some(&manifest),
            )
            .await?;
        if response.status().is_success() {
            return Ok(());
        }
        Err(FailedRequest::read(response, self.upload_idle_timeout)
            .await
            .report("store", &url))
    }

    async fn publish_blob_file(&self, path: &Path, digest: &CacheDigest) -> Result<String> {
        let path = path.to_path_buf();
        let digest = digest.clone();
        let (intact, layer) = tokio::task::spawn_blocking({
            let path = path.clone();
            let digest = digest.clone();
            move || {
                let intact = digest.matches_file(&path)?;
                let layer = sha256_file(&path)?;
                Ok::<_, jdx_err::Report>((intact, layer))
            }
        })
        .await??;
        if !intact {
            bail!("the local copy of {} no longer matches it", digest.hash);
        }
        if !self.blob_exists(&layer).await? {
            self.upload_blob(&layer, RegistryBody::Path(&path)).await?;
        }
        Ok(layer)
    }

    pub(crate) async fn get_action_results(
        &self,
        actions: &[CacheDigest],
    ) -> Result<Option<Vec<RemoteActionResult>>> {
        Ok(actions.is_empty().then(Vec::new))
    }

    pub(crate) async fn action_batch_limit(&self) -> Result<Option<usize>> {
        Ok(None)
    }

    pub(crate) async fn get_blob_pack(
        &self,
        _digests: &[CacheDigest],
        _staging_dir: &Path,
    ) -> Result<Option<RemoteBlobPack>> {
        Ok(None)
    }

    pub(crate) async fn get_blob_pack_with_limit(
        &self,
        _digests: &[CacheDigest],
        _staging_dir: &Path,
        _max_bytes: u64,
    ) -> Result<Option<RemoteBlobPack>> {
        Ok(None)
    }

    pub(crate) async fn blob_pack_upload_limits(&self) -> Result<Option<crate::BlobPackLimits>> {
        Ok(None)
    }

    pub(crate) async fn put_blob_pack(
        &self,
        uploads: &[BlobUpload],
    ) -> Result<Option<BlobPackReceipt>> {
        Ok(uploads.is_empty().then_some(BlobPackReceipt {
            created: 0,
            existing: 0,
        }))
    }

    /// Fetch the layer named by the tag for `digest`, or `None` on a miss.
    async fn fetch_object(
        &self,
        kind: ObjectKind,
        digest: &CacheDigest,
    ) -> Result<Option<Vec<u8>>> {
        let tag = self.tag(kind, digest)?;
        let url = self.repo_url(&format!("manifests/{tag}"))?;
        let attempt = || async {
            let Some(manifest) = self.fetch_manifest(kind, digest).await? else {
                return Ok(None);
            };
            let limit = layer_byte_limit(kind, digest)?;
            if !matches!(kind, ObjectKind::Blob) {
                self.write_stall.pause_remaining().await?;
            }
            match self.fetch_layer(&manifest, limit).await? {
                Some(bytes) => Ok(Some(bytes)),
                None if matches!(kind, ObjectKind::Blob) => {
                    Err(err!("remote cache blob {} is absent", digest.hash)
                        .wrap_err(RemoteBlobAbsent))
                }
                None => Ok(None),
            }
        };
        if matches!(kind, ObjectKind::Blob) {
            return retry_async("GET", &url, self.retries, attempt).await;
        }
        // Action results are looked up while uploads are being published.
        // Blob reads keep the ordinary retries.
        self.throttled_lookup(&url, LOOKUP_THROTTLE_DEADLINE, attempt)
            .await
    }

    /// Whether the tag exists and still names a layer the registry holds.
    async fn published_layer_present(
        &self,
        kind: ObjectKind,
        digest: &CacheDigest,
    ) -> Result<bool> {
        let Some(manifest) = self.fetch_manifest(kind, digest).await? else {
            return Ok(false);
        };
        let Some(layer) = manifest.layers.first() else {
            return Ok(false);
        };
        self.blob_exists(&layer.digest).await
    }

    async fn fetch_manifest(
        &self,
        kind: ObjectKind,
        digest: &CacheDigest,
    ) -> Result<Option<ArtifactManifest>> {
        let tag = self.tag(kind, digest)?;
        let url = self.repo_url(&format!("manifests/{tag}"))?;
        let response = self
            .registry_request(
                &self.client,
                reqwest::Method::GET,
                &url,
                MANIFEST_MEDIA_TYPE,
                None,
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(FailedRequest::read(response, self.upload_idle_timeout)
                .await
                .report("read", &url));
        }
        let manifest = read_manifest(response).await?;
        if manifest
            .annotations
            .get("dev.mbx.namespace")
            .is_some_and(|namespace| namespace != &self.namespace)
        {
            bail!("remote cache object belongs to another namespace");
        }
        Ok(Some(manifest))
    }

    async fn open_layer(
        &self,
        layer: &ArtifactLayer,
        max_bytes: u64,
    ) -> Result<Option<(reqwest::Response, Url)>> {
        if layer.size > max_bytes {
            bail!(
                "OCI blob declared {} bytes, over the {} byte limit",
                layer.size,
                max_bytes
            );
        }
        let url = self.repo_url(&format!("blobs/{}", layer.digest))?;
        let mut response = self
            .registry_request(
                &self.client,
                reqwest::Method::GET,
                &url,
                LAYER_MEDIA_TYPE,
                None,
            )
            .await?;
        let mut current = url.clone();
        let mut hops = 0;
        while response.status().is_redirection() {
            hops += 1;
            if hops > MAX_BLOB_REDIRECTS {
                bail!("OCI blob download from {url} redirected too many times");
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| err!("OCI blob redirect from {url} has no Location"))?;
            current = current.join(location)?;
            validate_blob_redirect(&current)?;
            // The storage URL is authorized by the redirect itself. Sending the
            // registry token to that host would leak it.
            response = self
                .reachability
                .send(self.client_for(&current).get(current.clone()))
                .await?;
            self.note_throttle(&response);
        }
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(FailedRequest::read(response, self.upload_idle_timeout)
                .await
                .report("read", &url));
        }
        Ok(Some((response, url)))
    }

    async fn fetch_layer(
        &self,
        manifest: &ArtifactManifest,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>> {
        let layer = manifest
            .layers
            .first()
            .ok_or_else(|| err!("OCI cache manifest has no layer"))?;
        let Some((mut response, _)) = self.open_layer(layer, max_bytes).await? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        let mut hasher = Sha256::new();
        let limit = layer.size.min(max_bytes);
        while let Some(chunk) = response.chunk().await? {
            if bytes.len() as u64 + chunk.len() as u64 > limit {
                bail!("OCI blob exceeded the size named by its manifest");
            }
            hasher.update(&chunk);
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() as u64 != layer.size {
            bail!("OCI blob size does not match its manifest");
        }
        let digest = format!("sha256:{}", hex::encode(hasher.finalize()));
        if digest != layer.digest {
            bail!("OCI blob failed SHA-256 verification");
        }
        Ok(Some(bytes))
    }

    async fn write_layer_file(
        &self,
        manifest: &ArtifactManifest,
        digest: &CacheDigest,
        staging_dir: &Path,
    ) -> Result<tempfile::NamedTempFile> {
        let layer = manifest
            .layers
            .first()
            .ok_or_else(|| err!("OCI cache manifest has no layer"))?;
        if layer.size != digest.size {
            bail!("OCI blob size does not match its digest");
        }
        let Some((mut response, _)) = self.open_layer(layer, digest.size).await? else {
            return Err(
                err!("remote cache blob {} is absent", digest.hash).wrap_err(RemoteBlobAbsent)
            );
        };
        std::fs::create_dir_all(staging_dir)?;
        let temporary = crate::shared_tempfile_builder().tempfile_in(staging_dir)?;
        let mut output = tokio::fs::File::from_std(temporary.reopen()?);
        let mut written = 0u64;
        let mut hasher = Sha256::new();
        while let Some(chunk) = response.chunk().await? {
            written += chunk.len() as u64;
            if written > digest.size {
                bail!("remote cache blob exceeded the size of its digest");
            }
            hasher.update(&chunk);
            output.write_all(&chunk).await?;
        }
        output.flush().await?;
        drop(output);
        if written != digest.size {
            bail!("OCI blob size does not match its manifest");
        }
        let transport = format!("sha256:{}", hex::encode(hasher.finalize()));
        if transport != layer.digest {
            bail!("OCI blob failed SHA-256 verification");
        }
        if !digest.matches_file(temporary.path())? {
            bail!("remote cache blob failed digest verification");
        }
        Ok(temporary)
    }

    /// Publish `bytes` under the tag for `digest`.
    ///
    /// An immutable record that is already there is left alone. A replace
    /// overwrites the tag after the new layer is uploaded.
    async fn publish_named(
        &self,
        kind: ObjectKind,
        digest: &CacheDigest,
        bytes: &[u8],
        replace: bool,
    ) -> Result<()> {
        self.require_token()?;
        if !replace && self.published_layer_present(kind, digest).await? {
            return Ok(());
        }
        self.publish_layer(bytes).await?;
        self.ensure_config().await?;
        let tag = self.tag(kind, digest)?;
        let url = self.repo_url(&format!("manifests/{tag}"))?;
        let manifest = artifact_manifest(&self.namespace, kind_name(kind), bytes);
        let response = self
            .registry_request_headers(
                &self.client,
                reqwest::Method::PUT,
                &url,
                &[(CONTENT_TYPE, MANIFEST_MEDIA_TYPE.to_string())],
                Some(&manifest),
            )
            .await?;
        if response.status().is_success() {
            return Ok(());
        }
        Err(FailedRequest::read(response, self.upload_idle_timeout)
            .await
            .report("store", &url))
    }

    async fn publish_layer(&self, bytes: &[u8]) -> Result<()> {
        let digest = sha256_digest(bytes);
        if self.blob_exists(&digest).await? {
            return Ok(());
        }
        self.upload_blob(&digest, RegistryBody::Bytes(bytes)).await
    }

    async fn ensure_config(&self) -> Result<()> {
        if self.config_uploaded.load(Ordering::Relaxed) {
            return Ok(());
        }
        if !self.blob_exists(EMPTY_CONFIG_DIGEST).await? {
            self.upload_blob(EMPTY_CONFIG_DIGEST, RegistryBody::Bytes(EMPTY_CONFIG))
                .await?;
        }
        self.config_uploaded.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn blob_exists(&self, digest: &str) -> Result<bool> {
        let url = self.repo_url(&format!("blobs/{digest}"))?;
        let mut response = self
            .registry_request(
                &self.client,
                reqwest::Method::HEAD,
                &url,
                LAYER_MEDIA_TYPE,
                None,
            )
            .await?;
        let mut current = url.clone();
        let mut hops = 0;
        while response.status().is_redirection() {
            hops += 1;
            if hops > MAX_BLOB_REDIRECTS {
                bail!("OCI blob lookup from {url} redirected too many times");
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| err!("OCI blob redirect from {url} has no Location"))?;
            current = current.join(location)?;
            validate_blob_redirect(&current)?;
            // Storage hosts authorize the redirect itself. A ranged GET is used
            // because some of them answer HEAD with a redirect and GET with the
            // object. The range keeps that probe from downloading the blob.
            response = self
                .reachability
                .send(
                    self.client_for(&current)
                        .get(current.clone())
                        .header(RANGE, "bytes=0-0"),
                )
                .await?;
            self.note_throttle(&response);
        }
        match response.status() {
            StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE => {
                Ok(true)
            }
            StatusCode::NOT_FOUND => Ok(false),
            _ => Err(FailedRequest::read(response, self.upload_idle_timeout)
                .await
                .report("check", &url)),
        }
    }

    async fn upload_blob(&self, digest: &str, body: RegistryBody<'_>) -> Result<()> {
        let start = self.repo_url("blobs/uploads/")?;
        // Bearer setup keeps its own request timeouts. The upload-start
        // deadline covers only the POST that returns the upload Location.
        self.ensure_bearer().await?;
        // Wait out a pause before the start deadline begins: a registry that
        // asked for a break must not make the wait look like a stalled upload.
        self.write_stall.wait_out_pause().await?;
        let accept = [(reqwest::header::ACCEPT, LAYER_MEDIA_TYPE.to_string())];
        let response = tokio::time::timeout(
            self.upload_idle_timeout,
            self.registry_request_body(RegistryCall {
                client: &self.client,
                method: reqwest::Method::POST,
                url: &start,
                headers: &accept,
                body: RegistryBody::None,
                length: None,
                timer: None,
                gated: false,
            }),
        )
        .await
        .map_err(|_| {
            jdx_err::Report::new(TransientRequest::Other(
                "the upload start stopped making progress",
            ))
            .wrap_err(format!(
                "OCI blob upload start from {start} exceeded its {:?} budget",
                self.upload_idle_timeout
            ))
        })??;
        if response.status() != StatusCode::ACCEPTED && !response.status().is_success() {
            return Err(FailedRequest::read(response, self.upload_idle_timeout)
                .await
                .report("start upload to", &start));
        }
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| err!("OCI blob upload from {start} returned no Location"))?;
        let mut upload = start.join(location)?;
        upload.query_pairs_mut().append_pair("digest", digest);
        validate_blob_redirect(&upload)?;
        let length = match body {
            RegistryBody::Bytes(bytes) => bytes.len() as u64,
            RegistryBody::Path(path) => tokio::fs::metadata(path).await?.len(),
            RegistryBody::None => 0,
        };
        // The delegated completion request honours a pause that began while
        // the start request was in flight.
        self.write_stall.wait_out_pause().await?;
        let timer = UploadTimer::new(self.upload_idle_timeout);
        let headers = [(CONTENT_TYPE, "application/octet-stream".to_string())];
        let call = RegistryCall {
            client: self.upload_client_for(&upload),
            method: reqwest::Method::PUT,
            url: &upload,
            headers: &headers,
            body,
            length: Some(length),
            timer: Some(&timer),
            gated: true,
        };
        let response = if self.upload_stays_on_registry(&upload) {
            self.registry_request_body(call).await?
        } else {
            // A delegated upload URL is authorized by the registry's Location.
            // The registry bearer stays on the registry.
            let request = self.request_with_body(&call).await?;
            let response = timer.bound(self.reachability.send(request)).await?;
            self.note_throttle(&response);
            response
        };
        if response.status().is_success() {
            return Ok(());
        }
        Err(FailedRequest::read(response, self.upload_idle_timeout)
            .await
            .report("store", &upload))
    }

    fn require_token(&self) -> Result<()> {
        if self.token.is_some() {
            Ok(())
        } else {
            bail!(
                "an oci:// remote cache needs a registry token to publish; \
                 set MBX_REMOTE_TOKEN, or GITHUB_TOKEN for ghcr.io"
            )
        }
    }

    async fn registry_request(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        url: &Url,
        accept: &str,
        body: Option<&[u8]>,
    ) -> Result<reqwest::Response> {
        self.registry_request_headers(
            client,
            method,
            url,
            &[(reqwest::header::ACCEPT, accept.to_string())],
            body,
        )
        .await
    }

    async fn registry_request_headers(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        url: &Url,
        headers: &[(reqwest::header::HeaderName, String)],
        body: Option<&[u8]>,
    ) -> Result<reqwest::Response> {
        let length = body.map(|body| body.len() as u64);
        let body = match body {
            Some(body) => RegistryBody::Bytes(body),
            None => RegistryBody::None,
        };
        self.registry_request_body(RegistryCall {
            client,
            method,
            url,
            headers,
            body,
            length,
            timer: None,
            gated: true,
        })
        .await
    }

    async fn registry_request_body(&self, call: RegistryCall<'_>) -> Result<reqwest::Response> {
        // An upload runs several requests inside one attempt, so the pause a
        // 429 started has to be honoured before each of them, not only
        // before the first.
        if call.gated && call.method != reqwest::Method::GET {
            self.write_stall.wait_out_pause().await?;
        }
        self.ensure_bearer().await?;
        let request = self.authorize(self.request_with_body(&call).await?).await?;
        let response = match call.timer {
            Some(timer) => timer.bound(self.reachability.send(request)).await?,
            None => self.reachability.send(request).await?,
        };
        self.note_throttle(&response);
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        // The token expired or the first probe was anonymous. Fetch a new one
        // and send the same body again.
        *self.bearer.lock().unwrap() = None;
        self.ensure_bearer_from(response).await?;
        let request = self.authorize(self.request_with_body(&call).await?).await?;
        let response = match call.timer {
            Some(timer) => timer.bound(self.reachability.send(request)).await?,
            None => self.reachability.send(request).await?,
        };
        self.note_throttle(&response);
        Ok(response)
    }

    /// Start the shared pause when the registry answers 429. Every response
    /// is recorded here, once, wherever its error later surfaces.
    fn note_throttle(&self, response: &reqwest::Response) {
        if response.status() != StatusCode::TOO_MANY_REQUESTS {
            return;
        }
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after);
        self.write_stall.throttled(retry_after);
    }

    async fn request_with_body(&self, call: &RegistryCall<'_>) -> Result<reqwest::RequestBuilder> {
        let mut request = call.client.request(call.method.clone(), call.url.clone());
        for (name, value) in call.headers {
            request = request.header(name, value);
        }
        if let Some(length) = call.length {
            request = request.header(CONTENT_LENGTH, length);
        }
        match call.body {
            RegistryBody::None => {}
            RegistryBody::Bytes(bytes) => {
                let body = match call.timer {
                    Some(timer) => timer.bytes(bytes::Bytes::copy_from_slice(bytes)),
                    None => reqwest::Body::from(bytes.to_vec()),
                };
                request = request.body(body);
            }
            RegistryBody::Path(path) => {
                let timer = call
                    .timer
                    .ok_or_else(|| err!("a file upload needs an upload timer"))?;
                let file = tokio::fs::File::open(path).await?;
                request = request.body(timer.stream(tokio_util::io::ReaderStream::new(file)));
            }
        }
        Ok(request)
    }

    async fn authorize(
        &self,
        mut request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder> {
        self.reachability.check()?;
        if let Some(bearer) = self.bearer.lock().unwrap().as_ref() {
            request = request.header(AUTHORIZATION, format!("Bearer {}", bearer.token));
        }
        Ok(request)
    }

    async fn ensure_bearer(&self) -> Result<()> {
        if self.bearer.lock().unwrap().is_some() {
            return Ok(());
        }
        let probe = self.registry_url("v2/")?;
        let response = self.reachability.send(self.client.get(probe)).await?;
        self.note_throttle(&response);
        if response.status().is_success() {
            return Ok(());
        }
        if response.status() != StatusCode::UNAUTHORIZED {
            return Err(FailedRequest::read(response, self.upload_idle_timeout)
                .await
                .report("authenticate to", &self.registry));
        }
        self.ensure_bearer_from(response).await
    }

    async fn ensure_bearer_from(&self, response: reqwest::Response) -> Result<()> {
        let challenge = response
            .headers()
            .get(WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| err!("the OCI registry asked for authentication without a challenge"))?;
        let challenge = BearerChallenge::parse(challenge)?;
        validate_token_realm(&self.registry, &challenge.realm)?;
        // The registry root often challenges with a placeholder repository.
        // This client only ever reads or writes the configured repository, so
        // the token request uses that scope rather than the root challenge.
        let scope = self.scope();
        let mut token_url = challenge.realm;
        {
            let mut query = token_url.query_pairs_mut();
            if let Some(service) = &challenge.service {
                query.append_pair("service", service);
            }
            query.append_pair("scope", &scope);
        }
        let mut request = self.client_for(&token_url).get(token_url.clone());
        if let Some(token) = &self.token {
            let basic = base64::engine::general_purpose::STANDARD.encode(format!("token:{token}"));
            request = request.header(AUTHORIZATION, format!("Basic {basic}"));
        }
        let response = self.reachability.send(request).await?;
        self.note_throttle(&response);
        if !response.status().is_success() {
            return Err(FailedRequest::read(response, self.upload_idle_timeout)
                .await
                .report("authenticate to", &token_url));
        }
        let body = read_bounded_json(response, "registry token").await?;
        let issued: TokenResponse = serde_json::from_slice(&body)?;
        let token = issued
            .token
            .or(issued.access_token)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| err!("the OCI registry token response contained no token"))?;
        *self.bearer.lock().unwrap() = Some(Bearer { token });
        Ok(())
    }
}

fn kind_name(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Blob => "blob",
        ObjectKind::ActionResult => "action-result",
        ObjectKind::ActionManifest => "action-manifest",
    }
}

fn layer_byte_limit(kind: ObjectKind, digest: &CacheDigest) -> Result<u64> {
    match kind {
        ObjectKind::Blob => {
            if digest.size > MAX_REMOTE_BLOB_BYTES {
                bail!(
                    "remote cache blob declared {} bytes, over the {} byte limit",
                    digest.size,
                    MAX_REMOTE_BLOB_BYTES
                );
            }
            Ok(digest.size)
        }
        ObjectKind::ActionResult | ObjectKind::ActionManifest => Ok(MAX_REMOTE_JSON_BYTES),
    }
}

fn namespace_tag(namespace: &str) -> String {
    blake3::hash(namespace.trim().as_bytes()).to_hex()[..16].to_string()
}

fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

fn artifact_manifest(namespace: &str, kind: &str, bytes: &[u8]) -> Vec<u8> {
    artifact_manifest_for(namespace, kind, &sha256_digest(bytes), bytes.len() as u64)
}

fn artifact_manifest_for(namespace: &str, kind: &str, digest: &str, size: u64) -> Vec<u8> {
    serde_json::json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_MEDIA_TYPE,
        "artifactType": ARTIFACT_TYPE,
        "config": {
            "mediaType": EMPTY_CONFIG_MEDIA_TYPE,
            "digest": EMPTY_CONFIG_DIGEST,
            "size": EMPTY_CONFIG.len(),
        },
        "layers": [{
            "mediaType": LAYER_MEDIA_TYPE,
            "digest": digest,
            "size": size,
        }],
        "annotations": {
            "dev.mbx.namespace": namespace,
            "dev.mbx.kind": kind,
        },
    })
    .to_string()
    .into_bytes()
}

#[derive(Clone, Copy)]
enum RegistryBody<'a> {
    None,
    Bytes(&'a [u8]),
    Path(&'a Path),
}

struct RegistryCall<'a> {
    client: &'a reqwest::Client,
    method: reqwest::Method,
    url: &'a Url,
    headers: &'a [(reqwest::header::HeaderName, String)],
    body: RegistryBody<'a>,
    length: Option<u64>,
    timer: Option<&'a UploadTimer>,
    /// Whether to wait out the shared pause first. A caller that already did,
    /// and then bounds the request with a deadline, turns it off.
    gated: bool,
}

#[derive(Deserialize)]
struct ArtifactManifest {
    layers: Vec<ArtifactLayer>,
    #[serde(default)]
    annotations: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct ArtifactLayer {
    digest: String,
    size: u64,
}

#[derive(Deserialize)]
struct TokenResponse {
    token: Option<String>,
    access_token: Option<String>,
}

struct BearerChallenge {
    realm: Url,
    service: Option<String>,
    /// Parsed so a quoted scope can contain commas. Token requests use the
    /// configured repository scope instead of the challenge's placeholder.
    #[allow(dead_code)]
    scope: Option<String>,
}

impl BearerChallenge {
    fn parse(header: &str) -> Result<Self> {
        let header = header.trim();
        let rest = header
            .strip_prefix("Bearer ")
            .or_else(|| header.strip_prefix("bearer "))
            .ok_or_else(|| {
                err!("the OCI registry authentication challenge is not a bearer challenge")
            })?;
        let mut realm = None;
        let mut service = None;
        let mut scope = None;
        for (key, value) in bearer_params(rest) {
            match key.as_str() {
                "realm" => realm = Some(value),
                "service" => service = Some(value),
                "scope" => scope = Some(value),
                _ => {}
            }
        }
        let realm =
            realm.ok_or_else(|| err!("the OCI registry authentication challenge has no realm"))?;
        Ok(Self {
            realm: realm.parse()?,
            service,
            scope,
        })
    }
}

/// Split a bearer challenge into parameters, keeping commas inside quotes.
fn bearer_params(rest: &str) -> Vec<(String, String)> {
    let bytes = rest.as_bytes();
    let mut index = 0;
    let mut params = Vec::new();
    while index < bytes.len() {
        while index < bytes.len() && matches!(bytes[index], b' ' | b',') {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let key_start = index;
        while index < bytes.len() && bytes[index] != b'=' && bytes[index] != b',' {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'=' {
            continue;
        }
        let key = rest[key_start..index].trim().to_ascii_lowercase();
        index += 1;
        while index < bytes.len() && bytes[index] == b' ' {
            index += 1;
        }
        let value = if index < bytes.len() && bytes[index] == b'"' {
            index += 1;
            let start = index;
            while index < bytes.len() && bytes[index] != b'"' {
                index += 1;
            }
            let value = rest[start..index].to_string();
            if index < bytes.len() {
                index += 1;
            }
            value
        } else {
            let start = index;
            while index < bytes.len() && bytes[index] != b',' {
                index += 1;
            }
            rest[start..index].trim().to_string()
        };
        params.push((key, value));
    }
    params
}

async fn read_manifest(response: reqwest::Response) -> Result<ArtifactManifest> {
    let bytes = read_bounded_json(response, "OCI manifest").await?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn manifest_etag(headers: &reqwest::header::HeaderMap) -> Result<String> {
    if let Some(value) = headers.get(ETAG)
        && let Ok(etag) = parse_strong_etag(Some(value))
    {
        return Ok(etag);
    }
    let digest = headers
        .get("docker-content-digest")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty() && value.len() <= crate::MAX_ETAG_BYTES)
        .ok_or_else(|| err!("OCI manifest response is missing an ETag"))?;
    Ok(digest.to_string())
}

fn validate_token_realm(registry: &Url, realm: &Url) -> Result<()> {
    validate_registry(realm).map_err(|_| {
        err!("the OCI registry authentication challenge named a realm that is not HTTPS")
    })?;
    let registry_is_loopback = registry.host_str().is_some_and(is_loopback_host);
    if realm.scheme() == "http" && !registry_is_loopback {
        bail!("a remote OCI registry must name an HTTPS token realm");
    }
    if realm.host_str().is_some_and(is_loopback_host) && !registry_is_loopback {
        bail!("a remote OCI registry must not name a loopback token realm");
    }
    Ok(())
}

fn validate_registry(registry: &Url) -> Result<()> {
    if registry.scheme() == "https" {
        return Ok(());
    }
    if registry.scheme() == "http" && registry.host_str().is_some_and(is_loopback_host) {
        Ok(())
    } else {
        bail!("an oci:// remote cache must use HTTPS except for a loopback registry")
    }
}

fn validate_repository(repository: &str) -> Result<()> {
    let valid = !repository.is_empty()
        && repository.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'.' | b'_' | b'-')
                })
        });
    if valid {
        Ok(())
    } else {
        bail!("an oci:// remote cache URL must name a repository such as owner/name")
    }
}

fn validate_blob_redirect(url: &Url) -> Result<()> {
    if url.scheme() == "https" {
        return Ok(());
    }
    if url.scheme() == "http" && url.host_str().is_some_and(is_loopback_host) {
        Ok(())
    } else {
        bail!("OCI blob redirect must use HTTPS except for a loopback registry")
    }
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    // `Url::host_str` keeps the brackets around an IPv6 address.
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(address)) => address.is_loopback(),
        Ok(std::net::IpAddr::V6(address)) => {
            address.is_loopback()
                || address
                    .to_ipv4_mapped()
                    .is_some_and(|address| address.is_loopback())
        }
        Err(_) => false,
    }
}

/// `url` as an error may show it. A registry can put a signature or a session
/// token in the query of the upload address it hands out.
fn without_query(url: &Url) -> Url {
    let mut url = url.clone();
    // These fail only for a URL that cannot hold credentials.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url
}

struct FailedRequest {
    status: StatusCode,
    retry_after: Option<Duration>,
}

impl FailedRequest {
    async fn read(mut response: reqwest::Response, idle: Duration) -> Self {
        let status = response.status();
        let retry_after = match status {
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_retry_after),
            _ => None,
        };
        let deadline = Instant::now() + idle;
        let mut body = Vec::new();
        while body.len() < MAX_ERROR_BODY_BYTES {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let Some(chunk) = diagnostic_chunk(&mut response, remaining).await else {
                break;
            };
            body.extend_from_slice(&chunk);
        }
        Self {
            status,
            retry_after,
        }
    }

    fn is_retryable(&self) -> bool {
        matches!(self.status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
    }

    fn report(&self, verb: &str, url: &Url) -> jdx_err::Report {
        let detail = format!("failed to {verb} {}: {}", without_query(url), self.status);
        if self.is_retryable() {
            return jdx_err::Report::new(TransientRequest::Registry {
                throttled: self.status == StatusCode::TOO_MANY_REQUESTS,
                retry_after: self.retry_after,
            })
            .wrap_err(detail);
        }
        err!(detail)
    }
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        let delay = Duration::from_secs(value.parse().ok()?);
        return Instant::now().checked_add(delay).map(|_| delay);
    }
    let when = httpdate::parse_http_date(value).ok()?;
    when.duration_since(SystemTime::now()).ok()
}

/// Reject `.` and `..` before a URL parser folds them into another repository.
pub fn reject_oci_parent_segments(raw: &str) -> Result<()> {
    let path = raw.split_once("://").map(|(_, rest)| rest).unwrap_or(raw);
    let path = path.split(['?', '#']).next().unwrap_or(path);
    for segment in path.split('/') {
        let decoded = segment.replace("%2e", ".").replace("%2E", ".");
        if decoded == "." || decoded == ".." {
            bail!("an oci:// remote cache URL must name a repository such as owner/name");
        }
    }
    Ok(())
}

/// Split `oci://registry/repository` into the registry origin and repository.
pub fn parse_oci_url(url: &Url) -> Result<(Url, String)> {
    if url.scheme() != "oci" {
        bail!("remote cache URL is not an oci:// URL");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("an oci:// remote cache URL must not contain credentials");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("an oci:// remote cache URL must not contain a query or fragment");
    }
    let host = url
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| err!("an oci:// remote cache URL must name a registry"))?;
    let repository = url.path().trim_matches('/').to_string();
    validate_repository(&repository)?;
    let loopback = url.host_str().is_some_and(is_loopback_host);
    let scheme = if loopback { "http" } else { "https" };
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let registry = format!("{scheme}://{authority}/").parse()?;
    Ok((registry, repository))
}

#[cfg(test)]
#[path = "remote_oci_tests.rs"]
mod tests;
