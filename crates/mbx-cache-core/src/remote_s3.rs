//! The remote cache backed directly by an S3-compatible object store.
//!
//! This is the other backend behind [`crate::RemoteCacheClient`]. Where the
//! protocol server answers lookups, validates uploads, and advertises
//! extensions, a bucket only stores objects. The v1 protocol is designed for
//! that: blobs and action results are immutable and content-addressed, so they
//! are written create-only and re-storing one is not an error, and the single
//! record that is updated in place -- the task action manifest -- carries an
//! entity tag that S3's conditional writes can honour.
//!
//! What a bucket cannot do it declines rather than approximates. Blob packs,
//! batched lookups, and negotiated compression all report themselves absent,
//! which is the same answer the client already handles from a server that does
//! not implement them.

use crate::imds::InstanceRoleCredentials;
use crate::reachability::Reachability;
use crate::remote_client::{client_builder, is_loopback_http};
use crate::sigv4::{PayloadHash, S3Credentials, SigningContext, sign};
use crate::stall::StallBudget;
use crate::upload_timer::{UploadTimer, diagnostic_chunk};
use crate::{
    BlobPackReceipt, BlobSource, BlobUpload, CacheDigest, MAX_REMOTE_BLOB_BYTES,
    MAX_REMOTE_JSON_BYTES, ManifestPutOutcome, RemoteActionManifest, RemoteActionResult,
    RemoteBlobAbsent, RemoteBlobPack, TransientRequest, parse_strong_etag, quoted_etag,
    read_bounded_json, retry_async, retry_async_within,
};
use futures_util::StreamExt;
use jdx_err::{Result, bail, err};
use log::{debug, warn};
use mbx_cache_protocol::DigestAlgorithm;
use reqwest::StatusCode;
use reqwest::header::{
    CONTENT_ENCODING, CONTENT_LENGTH, DATE, ETAG, HeaderMap, IF_MATCH, IF_NONE_MATCH,
    LAST_MODIFIED, RETRY_AFTER,
};
use sha2::Digest as _;
use std::fs;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};
use url::Url;

/// The object-key layout this client reads and writes.
///
/// Independent of the protocol version, which describes a wire format rather
/// than a bucket layout, though today they are both 1.
const LAYOUT_VERSION: u8 = 1;
/// Object read to prove an endpoint answers, credentials work, and the bucket
/// exists. It is never written, so a diagnostic stays read-only.
const CONNECTIVITY_PROBE_KEY: &str = "connectivity-probe";
/// Bytes of an S3 error document read before giving up on a diagnosis.
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
/// How long before expiry instance role credentials are fetched again. EC2
/// publishes the next set at least five minutes ahead, so asking any earlier
/// would only return the set already held.
const RENEWAL_MARGIN: Duration = Duration::from_secs(5 * 60);
/// How long to wait before asking the metadata service again after it failed
/// or had nothing newer, so a stalled service is not asked once per request.
const RENEWAL_RETRY: Duration = Duration::from_secs(30);

/// How old a blob already in the bucket may be before publishing it again
/// rewrites it.
///
/// An age-based lifecycle rule expires an object a fixed time after its last
/// write. A create-only write that finds the blob there does not move that
/// time, so without a rewrite a blob shared by many builds would expire under
/// results published long after it. Rewriting only old blobs bounds what a new
/// result can outlive its blobs by, at about one extra write per shared blob per
/// hour; builds that find the same old blob at once each write it. Lifecycle
/// rules count in days.
const BLOB_RENEWAL_AGE: Duration = Duration::from_secs(60 * 60);

/// Default zstd compression level for S3 blobs.
pub const DEFAULT_S3_COMPRESSION_LEVEL: i32 = 1;
/// Minimum zstd compression level accepted for S3 blobs.
pub const MIN_S3_COMPRESSION_LEVEL: i32 = 1;
/// Maximum zstd compression level accepted for S3 blobs.
pub const MAX_S3_COMPRESSION_LEVEL: i32 = 22;

/// Compression applied to blobs uploaded to an S3-compatible object store.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, strum::EnumString, strum::Display)]
#[strum(serialize_all = "kebab-case")]
pub enum S3Compression {
    /// Store blobs uncompressed.
    #[default]
    None,
    /// Compress uploaded blobs with zstd and record `Content-Encoding: zstd`.
    Zstd,
}

/// Reject a zstd compression level outside zstd's supported range (`1..=22`).
pub fn validate_s3_compression_level(level: i32) -> Result<()> {
    if !(MIN_S3_COMPRESSION_LEVEL..=MAX_S3_COMPRESSION_LEVEL).contains(&level) {
        bail!(
            "S3 zstd compression level must be between {MIN_S3_COMPRESSION_LEVEL} and \
             {MAX_S3_COMPRESSION_LEVEL}, not {level}"
        );
    }
    Ok(())
}

/// Whether conditional writes are required, refused, or tried and given up on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, strum::EnumString, strum::Display)]
#[strum(serialize_all = "kebab-case")]
pub enum S3ConditionalWrites {
    /// Use conditional writes, and stop using them if the store rejects them.
    #[default]
    Auto,
    /// Require conditional writes, failing if the store does not implement them.
    Required,
    /// Never send conditional headers.
    Off,
}

/// Connection, addressing, and credential settings for an S3 remote cache.
pub struct S3RemoteCacheConfig {
    /// Bucket holding the cache.
    pub bucket: String,
    /// Key prefix within the bucket, empty for the bucket root.
    pub prefix: String,
    /// Namespace isolating one project's cache, used as a key prefix.
    pub namespace: String,
    /// Region the bucket is in, which signatures and AWS's own host names use.
    pub region: String,
    /// Endpoint override for a non-AWS store such as MinIO or R2.
    pub endpoint: Option<Url>,
    /// Force bucket-in-path addressing, overriding what the endpoint implies.
    pub force_path_style: Option<bool>,
    /// How to treat a store that does not implement conditional writes.
    pub conditional_writes: S3ConditionalWrites,
    /// Compression applied to uploaded blobs.
    pub compression: S3Compression,
    /// Zstd compression level (`1..=22`) used when `compression` is `S3Compression::Zstd`.
    pub compression_level: i32,
    /// Credentials used to sign requests.
    ///
    /// `None` reads a public bucket with unsigned requests. Such a client never
    /// sends a write.
    pub credentials: Option<S3Credentials>,
    /// Maximum time allowed to establish a connection.
    pub connect_timeout: Duration,
    /// Maximum time without response progress for ordinary requests.
    pub read_timeout: Duration,
    /// Deadline for one blob download, spanning every retry attempt and the
    /// backoff between them rather than bounding a single attempt.
    ///
    /// A single stalled attempt is already bounded by `connect_timeout` and
    /// `read_timeout`, so this budget exists to cap the total wall-clock one
    /// logical download may spend: exhausting it fails the download even when
    /// retries remain. Size it for the largest artifact worth waiting on, not
    /// for one attempt at it.
    pub download_timeout: Duration,
    /// Number of attempts after the initial request for retryable failures.
    pub retries: i64,
}

/// What a `HEAD` says about a blob a create-only write found already stored.
enum HeldBlob {
    /// Young enough to leave, or of unknown age.
    Recent,
    /// Old enough to write again.
    Old,
    /// No longer there.
    Gone,
}

/// Kinds of object the cache stores, which are also their key prefixes.
#[derive(Clone, Copy)]
enum ObjectKind {
    Blob,
    ActionResult,
    ActionManifest,
}

impl ObjectKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Blob => "blobs",
            Self::ActionResult => "action-results",
            Self::ActionManifest => "action-manifests",
        }
    }
}

/// Where the credentials that sign requests come from.
enum CredentialSource {
    /// None. Requests are sent unsigned, and only reads are sent at all.
    Anonymous,
    /// The same credentials for the whole session.
    Fixed(S3Credentials),
    /// Credentials that expire and are fetched again from the instance role.
    InstanceRole(Arc<InstanceRole>),
}

struct InstanceRole {
    provider: InstanceRoleCredentials,
    /// Never held across an await, so signing a request never waits on the
    /// metadata service while the held credentials are still good.
    state: Mutex<RenewalState>,
    /// Held for the length of a lookup, so callers that need new credentials
    /// while one is running wait for it instead of making their own.
    lookup: tokio::sync::Mutex<()>,
    /// Whether a background renewal is already running.
    renewing: AtomicBool,
}

struct RenewalState {
    credentials: S3Credentials,
    expires_at: SystemTime,
    /// Earliest time to ask the metadata service again, after a lookup that
    /// failed or returned credentials still inside the renewal margin.
    retry_at: Option<Instant>,
    /// Whether the last lookup failed, so a stalled service is reported once
    /// rather than on every retry.
    failing: bool,
}

impl RenewalState {
    /// Whether the credentials are inside the renewal margin.
    fn renewal_due(&self) -> bool {
        self.expires_at
            .checked_sub(RENEWAL_MARGIN)
            .is_none_or(|due| due <= SystemTime::now())
    }

    /// Whether the credentials have already stopped working.
    fn expired(&self) -> bool {
        self.expires_at <= SystemTime::now()
    }

    /// Whether the last lookup was recent enough that another would be noise.
    fn backing_off(&self) -> bool {
        self.retry_at.is_some_and(|at| at > Instant::now())
    }
}

impl InstanceRole {
    /// Fetch new credentials unless another caller just did or the service was
    /// asked too recently.
    ///
    /// A failed lookup keeps the credentials already held: they usually have
    /// minutes left, and once they lapse S3 rejects them with an error that
    /// says so.
    async fn renew(&self) {
        let _lookup = self.lookup.lock().await;
        {
            let state = self.state.lock().unwrap();
            if !state.renewal_due() || state.backing_off() {
                return;
            }
        }
        let fetched = self.provider.fetch().await;
        let mut state = self.state.lock().unwrap();
        match fetched {
            Ok(fresh) => {
                state.credentials = fresh.credentials;
                state.expires_at = fresh.expires_at;
                state.failing = false;
            }
            Err(error) => {
                if !state.failing {
                    warn!(
                        "could not renew the EC2 instance role credentials, \
                         continuing with the current ones: {error:#}"
                    );
                }
                state.failing = true;
            }
        }
        state.retry_at = state.renewal_due().then(|| Instant::now() + RENEWAL_RETRY);
    }
}

impl CredentialSource {
    /// The credentials to sign the next request with, or `None` to send it
    /// unsigned.
    ///
    /// Instance role credentials are renewed in the background once they are
    /// inside the renewal margin, and requests keep signing with the ones held
    /// until the new set arrives. A metadata service that hangs therefore
    /// costs nothing while the held set is valid. Only a set that has already
    /// lapsed makes a request wait, since nothing valid is left to sign with.
    async fn current(&self) -> Option<S3Credentials> {
        let role = match self {
            Self::Anonymous => return None,
            Self::Fixed(credentials) => return Some(credentials.clone()),
            Self::InstanceRole(role) => role,
        };
        let (due, expired) = {
            let state = role.state.lock().unwrap();
            (state.renewal_due() && !state.backing_off(), state.expired())
        };
        if due && expired {
            role.renew().await;
        } else if due && !role.renewing.swap(true, Ordering::AcqRel) {
            let role = Arc::clone(role);
            tokio::spawn(async move {
                role.renew().await;
                role.renewing.store(false, Ordering::Release);
            });
        }
        Some(role.state.lock().unwrap().credentials.clone())
    }

    fn is_anonymous(&self) -> bool {
        matches!(self, Self::Anonymous)
    }

    /// What to check when the store rejects these credentials with `code`.
    fn rejection_hint(&self, code: Option<&str>) -> &'static str {
        match self {
            Self::Anonymous => "No credentials were sent",
            Self::Fixed(_) => "Check AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY",
            // Which set S3 saw is not knowable here: a renewal may have
            // replaced it since the request was signed. So this names both
            // causes rather than judging by the current state.
            Self::InstanceRole(_)
                if matches!(code, Some("ExpiredToken" | "TokenRefreshRequired")) =>
            {
                "S3 says the EC2 instance role's credentials have expired. If a renewal \
                 warning was logged, the instance metadata service could not be reached; if \
                 not, the two clocks disagree"
            }
            Self::InstanceRole(_) => {
                "These are the EC2 instance role's credentials, so check the role's \
                 permissions on the bucket"
            }
        }
    }
}

pub(crate) struct S3RemoteCache {
    client: reqwest::Client,
    /// The client for uploads of content-addressed objects, whose bodies may
    /// take longer to send than the read timeout of `client` allows.
    upload_client: reqwest::Client,
    upload_idle_timeout: Duration,
    /// Bucket root, always ending in `/` so keys join onto it.
    base_url: Url,
    /// Key prefix covering the configured prefix, namespace, and layout version.
    root: String,
    region: String,
    credentials: CredentialSource,
    conditional_writes: S3ConditionalWrites,
    compression: S3Compression,
    compression_level: i32,
    /// Latched once a store has told us it does not implement conditional
    /// writes, so the rest of the session stops asking.
    conditionals_disabled: AtomicBool,
    /// Latched once a read has been refused where an absent object would have
    /// been, so the explanation is offered once rather than per lookup.
    absence_is_ambiguous: AtomicBool,
    download_timeout: Duration,
    retries: i64,
    /// Wall clock this session may lose to blob downloads that fail before
    /// it stops reading. `download_timeout` bounds one download, not their sum.
    read_stall: StallBudget,
    /// The same bound for uploads, charged per failed attempt rather than per
    /// object so concurrent uploads stop retrying together.
    write_stall: StallBudget,
    /// Whether the store has been accepting connections.
    reachability: Reachability,
}

impl S3RemoteCache {
    pub(crate) fn new(config: S3RemoteCacheConfig) -> Result<Self> {
        validate_bucket(&config.bucket)?;
        let prefix = normalize_prefix(&config.prefix)?;
        validate_key_path(&config.namespace, "remote cache namespace")?;
        if config.region.trim().is_empty() {
            bail!("an S3 remote cache needs a region");
        }
        validate_s3_compression_level(config.compression_level)?;
        let base_url = base_url(&config)?;
        // The endpoint as configured, since a bucket may be part of the host
        // in `base_url`. A name under `localhost` is this machine too, but not
        // every resolver knows that, and these requests skip the proxy and are
        // plain HTTP, so the address is not left to one.
        let destination = config.endpoint.as_ref().unwrap_or(&base_url);
        let builder = || {
            let builder = client_builder(destination, config.connect_timeout, config.read_timeout);
            match base_url.host_str() {
                Some(host) if is_loopback_http(destination) && !is_loopback_http(&base_url) => {
                    builder.resolve_to_addrs(
                        host,
                        &[
                            (std::net::Ipv4Addr::LOCALHOST, 0).into(),
                            (std::net::Ipv6Addr::LOCALHOST, 0).into(),
                        ],
                    )
                }
                _ => builder,
            }
        };
        // Disable reqwest's transparent zstd decompression so GET responses
        // keep their `Content-Encoding` header and decompression is explicitly
        // bounded against `digest.size`.
        let client = builder()
            .read_timeout(config.read_timeout)
            .no_zstd()
            .build()?;
        // Blob uploads are bounded by `UploadTimer` instead of a read timeout.
        let upload_client = builder().no_zstd().build()?;
        Ok(Self {
            reachability: Reachability::new(client.clone(), base_url.clone()),
            client,
            upload_client,
            upload_idle_timeout: config.read_timeout,
            base_url,
            root: format!("{prefix}{}/v{LAYOUT_VERSION}/", config.namespace.trim()),
            region: config.region.trim().to_string(),
            credentials: config
                .credentials
                .map_or(CredentialSource::Anonymous, CredentialSource::Fixed),
            conditional_writes: config.conditional_writes,
            compression: config.compression,
            compression_level: config.compression_level,
            conditionals_disabled: AtomicBool::new(false),
            absence_is_ambiguous: AtomicBool::new(false),
            download_timeout: config.download_timeout,
            retries: config.retries,
            read_stall: StallBudget::new("reads"),
            write_stall: StallBudget::new("uploads"),
        })
    }

    /// Set the budget from [`crate::RemoteCacheClient::with_read_stall_budget`].
    pub(crate) fn set_read_stall_budget(&mut self, budget: Duration) {
        self.read_stall.set_budget(budget);
    }

    /// Set the budget from [`crate::RemoteCacheClient::with_write_stall_budget`].
    pub(crate) fn set_write_stall_budget(&mut self, budget: Duration) {
        self.write_stall.set_budget(budget);
    }

    /// Whether this session has given up on uploading to the store.
    pub(crate) fn writes_abandoned(&self) -> bool {
        self.write_stall.abandoned()
    }

    /// Run one upload attempt against the write budget. See
    /// [`StallBudget::attempt`].
    async fn write_attempt<T>(&self, attempt: impl Future<Output = Result<T>>) -> Result<T> {
        self.write_stall.attempt(attempt).await
    }

    /// Hand credentials to `provider` for renewal before they expire.
    ///
    /// `expires_at` is when the credentials the store was built with stop
    /// working, as reported alongside them.
    pub(crate) fn with_instance_role(
        mut self,
        provider: InstanceRoleCredentials,
        expires_at: SystemTime,
    ) -> Self {
        let CredentialSource::Fixed(credentials) = self.credentials else {
            return self;
        };
        self.credentials = CredentialSource::InstanceRole(Arc::new(InstanceRole {
            provider,
            state: Mutex::new(RenewalState {
                credentials,
                expires_at,
                retry_at: None,
                failing: false,
            }),
            lookup: tokio::sync::Mutex::new(()),
            renewing: AtomicBool::new(false),
        }));
        self
    }

    /// Whether requests are being skipped because the store is unreachable.
    pub(crate) fn is_unreachable(&self) -> bool {
        self.reachability.is_unreachable()
    }

    /// Send a request to the store, unless it is unreachable.
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        self.reachability.send(request).await
    }

    fn object_url(&self, kind: ObjectKind, digest: &CacheDigest) -> Result<Url> {
        digest.validate()?;
        if matches!(kind, ObjectKind::ActionResult | ObjectKind::ActionManifest)
            && digest.algorithm != "blake3"
        {
            bail!("remote cache action keys must use blake3");
        }
        self.key_url(&format!(
            "{}/{}/{}/{}",
            kind.as_str(),
            digest.algorithm,
            digest.hash,
            digest.size
        ))
    }

    fn key_url(&self, key: &str) -> Result<Url> {
        Ok(self.base_url.join(&format!("{}{key}", self.root))?)
    }

    /// Build a request carrying a valid signature for this instant, or an
    /// unsigned one when the store is read anonymously.
    ///
    /// Signing happens per attempt rather than once per operation: a retry
    /// after a long backoff would otherwise present a stale `x-amz-date` and be
    /// refused for clock skew.
    async fn signed(
        &self,
        method: reqwest::Method,
        url: &Url,
        payload: &PayloadHash,
    ) -> Result<reqwest::RequestBuilder> {
        self.signed_from(&self.client, method, url, payload).await
    }

    async fn signed_from(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        url: &Url,
        payload: &PayloadHash,
    ) -> Result<reqwest::RequestBuilder> {
        // Before the credentials: a request that will not be sent has no use
        // for a signature, and must not wait for a renewal.
        self.reachability.check()?;
        let Some(credentials) = self.credentials.current().await else {
            // A bucket that let everyone write would accept this, so the refusal
            // is made here rather than left to the store.
            if method != reqwest::Method::GET && method != reqwest::Method::HEAD {
                bail!("a remote object store read without credentials is read-only");
            }
            return Ok(client.request(method, url.clone()));
        };
        let context = SigningContext {
            credentials: &credentials,
            region: &self.region,
            timestamp: SystemTime::now(),
        };
        let mut request = client.request(method.clone(), url.clone());
        for (name, value) in sign(method.as_str(), url, &context, payload)? {
            request = request.header(name, value);
        }
        Ok(request)
    }

    /// Whether a conditional header should be attached to the next write.
    fn conditionals_enabled(&self) -> bool {
        self.conditional_writes != S3ConditionalWrites::Off
            && !self.conditionals_disabled.load(Ordering::Relaxed)
    }

    /// Whether the same write may be tried again without its condition.
    ///
    /// Under `required` it never may: a caller that asked for the guarantee gets
    /// an error rather than a silent downgrade.
    fn may_drop_conditionals(&self) -> bool {
        self.conditional_writes == S3ConditionalWrites::Auto
    }

    /// Record that this store does not implement conditional writes.
    ///
    /// Called only once an unconditional write has actually succeeded, which is
    /// what distinguishes a store that refuses conditions from one that refused
    /// this request for some other reason and would have refused it anyway. A
    /// `501` from an intermediary is not evidence about the store, and latching
    /// on it would quietly turn every later manifest update into a
    /// last-writer-wins one.
    fn note_conditionals_unsupported(&self) {
        if !self.conditionals_disabled.swap(true, Ordering::Relaxed) {
            warn!(
                "the remote object store does not implement conditional writes; \
                 continuing without them. Blobs and action results are content-addressed, so \
                 this is safe; concurrent task manifest updates can now lose predictions, \
                 which costs prefetch coverage on later builds"
            );
        }
    }

    pub(crate) async fn check_connection(&self) -> Result<()> {
        let url = self.key_url(CONNECTIVITY_PROBE_KEY)?;
        // A GET rather than a HEAD, because S3 explains a refusal in the
        // response body and a HEAD has none. The key is never written, so the
        // expected answer is a 404 carrying an error document.
        retry_async("GET", &url, self.retries, || async {
            let request = self
                .signed(reqwest::Method::GET, &url, &PayloadHash::empty())
                .await?;
            let response = self.send(request).await?;
            match response.status() {
                // The bucket answered and authorized the request. Whether this
                // one key exists is beside the point.
                StatusCode::OK | StatusCode::NOT_FOUND => Ok(()),
                StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN => {
                    let failure = FailedRequest::read(response, self.upload_idle_timeout).await;
                    if failure.is_credentials_rejected() {
                        bail!(
                            "the remote object store rejected these credentials for {url}: {}. \
                             {}, and that this machine's clock is correct",
                            failure.code.as_deref().unwrap_or("forbidden"),
                            self.credentials.rejection_hint(failure.code.as_deref())
                        );
                    }
                    if failure.status != StatusCode::FORBIDDEN {
                        return Err(self.refusal(&failure, "connect to", &url));
                    }
                    if self.credentials.is_anonymous() {
                        warn!(
                            "the remote object store did not confirm that {url} can be read \
                             without credentials. That is expected of a public bucket that not \
                             everyone may list, where S3 refuses a read rather than reporting \
                             the object absent. If the cache never hits, the bucket policy may \
                             not grant everyone s3:GetObject on the prefix"
                        );
                        return Ok(());
                    }
                    // The signature was accepted; something declined this one
                    // object. The probe key is never written, so without
                    // s3:ListBucket that is exactly what a working
                    // configuration looks like -- and it is also what a
                    // credential with no access to the prefix looks like.
                    warn!(
                        "the remote object store did not confirm access to {url}. That is \
                         expected without s3:ListBucket on the bucket, where S3 refuses a \
                         read rather than reporting the object absent; grant it to tell the \
                         two apart. If the cache never hits, these credentials may not be \
                         allowed to read the prefix"
                    );
                    Ok(())
                }
                StatusCode::MOVED_PERMANENTLY | StatusCode::TEMPORARY_REDIRECT => {
                    let region = response
                        .headers()
                        .get("x-amz-bucket-region")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("another region");
                    bail!(
                        "the bucket is in {region}, not {}; set the remote region to match",
                        self.region
                    )
                }
                _ => {
                    let failure = FailedRequest::read(response, self.upload_idle_timeout).await;
                    Err(self.refusal(&failure, "connect to", &url))
                }
            }
        })
        .await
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
        let url = self.object_url(ObjectKind::Blob, digest)?;
        retry_async("GET", &url, self.retries, || async {
            let mut response = self.get(&url).await?;
            // Stop reading as soon as the (decompressed) response outgrows the
            // digest it claims to satisfy, exactly as the protocol client does.
            let mut bytes = Vec::new();
            match response_encoding(response.headers())? {
                ResponseEncoding::Identity => {
                    while let Some(chunk) = response.chunk().await? {
                        if bytes.len() as u64 + chunk.len() as u64 > digest.size {
                            bail!("remote cache blob exceeded the size of its digest");
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                }
                ResponseEncoding::Zstd => {
                    let mut decoder = bounded_zstd_decoder(response, digest.size);
                    let mut buf = vec![0u8; 16 * 1024];
                    loop {
                        let read = decoder.read(&mut buf).await?;
                        if read == 0 {
                            break;
                        }
                        if bytes.len() as u64 + read as u64 > digest.size {
                            bail!("remote cache blob exceeded the size of its digest");
                        }
                        bytes.extend_from_slice(&buf[..read]);
                    }
                }
            }
            if !digest.matches_bytes(&bytes)? {
                bail!("remote cache blob failed digest verification");
            }
            Ok(bytes)
        })
        .await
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
        let url = self.object_url(ObjectKind::Blob, digest)?;
        let download = retry_async("GET", &url, self.retries, || async {
            let request = self
                .signed(reqwest::Method::GET, &url, &PayloadHash::empty())
                .await?;
            let mut response = self.send(request).await?;
            if !response.status().is_success() {
                let failure = FailedRequest::read(response, self.upload_idle_timeout).await;
                let report = self.refusal(&failure, "read", &url);
                return Err(if self.reads_as_absent(&failure) {
                    report.wrap_err(RemoteBlobAbsent)
                } else {
                    report
                });
            }
            fs::create_dir_all(staging_dir)?;
            let temporary = crate::shared_tempfile_builder().tempfile_in(staging_dir)?;
            let mut output = tokio::fs::File::from_std(temporary.reopen()?);
            let mut written = 0u64;
            match response_encoding(response.headers())? {
                ResponseEncoding::Identity => {
                    while let Some(chunk) = response.chunk().await? {
                        written += chunk.len() as u64;
                        if written > digest.size {
                            bail!("remote cache blob exceeded the size of its digest");
                        }
                        output.write_all(&chunk).await?;
                    }
                }
                ResponseEncoding::Zstd => {
                    let mut decoder = bounded_zstd_decoder(response, digest.size);
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        let read = decoder.read(&mut buf).await?;
                        if read == 0 {
                            break;
                        }
                        written += read as u64;
                        if written > digest.size {
                            bail!("remote cache blob exceeded the size of its digest");
                        }
                        output.write_all(&buf[..read]).await?;
                    }
                }
            }
            output.flush().await?;
            drop(output);
            if !digest.matches_file(temporary.path())? {
                bail!("remote cache blob failed digest verification");
            }
            Ok(temporary)
        });
        let download_timeout = self.download_timeout;
        // Deliberately outside `retry_async`: `download_timeout` is a deadline
        // for the whole download, not a per-attempt bound. A stalled attempt is
        // already caught by the client's connect and read timeouts.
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
            // Only failures are charged: a slow read that returns an object
            // paid for itself, while one that returns nothing is pure loss.
            self.read_stall.charge(started_at.elapsed());
        }
        result
    }

    /// Fetch an object that must exist, turning any other status into an error.
    async fn get(&self, url: &Url) -> Result<reqwest::Response> {
        let request = self
            .signed(reqwest::Method::GET, url, &PayloadHash::empty())
            .await?;
        let response = self.send(request).await?;
        if response.status().is_success() {
            Ok(response)
        } else {
            let failure = FailedRequest::read(response, self.upload_idle_timeout).await;
            Err(self.refusal(&failure, "read", url))
        }
    }

    /// Report a read the store did not serve, saying so when the likely reason
    /// is that it was sent without credentials.
    ///
    /// AWS answers an unsigned request it will not serve with a `403`, but some
    /// other stores do not take unsigned requests at all and say `400` or `401`.
    fn refusal(&self, failure: &FailedRequest, verb: &str, url: &Url) -> jdx_err::Report {
        let report = failure.report(verb, url);
        if self.credentials.is_anonymous()
            && matches!(
                failure.status,
                StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED
            )
        {
            return report.wrap_err(
                "the remote object store does not accept reads without credentials at this \
                 endpoint",
            );
        }
        report
    }

    /// Whether a failed read should be treated as the object not being there.
    ///
    /// S3 answers `403` rather than `404` for an absent object when the caller
    /// may not list the bucket, so a miss under a least-privilege policy is
    /// indistinguishable from a denial by status alone. The error code does
    /// distinguish the one case that matters: credentials S3 itself rejected.
    /// Anything else is treated as a miss, since reporting every cold lookup as
    /// a failure would make such a policy unusable, and a warning explains it
    /// once.
    fn reads_as_absent(&self, failure: &FailedRequest) -> bool {
        if failure.status == StatusCode::NOT_FOUND {
            return true;
        }
        if failure.status != StatusCode::FORBIDDEN || failure.is_credentials_rejected() {
            return false;
        }
        if self.absence_is_ambiguous.swap(true, Ordering::Relaxed) {
            return true;
        }
        if self.credentials.is_anonymous() {
            warn!(
                "the remote object store refused a read without credentials instead of \
                 reporting the object absent, which is what S3 does for a public bucket that \
                 not everyone may list. Treating it as a cache miss. If the cache never hits, \
                 the bucket policy may not grant everyone s3:GetObject on the prefix"
            );
        } else {
            warn!(
                "the remote object store refused a read instead of reporting the object \
                 absent, which is what S3 does without s3:ListBucket on the bucket. \
                 Treating it as a cache miss. Grant s3:ListBucket so a miss is a miss; \
                 if the cache never hits, these credentials may simply not be allowed to \
                 read it"
            );
        }
        true
    }

    pub(crate) async fn get_action_result(
        &self,
        action: &CacheDigest,
    ) -> Result<Option<RemoteActionResult>> {
        let url = self.object_url(ObjectKind::ActionResult, action)?;
        let result = retry_async("GET", &url, self.retries, || async {
            let request = self
                .signed(reqwest::Method::GET, &url, &PayloadHash::empty())
                .await?;
            let response = self.send(request).await?;
            if !response.status().is_success() {
                let failure = FailedRequest::read(response, self.upload_idle_timeout).await;
                return if self.reads_as_absent(&failure) {
                    Ok(None)
                } else {
                    Err(self.refusal(&failure, "read", &url))
                };
            }
            let bytes = read_bounded_json(response, "action result").await?;
            Ok(Some(serde_json::from_slice::<RemoteActionResult>(&bytes)?))
        })
        .await?;
        if let Some(result) = &result
            && (result.version != 1 || result.action != *action)
        {
            bail!("remote action result does not match requested action");
        }
        Ok(result)
    }

    pub(crate) async fn put_action_result(&self, result: &RemoteActionResult) -> Result<()> {
        let url = self.object_url(ObjectKind::ActionResult, &result.action)?;
        let body = serde_json::to_vec(result)?;
        retry_async_within(Some(&self.write_stall), "PUT", &url, self.retries, || {
            // Storing the same record twice is not an error: the key is its
            // content address, so an existing object already holds these bytes.
            self.write_attempt(async { self.put_create(&url, &body).await.map(drop) })
        })
        .await
    }

    /// Publish `result` over a record whose blobs the store lost.
    ///
    /// Only a record that is one of `broken` is overwritten, and only if it
    /// is still the one read here: another build may have repaired it since,
    /// or the store may hold a record this session never assessed.
    pub(crate) async fn replace_action_result(
        &self,
        result: &RemoteActionResult,
        broken: &[RemoteActionResult],
    ) -> Result<()> {
        let url = self.object_url(ObjectKind::ActionResult, &result.action)?;
        let body = serde_json::to_vec(result)?;
        retry_async_within(Some(&self.write_stall), "PUT", &url, self.retries, || {
            self.write_attempt(self.replace_record(&url, &body, broken))
        })
        .await
    }

    /// One attempt of [`Self::replace_action_result`].
    async fn replace_record(
        &self,
        url: &Url,
        body: &[u8],
        broken: &[RemoteActionResult],
    ) -> Result<()> {
        let request = self
            .signed(reqwest::Method::GET, url, &PayloadHash::empty())
            .await?;
        let response = self.send(request).await?;
        if !response.status().is_success() {
            let failure = FailedRequest::read(response, self.upload_idle_timeout).await;
            if !self.reads_as_absent(&failure) {
                return Err(failure.report("read", url));
            }
            return self.put_create(url, body).await.map(drop);
        }
        let etag = response.headers().get(ETAG).cloned();
        let bytes = read_bounded_json(response, "action result").await?;
        let current = serde_json::from_slice::<RemoteActionResult>(&bytes)?;
        if !broken.contains(&current) {
            return Ok(());
        }
        let mut conditional = self.conditionals_enabled();
        loop {
            let mut request = self
                .signed(reqwest::Method::PUT, url, &PayloadHash::of(body))
                .await?
                .header(CONTENT_LENGTH, body.len())
                .body(body.to_vec());
            if conditional {
                let etag = quoted_etag(&parse_strong_etag(etag.as_ref())?)?;
                request = request.header(IF_MATCH, etag);
            }
            let response = self.send(request).await?;
            let status = response.status();
            // Someone else replaced it first.
            if status.is_success() || (conditional && status == StatusCode::PRECONDITION_FAILED) {
                return Ok(());
            }
            if status == StatusCode::CONFLICT {
                return Err(conditional_request_conflict(url));
            }
            let failure = FailedRequest::read(response, self.upload_idle_timeout).await;
            if conditional && failure.is_not_implemented() && self.may_drop_conditionals() {
                conditional = false;
                continue;
            }
            return Err(failure.report("update", url));
        }
    }

    pub(crate) async fn get_action_manifest(
        &self,
        key: &CacheDigest,
    ) -> Result<Option<RemoteActionManifest>> {
        let url = self.object_url(ObjectKind::ActionManifest, key)?;
        retry_async("GET", &url, self.retries, || async {
            let request = self
                .signed(reqwest::Method::GET, &url, &PayloadHash::empty())
                .await?;
            let response = self.send(request).await?;
            if !response.status().is_success() {
                let failure = FailedRequest::read(response, self.upload_idle_timeout).await;
                return if self.reads_as_absent(&failure) {
                    Ok(None)
                } else {
                    Err(self.refusal(&failure, "read", &url))
                };
            }
            let etag = parse_strong_etag(response.headers().get(ETAG))?;
            let bytes = read_bounded_json(response, "action manifest").await?;
            Ok(Some(RemoteActionManifest { bytes, etag }))
        })
        .await
    }

    pub(crate) async fn put_action_manifest(
        &self,
        key: &CacheDigest,
        bytes: &[u8],
        expected_etag: Option<&str>,
    ) -> Result<ManifestPutOutcome> {
        let url = self.object_url(ObjectKind::ActionManifest, key)?;
        let body = bytes.to_vec();
        let expected_etag = expected_etag.map(quoted_etag).transpose()?;
        retry_async_within(Some(&self.write_stall), "PUT", &url, self.retries, || {
            self.write_attempt(async {
                if !self.conditionals_enabled() {
                    // Checked on every attempt: another write on this client may
                    // have found the store lacks conditions while this one waited.
                    // Writing these bytes now would skip the caller's re-read.
                    return Ok(ManifestPutOutcome::ConditionsUnsupported);
                }
                let request = self
                    .signed(reqwest::Method::PUT, &url, &PayloadHash::of(&body))
                    .await?
                    .header(CONTENT_LENGTH, body.len())
                    .body(body.clone());
                let request = match &expected_etag {
                    Some(etag) => request.header(IF_MATCH, etag),
                    None => request.header(IF_NONE_MATCH, "*"),
                };
                let response = self.send(request).await?;
                let status = response.status();
                if status.is_success() {
                    return Ok(ManifestPutOutcome::Stored);
                }
                if status == StatusCode::PRECONDITION_FAILED {
                    // Either the manifest moved under us or, for a create, one
                    // already exists. Both mean re-reading and merging.
                    return Ok(ManifestPutOutcome::PreconditionFailed);
                }
                if status == StatusCode::CONFLICT {
                    // A concurrent conditional write on the same key. S3 asks
                    // that this be retried rather than treated as a conflict of
                    // content.
                    return Err(conditional_request_conflict(&url));
                }
                let failure = FailedRequest::read(response, self.upload_idle_timeout).await;
                if failure.is_not_implemented() {
                    if self.may_drop_conditionals() {
                        // Nothing was written. The caller re-reads the manifest
                        // right before writing it without a condition, rather
                        // than overwriting whatever it read when its build began.
                        return Ok(ManifestPutOutcome::ConditionsUnsupported);
                    }
                    return Err(failure.report("update", &url).wrap_err(
                        "conditional writes are required but this store does not implement them",
                    ));
                }
                Err(failure.report("update", &url))
            })
        })
        .await
    }

    /// Whether a manifest update is guarded by the entity tag it was read with.
    pub(crate) fn manifest_writes_are_conditional(&self) -> bool {
        self.conditionals_enabled()
    }

    /// Store a task action manifest without a precondition.
    ///
    /// For use once [`ManifestPutOutcome::ConditionsUnsupported`] said the
    /// store refused one or conditions are off. `manifest` produces the bytes
    /// for each attempt, so a retry re-reads and merges rather than writing
    /// what was current before the retry delay. Success after a refusal is what
    /// shows the store, not an intermediary, lacks conditional writes, so it
    /// turns them off for the rest of the session.
    pub(crate) async fn put_action_manifest_unconditionally<F, Fut>(
        &self,
        key: &CacheDigest,
        manifest: F,
    ) -> Result<()>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<u8>>>,
    {
        let url = self.object_url(ObjectKind::ActionManifest, key)?;
        let manifest = &manifest;
        retry_async_within(
            Some(&self.write_stall),
            "PUT",
            &url,
            self.retries,
            || async {
                // Checked before the refresh, so an abandoned session does not
                // read a manifest it will not write.
                self.write_stall.check()?;
                // Only a failed PUT is retried here. The refresh does its own
                // retrying, so an error from it has already used up that budget
                // and goes straight back to the caller. It is a read, so the time
                // it takes is not charged to the upload budget either.
                let body = match manifest().await {
                    Ok(body) => body,
                    Err(error) => return Ok(Err(error)),
                };
                self.write_attempt(async {
                    let request = self
                        .signed(reqwest::Method::PUT, &url, &PayloadHash::of(&body))
                        .await?
                        .header(CONTENT_LENGTH, body.len())
                        .body(body);
                    let response = self.send(request).await?;
                    if response.status().is_success() {
                        return Ok(Ok(()));
                    }
                    Err(FailedRequest::read(response, self.upload_idle_timeout)
                        .await
                        .report("update", &url))
                })
                .await
            },
        )
        .await??;
        if self.may_drop_conditionals() {
            self.note_conditionals_unsupported();
        }
        Ok(())
    }

    pub(crate) async fn put_blob(&self, upload: &BlobUpload) -> Result<()> {
        upload.digest.validate()?;
        let url = self.object_url(ObjectKind::Blob, &upload.digest)?;
        self.write_stall.check()?;
        let prepared = PreparedBlob::prepare(
            &upload.source,
            &upload.digest,
            self.compression,
            self.compression_level,
        )
        .await?;
        retry_async_within(Some(&self.write_stall), "PUT", &url, self.retries, || {
            self.write_attempt(async {
                if self.create_blob(&url, &prepared).await? {
                    return Ok(());
                }
                // The blob is stored, which is what this upload is for, so
                // failing to keep it young is not the upload failing. Each
                // request is an attempt of its own, so that a bucket too slow
                // to answer is still charged to the upload budget.
                let held = self.write_attempt(self.held_blob(&url)).await;
                let renewed = match held {
                    Ok(HeldBlob::Recent) => Ok(()),
                    Ok(HeldBlob::Old) => {
                        self.write_attempt(self.renew_blob(
                            &url,
                            &upload.digest,
                            &upload.source,
                            &prepared,
                        ))
                        .await
                    }
                    // Expired since the create-only write found it, so this is
                    // the upload again, and its failure is the upload's.
                    Ok(HeldBlob::Gone) => {
                        self.create_blob(&url, &prepared).await?;
                        Ok(())
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = renewed {
                    // A bucket may refuse to have an object written twice.
                    debug!("the age of a blob in the remote cache was not renewed: {error:#}");
                }
                Ok(())
            })
        })
        .await
    }

    /// Store a blob create-only, returning whether this request created it.
    async fn create_blob(&self, url: &Url, prepared: &PreparedBlob<'_>) -> Result<bool> {
        match prepared {
            PreparedBlob::Identity(BlobSource::Bytes(bytes)) => {
                self.put_create_with_encoding(url, bytes, None).await
            }
            PreparedBlob::Identity(BlobSource::File(file)) => {
                self.put_create_file_with_encoding(url, file.path(), None)
                    .await
            }
            PreparedBlob::Identity(BlobSource::Path(path)) => {
                self.put_create_file_with_encoding(url, path, None).await
            }
            PreparedBlob::ZstdBytes { bytes, .. } => {
                self.put_create_with_encoding(url, bytes, Some("zstd"))
                    .await
            }
            PreparedBlob::ZstdFile { file, length, .. } => {
                self.put_create_staged_zstd_file(url, file, *length).await
            }
        }
    }

    /// How long ago a blob the store already holds was written, as far as
    /// deciding whether to write it again needs.
    async fn held_blob(&self, url: &Url) -> Result<HeldBlob> {
        let request = self
            .signed(reqwest::Method::HEAD, url, &PayloadHash::empty())
            .await?;
        let response = self.send(request).await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(HeldBlob::Gone);
        }
        if !status.is_success() {
            return Err(FailedRequest::read(response, self.upload_idle_timeout)
                .await
                .report("check", url));
        }
        let date = |name| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| httpdate::parse_http_date(value).ok())
        };
        let Some(written) = date(LAST_MODIFIED) else {
            return Ok(HeldBlob::Recent);
        };
        // Both times from the store, so this machine's clock does not matter.
        let now = date(DATE).unwrap_or_else(SystemTime::now);
        // A write time ahead of `now` is a new one.
        let recent = now
            .duration_since(written)
            .map_or(true, |age| age < BLOB_RENEWAL_AGE);
        Ok(if recent {
            HeldBlob::Recent
        } else {
            HeldBlob::Old
        })
    }

    /// Write a blob the store already holds again, so that an age-based
    /// lifecycle rule counts from now.
    async fn renew_blob(
        &self,
        url: &Url,
        digest: &CacheDigest,
        source: &BlobSource,
        prepared: &PreparedBlob<'_>,
    ) -> Result<()> {
        // A create-only write never replaces a good object with a damaged one,
        // and this one must not either: the local copy was verified when it
        // was stored, which may be long ago. For compressed payloads, the exact
        // bytes fed into the encoder were already hashed during preparation, so
        // checking that flag avoids both extra disk I/O and any mismatch
        // between a later source file and the compressed snapshot.
        let intact = match prepared {
            PreparedBlob::Identity(_) => match source {
                BlobSource::Bytes(bytes) => digest.matches_bytes(bytes)?,
                BlobSource::File(file) => matches_off_task(digest, file.path()).await?,
                BlobSource::Path(path) => matches_off_task(digest, path).await?,
            },
            PreparedBlob::ZstdBytes { verified, .. } | PreparedBlob::ZstdFile { verified, .. } => {
                *verified
            }
        };
        if !intact {
            bail!("the local copy of {} no longer matches it", digest.hash);
        }
        self.overwrite(url, prepared).await
    }

    /// Write an object whether or not one is already there.
    async fn overwrite(&self, url: &Url, prepared: &PreparedBlob<'_>) -> Result<()> {
        let timer = UploadTimer::new(self.upload_idle_timeout);
        let (payload, length, body, content_encoding) = match prepared {
            PreparedBlob::Identity(BlobSource::Bytes(bytes)) => (
                PayloadHash::of(bytes),
                bytes.len() as u64,
                timer.bytes(bytes::Bytes::copy_from_slice(bytes)),
                None,
            ),
            PreparedBlob::Identity(BlobSource::File(file)) => {
                let (payload, length, body) = unsigned_file_body(file.path(), &timer).await?;
                (payload, length, body, None)
            }
            PreparedBlob::Identity(BlobSource::Path(path)) => {
                let (payload, length, body) = unsigned_file_body(path, &timer).await?;
                (payload, length, body, None)
            }
            PreparedBlob::ZstdBytes { bytes, .. } => (
                PayloadHash::of(bytes),
                bytes.len() as u64,
                timer.bytes(bytes::Bytes::copy_from_slice(bytes)),
                Some("zstd"),
            ),
            PreparedBlob::ZstdFile { file, length, .. } => {
                let (payload, length, body) = positioned_unsigned_file_body(file, *length, &timer);
                (payload, length, body, Some("zstd"))
            }
        };
        let mut request = self
            .signed_from(&self.upload_client, reqwest::Method::PUT, url, &payload)
            .await?
            .header(CONTENT_LENGTH, length)
            .body(body);
        if let Some(encoding) = content_encoding {
            request = request.header(CONTENT_ENCODING, encoding);
        }
        let response = timer.bound(self.send(request)).await?;
        if response.status().is_success() {
            return Ok(());
        }
        Err(FailedRequest::read(response, self.upload_idle_timeout)
            .await
            .report("store", url))
    }

    /// Store bytes under a key that is their content address.
    ///
    /// Returns whether this request is what created the object; an object that
    /// was already there is success, since its key names these exact bytes.
    async fn put_create(&self, url: &Url, body: &[u8]) -> Result<bool> {
        self.put_create_with_encoding(url, body, None).await
    }

    async fn put_create_with_encoding(
        &self,
        url: &Url,
        body: &[u8],
        content_encoding: Option<&'static str>,
    ) -> Result<bool> {
        let mut dropped_condition = false;
        loop {
            let conditional = self.conditionals_enabled() && !dropped_condition;
            let timer = UploadTimer::new(self.upload_idle_timeout);
            let mut request = self
                .signed_from(
                    &self.upload_client,
                    reqwest::Method::PUT,
                    url,
                    &PayloadHash::of(body),
                )
                .await?
                .header(CONTENT_LENGTH, body.len())
                .body(timer.bytes(bytes::Bytes::copy_from_slice(body)));
            if let Some(encoding) = content_encoding {
                request = request.header(CONTENT_ENCODING, encoding);
            }
            if conditional {
                request = request.header(IF_NONE_MATCH, "*");
            }
            let response = timer.bound(self.send(request)).await?;
            match self.finish_create(url, response, conditional).await? {
                Some(created) => {
                    if dropped_condition {
                        self.note_conditionals_unsupported();
                    }
                    return Ok(created);
                }
                None => dropped_condition = true,
            }
        }
    }

    /// Store a file under a key that is its content address.
    ///
    /// The body is streamed with an explicit length rather than chunked, which
    /// S3 requires, and is signed as an unsigned payload so that a multi-gigabyte
    /// artifact is not read twice just to compute a hash TLS and the content
    /// address already stand behind.
    async fn put_create_file_with_encoding(
        &self,
        url: &Url,
        path: &Path,
        content_encoding: Option<&'static str>,
    ) -> Result<bool> {
        let mut dropped_condition = false;
        loop {
            let conditional = self.conditionals_enabled() && !dropped_condition;
            let file = tokio::fs::File::open(path).await?;
            let length = file.metadata().await?.len();
            let timer = UploadTimer::new(self.upload_idle_timeout);
            let mut request = self
                .signed_from(
                    &self.upload_client,
                    reqwest::Method::PUT,
                    url,
                    &PayloadHash::Unsigned,
                )
                .await?
                .header(CONTENT_LENGTH, length)
                .body(timer.stream(tokio_util::io::ReaderStream::new(file)));
            if let Some(encoding) = content_encoding {
                request = request.header(CONTENT_ENCODING, encoding);
            }
            if conditional {
                request = request.header(IF_NONE_MATCH, "*");
            }
            let response = timer.bound(self.send(request)).await?;
            match self.finish_create(url, response, conditional).await? {
                Some(created) => {
                    if dropped_condition {
                        self.note_conditionals_unsupported();
                    }
                    return Ok(created);
                }
                None => dropped_condition = true,
            }
        }
    }

    /// Store a pre-compressed anonymous staging file create-only, streaming
    /// each attempt from offset 0 with an independent positional cursor.
    async fn put_create_staged_zstd_file(
        &self,
        url: &Url,
        file: &Arc<std::fs::File>,
        length: u64,
    ) -> Result<bool> {
        let mut dropped_condition = false;
        loop {
            let conditional = self.conditionals_enabled() && !dropped_condition;
            let timer = UploadTimer::new(self.upload_idle_timeout);
            let (payload, length, body) = positioned_unsigned_file_body(file, length, &timer);
            let mut request = self
                .signed_from(&self.upload_client, reqwest::Method::PUT, url, &payload)
                .await?
                .header(CONTENT_LENGTH, length)
                .header(CONTENT_ENCODING, "zstd")
                .body(body);
            if conditional {
                request = request.header(IF_NONE_MATCH, "*");
            }
            let response = timer.bound(self.send(request)).await?;
            match self.finish_create(url, response, conditional).await? {
                Some(created) => {
                    if dropped_condition {
                        self.note_conditionals_unsupported();
                    }
                    return Ok(created);
                }
                None => dropped_condition = true,
            }
        }
    }

    /// Interpret the response to a create-only write.
    ///
    /// `None` asks the caller to send the same request again without its
    /// conditional header, the store having just refused one.
    async fn finish_create(
        &self,
        url: &Url,
        response: reqwest::Response,
        conditional: bool,
    ) -> Result<Option<bool>> {
        let status = response.status();
        if status.is_success() {
            return Ok(Some(true));
        }
        // Only a condition this request actually carried can have failed. A 412
        // against an unconditional write means something else refused it, and
        // reporting that as a stored object would lose the write silently.
        if conditional && status == StatusCode::PRECONDITION_FAILED {
            return Ok(Some(false));
        }
        if status == StatusCode::CONFLICT {
            return Err(conditional_request_conflict(url));
        }
        let failure = FailedRequest::read(response, self.upload_idle_timeout).await;
        if conditional && failure.is_not_implemented() {
            if self.may_drop_conditionals() {
                return Ok(None);
            }
            return Err(failure.report("store", url).wrap_err(
                "conditional writes are required but this store does not implement them",
            ));
        }
        Err(failure.report("store", url))
    }

    // Everything below is an extension a protocol server offers and a bucket
    // does not. Reporting absence is what routes the caller to the per-object
    // requests that every version of the protocol has made.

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
}

/// A blob payload prepared for S3 upload.
///
/// When zstd compression is enabled, the blob is compressed once up front so
/// retries, conditional-write fallbacks, and age-renewal overwrites send the
/// same compressed bytes and exact `Content-Length` without re-compressing.
/// The uncompressed input is hashed in-flight during compression so renewal
/// overwrites can never upload a compressed snapshot whose source was damaged.
enum PreparedBlob<'a> {
    Identity(&'a BlobSource),
    ZstdBytes {
        bytes: Vec<u8>,
        verified: bool,
    },
    ZstdFile {
        file: Arc<std::fs::File>,
        length: u64,
        verified: bool,
    },
}

impl<'a> PreparedBlob<'a> {
    async fn prepare(
        source: &'a BlobSource,
        digest: &CacheDigest,
        compression: S3Compression,
        level: i32,
    ) -> Result<Self> {
        match compression {
            S3Compression::None => Ok(Self::Identity(source)),
            S3Compression::Zstd => match source {
                BlobSource::Bytes(bytes) => {
                    let verified = digest.matches_bytes(bytes)?;
                    let compressed = compress_zstd_bytes(bytes, level).await?;
                    Ok(Self::ZstdBytes {
                        bytes: compressed,
                        verified,
                    })
                }
                BlobSource::File(file) => {
                    let (compressed, length, verified) =
                        compress_zstd_file(file.path(), digest, level).await?;
                    Ok(Self::ZstdFile {
                        file: Arc::new(compressed),
                        length,
                        verified,
                    })
                }
                BlobSource::Path(path) => {
                    let (compressed, length, verified) =
                        compress_zstd_file(path, digest, level).await?;
                    Ok(Self::ZstdFile {
                        file: Arc::new(compressed),
                        length,
                        verified,
                    })
                }
            },
        }
    }
}

enum IncrementalHasher {
    Blake3(Box<blake3::Hasher>),
    Sha256(Box<sha2::Sha256>),
}

impl IncrementalHasher {
    fn new(algorithm: DigestAlgorithm) -> Self {
        match algorithm {
            DigestAlgorithm::Blake3 => Self::Blake3(Box::new(blake3::Hasher::new())),
            DigestAlgorithm::Sha256 => Self::Sha256(Box::new(sha2::Sha256::new())),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Blake3(hasher) => {
                hasher.update(bytes);
            }
            Self::Sha256(hasher) => {
                hasher.update(bytes);
            }
        }
    }

    fn finish_hex(self) -> String {
        match self {
            Self::Blake3(hasher) => hasher.finalize().to_hex().to_string(),
            Self::Sha256(hasher) => hex::encode(hasher.finalize()),
        }
    }
}

/// Wraps an `AsyncRead` and hashes every byte delivered through `poll_read`.
struct DigestReader<R> {
    inner: R,
    hasher: IncrementalHasher,
    bytes: u64,
}

impl<R> DigestReader<R> {
    fn new(inner: R, algorithm: DigestAlgorithm) -> Self {
        Self {
            inner,
            hasher: IncrementalHasher::new(algorithm),
            bytes: 0,
        }
    }

    fn matches(self, digest: &CacheDigest) -> bool {
        self.bytes == digest.size && self.hasher.finish_hex() == digest.hash
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for DigestReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let newly_read = &buf.filled()[before..];
                self.bytes += newly_read.len() as u64;
                self.hasher.update(newly_read);
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

/// Create an anonymous, private temporary file for zstd upload staging.
///
/// On Unix, `tempfile::tempfile_in(parent)` opens a `0600` file on the same
/// filesystem as `source_path` and unlinks its directory entry immediately, so
/// concurrent CAS garbage collection never sees a staging file in a shard
/// directory and large artifacts do not consume `/tmp`. On non-Unix platforms
/// where an open temp file keeps a directory entry, `tempfile::tempfile()`
/// places it in the system temp directory outside the CAS tree.
fn private_staging_file(source_path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::PermissionsExt;
        let file = source_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .and_then(|parent| tempfile::tempfile_in(parent).ok())
            .map_or_else(tempfile::tempfile, Ok)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file
    };
    #[cfg(not(unix))]
    let file = {
        let _ = source_path;
        tempfile::tempfile()?
    };
    Ok(file)
}

async fn compress_zstd_bytes(bytes: &[u8], level: i32) -> Result<Vec<u8>> {
    let mut encoder = async_compression::tokio::bufread::ZstdEncoder::with_quality(
        std::io::Cursor::new(bytes),
        async_compression::Level::Precise(level),
    );
    let mut compressed = Vec::new();
    encoder.read_to_end(&mut compressed).await?;
    Ok(compressed)
}

async fn compress_zstd_file(
    path: &Path,
    digest: &CacheDigest,
    level: i32,
) -> Result<(std::fs::File, u64, bool)> {
    let input = DigestReader::new(tokio::fs::File::open(path).await?, digest.algorithm_kind()?);
    let mut encoder = async_compression::tokio::bufread::ZstdEncoder::with_quality(
        tokio::io::BufReader::new(input),
        async_compression::Level::Precise(level),
    );
    let staging = private_staging_file(path)?;
    let mut output = tokio::fs::File::from_std(staging.try_clone()?);
    let length = tokio::io::copy(&mut encoder, &mut output).await?;
    output.flush().await?;
    drop(output);
    let verified = encoder.into_inner().into_inner().matches(digest);
    Ok((staging, length, verified))
}

/// Maximum compressed wire bytes accepted for a zstd-encoded blob of
/// `uncompressed_size` bytes.
///
/// Incompressible data adds only a small frame header plus a few bytes per
/// 128 KiB block, so `uncompressed_size + uncompressed_size / 4 + 64 KiB`
/// gives generous headroom for any valid frame while rejecting streams padded
/// with endless skippable or empty frames that never expand past `digest.size`.
fn max_compressed_bytes(uncompressed_size: u64) -> u64 {
    uncompressed_size
        .saturating_add(uncompressed_size / 4)
        .saturating_add(64 * 1024)
}

fn bounded_zstd_decoder(
    response: reqwest::Response,
    digest_size: u64,
) -> async_compression::tokio::bufread::ZstdDecoder<
    tokio_util::io::StreamReader<
        impl futures_util::Stream<Item = std::io::Result<bytes::Bytes>>,
        bytes::Bytes,
    >,
> {
    let limit = max_compressed_bytes(digest_size);
    let mut read_compressed = 0u64;
    let stream = response.bytes_stream().map(move |chunk| match chunk {
        Ok(bytes) => {
            read_compressed = read_compressed.saturating_add(bytes.len() as u64);
            if read_compressed > limit {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "remote cache zstd blob exceeded its {limit} byte compressed input limit"
                    ),
                ))
            } else {
                Ok(bytes)
            }
        }
        Err(error) => Err(std::io::Error::other(error)),
    });
    let mut decoder = async_compression::tokio::bufread::ZstdDecoder::new(
        tokio_util::io::StreamReader::new(stream),
    );
    decoder.multiple_members(true);
    decoder
}

/// Content coding declared on a fetched S3 blob response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseEncoding {
    Identity,
    Zstd,
}

fn response_encoding(headers: &HeaderMap) -> Result<ResponseEncoding> {
    let mut encoding = ResponseEncoding::Identity;
    for value in headers.get_all(CONTENT_ENCODING) {
        let raw = value
            .to_str()
            .map_err(|_| err!("remote cache blob has non-ASCII Content-Encoding header"))?;
        for token in raw.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if token.eq_ignore_ascii_case("identity") {
                continue;
            }
            if token.eq_ignore_ascii_case("zstd") {
                if encoding == ResponseEncoding::Zstd {
                    bail!("remote cache blob has duplicate zstd Content-Encoding");
                }
                encoding = ResponseEncoding::Zstd;
            } else {
                bail!("remote cache blob has unsupported Content-Encoding: {token:?}");
            }
        }
    }
    Ok(encoding)
}

/// Whether the file at `path` still holds what `digest` names.
///
/// Hashing a large output takes long enough to hold up the other transfers
/// that share the caller's task, so it runs off it.
async fn matches_off_task(digest: &CacheDigest, path: &Path) -> Result<bool> {
    let (digest, path) = (digest.clone(), path.to_path_buf());
    tokio::task::spawn_blocking(move || digest.matches_file(&path)).await?
}

/// A file as a streamed, unsigned request body, with its length.
async fn unsigned_file_body(
    path: &Path,
    timer: &UploadTimer,
) -> Result<(PayloadHash, u64, reqwest::Body)> {
    let file = tokio::fs::File::open(path).await?;
    let length = file.metadata().await?.len();
    let body = timer.stream(tokio_util::io::ReaderStream::new(file));
    Ok((PayloadHash::Unsigned, length, body))
}

#[cfg(unix)]
fn read_file_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(windows)]
fn read_file_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

/// Stream an open staging file from offset 0 using positional reads so each
/// attempt maintains its own independent cursor and can never collide with an
/// in-flight read from a previous timed-out or aborted attempt.
fn positioned_unsigned_file_body(
    file: &Arc<std::fs::File>,
    length: u64,
    timer: &UploadTimer,
) -> (PayloadHash, u64, reqwest::Body) {
    const CHUNK_SIZE: usize = 64 * 1024;
    let stream = futures_util::stream::try_unfold(
        (Arc::clone(file), 0u64),
        move |(file, offset)| async move {
            if offset >= length {
                return Ok(None);
            }
            let to_read = ((length - offset) as usize).min(CHUNK_SIZE);
            let read_file = Arc::clone(&file);
            let chunk = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                let mut buf = vec![0u8; to_read];
                let read = read_file_at(&read_file, &mut buf, offset)?;
                buf.truncate(read);
                Ok(buf)
            })
            .await
            .map_err(std::io::Error::other)??;
            if chunk.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "staged zstd file ended before its recorded length",
                ));
            }
            let next_offset = offset + chunk.len() as u64;
            Ok(Some((bytes::Bytes::from(chunk), (file, next_offset))))
        },
    );
    (PayloadHash::Unsigned, length, timer.stream(stream))
}

/// A concurrent conditional write, which S3 asks callers to retry.
fn conditional_request_conflict(url: &Url) -> jdx_err::Report {
    jdx_err::Report::new(TransientRequest::Conflict).wrap_err(format!(
        "a concurrent conditional write to {url} conflicted"
    ))
}

/// A request that failed, read far enough to say why.
///
/// The body is consumed here because deciding what a failure means can depend
/// on the store's own error code, and a response cannot be read twice.
struct FailedRequest {
    status: StatusCode,
    code: Option<String>,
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
                .and_then(|value| parse_retry_after(value, SystemTime::now())),
            _ => None,
        };
        // Bounded like every other body this client reads. An error document is
        // a diagnostic, and a store that streams without end must not be able to
        // exhaust this process through one.
        let mut body = Vec::new();
        while body.len() < MAX_ERROR_BODY_BYTES {
            let Some(chunk) = diagnostic_chunk(&mut response, idle).await else {
                break;
            };
            body.extend_from_slice(&chunk);
        }
        body.truncate(MAX_ERROR_BODY_BYTES);
        Self {
            status,
            code: error_code(&String::from_utf8_lossy(&body)).map(str::to_string),
            retry_after,
        }
    }

    /// Whether the store is saying it does not implement what was asked of it.
    ///
    /// S3-compatible stores disagree about how to say this. AWS answers `501`
    /// for an unimplemented feature, while some others answer `400` with
    /// `NotImplemented` in the document. A bare `400` is not enough on its own:
    /// it is also how a store reports a request it merely disliked.
    fn is_not_implemented(&self) -> bool {
        self.status == StatusCode::NOT_IMPLEMENTED
            || (self.status == StatusCode::BAD_REQUEST
                && self.code.as_deref() == Some("NotImplemented"))
    }

    /// Whether S3 rejected the credentials themselves, rather than declining
    /// this one object.
    ///
    /// These codes say the request never authenticated, which no bucket policy
    /// can explain away. `AccessDenied` deliberately is not among them: it is
    /// what an absent object looks like without `s3:ListBucket`.
    fn is_credentials_rejected(&self) -> bool {
        matches!(
            (self.status, self.code.as_deref()),
            (
                StatusCode::BAD_REQUEST,
                Some("ExpiredToken" | "TokenRefreshRequired" | "InvalidToken")
            ) | (
                StatusCode::FORBIDDEN,
                Some(
                    "SignatureDoesNotMatch"
                        | "InvalidAccessKeyId"
                        | "InvalidSecurity"
                        | "ExpiredToken"
                        | "TokenRefreshRequired"
                        | "RequestTimeTooSkewed"
                )
            )
        )
    }

    /// Whether the store is asking to be tried again.
    ///
    /// `500` and `503` are how S3 reports an internal error and a prefix under
    /// too much load, and it documents both as the client's to retry. `501` is
    /// deliberately absent: a store that does not implement something will not
    /// implement it a moment later.
    fn is_retryable(&self) -> bool {
        matches!(self.status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
    }

    fn report(&self, verb: &str, url: &Url) -> jdx_err::Report {
        let detail = match &self.code {
            Some(code) => format!("failed to {verb} {url}: {} ({code})", self.status),
            None => format!("failed to {verb} {url}: {}", self.status),
        };
        if self.is_retryable() {
            // The protocol client gets this for free: `error_for_status` hands
            // `is_transient` a `reqwest::Error` carrying the status. Nothing
            // here produces one, so a retryable status has to say so itself,
            // or a `503` under load would fail a build that asked for retries.
            return jdx_err::Report::new(TransientRequest::S3 {
                throttled: self.status == StatusCode::TOO_MANY_REQUESTS
                    || (self.status == StatusCode::SERVICE_UNAVAILABLE
                        && self.code.as_deref() == Some("SlowDown")),
                retry_after: self.retry_after,
            })
            .wrap_err(detail);
        }
        err!(detail)
    }
}

fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        let delay = Duration::from_secs(value.parse().ok()?);
        // Ignore values too large to represent as a timer deadline.
        return Instant::now().checked_add(delay).map(|_| delay);
    }
    httpdate::parse_http_date(value)
        .ok()?
        .duration_since(now)
        .ok()
}

/// Extract the `<Code>` of an S3 error document.
///
/// S3 reports errors as XML, but only the code is ever acted on, so it is
/// scanned for rather than parsed with an XML reader this crate would otherwise
/// not need.
fn error_code(body: &str) -> Option<&str> {
    let start = body.find("<Code>")? + "<Code>".len();
    let end = body[start..].find("</Code>")? + start;
    Some(body[start..end].trim()).filter(|code| !code.is_empty())
}

/// Reject a bucket name that could not address the store it names.
fn validate_bucket(bucket: &str) -> Result<()> {
    let bucket = bucket.trim();
    if bucket.is_empty() {
        bail!("an S3 remote cache needs a bucket");
    }
    if bucket.contains('/') || bucket.starts_with('.') || bucket.ends_with('.') {
        bail!("invalid S3 bucket name {bucket:?}");
    }
    Ok(())
}

/// Normalize a key prefix to empty, or to something ending in a single `/`.
fn normalize_prefix(prefix: &str) -> Result<String> {
    let prefix = prefix.trim().trim_matches('/');
    if prefix.is_empty() {
        return Ok(String::new());
    }
    validate_key_path(prefix, "remote cache prefix")?;
    Ok(format!("{prefix}/"))
}

/// Reject anything that would not survive being spliced into an object key.
///
/// The protocol carries the namespace in a header, where a server decides what
/// it means. In a bucket it is part of the key, so it has to be something a key
/// can hold and something that cannot climb out of its own prefix.
fn validate_key_path(value: &str, what: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty() {
        bail!("{what} must not be empty");
    }
    if value.starts_with('/') || value.ends_with('/') {
        bail!("{what} {value:?} must not start or end with a slash");
    }
    for segment in value.split('/') {
        if segment.is_empty() {
            bail!("{what} {value:?} must not contain an empty path segment");
        }
        if segment == "." || segment == ".." {
            bail!("{what} {value:?} must not contain a relative path segment");
        }
        if !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            bail!(
                "{what} {value:?} must use only letters, digits, '.', '_', '-', and '/' \
                 when the remote cache is an object store"
            );
        }
    }
    Ok(())
}

/// Resolve the bucket root a key is joined onto.
///
/// A custom endpoint addresses the bucket in the path, which is what MinIO and
/// R2 expect and what a bucket whose name is not a valid DNS label requires.
/// AWS itself is addressed by host, since a bucket-named host is what its TLS
/// certificate covers -- unless the name contains a dot, which the wildcard
/// certificate does not match.
fn base_url(config: &S3RemoteCacheConfig) -> Result<Url> {
    let bucket = config.bucket.trim();
    let (mut url, path_style) = match &config.endpoint {
        Some(endpoint) => (endpoint.clone(), config.force_path_style.unwrap_or(true)),
        None => (
            format!("https://s3.{}.amazonaws.com", config.region.trim()).parse()?,
            config
                .force_path_style
                .unwrap_or_else(|| bucket.contains('.')),
        ),
    };
    if path_style {
        let path = url.path().trim_end_matches('/').to_string();
        url.set_path(&format!("{path}/{bucket}/"));
    } else {
        let host = url
            .host_str()
            .ok_or_else(|| err!("an S3 endpoint must have a host"))?;
        url.set_host(Some(&format!("{bucket}.{host}")))?;
        // An endpoint may carry a path, and moving the bucket into the host is
        // no reason to drop it: a gateway at /s3 still wants to be asked at /s3.
        let path = url.path().trim_end_matches('/').to_string();
        url.set_path(&format!("{path}/"));
    }
    Ok(url)
}

#[cfg(test)]
#[path = "remote_s3_tests.rs"]
mod tests;
