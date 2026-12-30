//! Protocol and storage primitives for mbx build caches.
//!
//! This crate contains the types shared by cache clients, the task-scoped
//! cache agent, and remote cache implementations. Protocol records are
//! serialized with [`canonical_json`] before hashing; changing their shape is
//! therefore a wire-format change, not merely an implementation detail.
//!
//! Most consumers start with [`CacheDigest`] and the local stores
//! [`LocalCas`] and [`LocalActionCache`]. Remote clients use
//! [`RemoteCacheClient`], while mbx's compiler shim communicates with a
//! [`CacheAgent`] using [`AgentRequest`] and [`AgentResponse`].
//!
//! ```
//! use mbx_cache_core::{CacheDigest, canonical_json};
//! use serde::Serialize;
//!
//! #[derive(Serialize)]
//! struct Key<'a> {
//!     compiler: &'a str,
//!     source: CacheDigest,
//! }
//!
//! let source = CacheDigest::blake3(b"fn main() {}\n");
//! let bytes = canonical_json(&Key { compiler: "rustc", source })?;
//! let action = CacheDigest::blake3(&bytes);
//! assert_eq!(action.algorithm, "blake3");
//! # Ok::<(), jdx_err::Report>(())
//! ```
#![deny(missing_docs)]

use jdx_err::{Result, bail, err};
use log::warn;
use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use url::Url;

pub mod action_slot;
mod agent;
mod client;
mod imds;
mod local;
mod path_mapping;
pub mod prefix_coding;
mod reachability;
mod remote_client;
mod remote_http;
mod remote_oci;
mod remote_s3;
mod shared_file;
mod sigv4;
mod stall;
mod upload_timer;
mod uploads;

pub use action_slot::ActionSlot;
pub use agent::{
    AGENT_PROTOCOL_VERSION, ActionDiagnostic, AgentEvent, AgentEventObserver, AgentRemoteCache,
    AgentRequest, AgentResponse, AgentStats, COMPILATION_RECORDED, COMPILATION_UNCONSULTED,
    CacheAgent, CompilationRecord, CompileMetadata, CompilerStats, FileDigestCache,
    FileDigestResolution, FileDigestScope, FileIdentity, FileObjectIdentity, FileSnapshot,
    HitSourceStats, IncrementalState, NoFileDigestCache, PinnedFile, PinnedState,
    RecordedFileDigest, RestoreStats, SharedStateMetrics, TASK_MANIFEST_GENERATION,
    ValidatedFileDigest, WrapperSpan, WrapperTiming, compiler_record_dir, compiler_record_path,
    decode_task_manifest_bin, digest_file, digest_file_validated, encode_task_manifest_bin,
    generation_task_identity, is_task_identity, merge_task_action_predictions, read_task_manifest,
    task_manifest_actions, task_manifest_exists, write_task_manifest,
};
pub use client::BlockingAgentClient;
pub use imds::{InstanceRoleCredentials, TemporaryCredentials};
pub use local::{
    ACTION_CONFLICT_MESSAGE, ActionStoreOutcome, CapturedOutput, LocalActionCache, LocalCas,
    STORE_SPACE_REFUSED_MESSAGE, SpaceReserve, StoreSpaceRefused, USE_REFRESH, read_untouched,
    record_file_use,
};
pub use mbx_cache_protocol::{
    ACTION_PROMISE_MEDIA_TYPE, ACTION_RESULT_BATCH_MEDIA_TYPE, ACTION_RESULT_MEDIA_TYPE,
    ActionPrediction, ActionPromiseCompletion, ActionPromiseJoin, ActionPromiseState,
    ActionResult as RemoteActionResult, BLOB_MEDIA_TYPE, BLOB_PACK_BLOBS_HEADER,
    BLOB_PACK_BYTES_HEADER, BLOB_PACK_HEADER_BYTES, BLOB_PACK_MAGIC, BLOB_PACK_MEDIA_TYPE,
    BLOB_PACK_RECEIPT_MEDIA_TYPE, CLIENT_METADATA_MEDIA_TYPE, Capabilities, CapabilityFeatures,
    CapabilityLimits, CapabilityProtocol, CcMetadata, DIGEST_LIST_MEDIA_TYPE, DIRECTORY_MEDIA_TYPE,
    Digest as CacheDigest, DigestAlgorithm, Directory as CacheDirectory,
    DirectoryNode as CacheDirectoryNode, FileNode as CacheFileNode, MAX_ACTION_PREDICTION_PAYLOAD,
    MAX_ACTION_PROMISE_CLAIM_BYTES, NAMESPACE_HEADER, PROTOCOL_HEADER, PROTOCOL_VERSION,
    RustcMetadata, SymlinkNode as CacheSymlinkNode, TASK_ACTION_MANIFEST_MEDIA_TYPE,
    TaskActionManifest,
};
pub use path_mapping::{
    PathAliases, PathMapping, PathNormalizationError, normalize_mapped_path,
    normalize_resolved_mapped_path, normalize_resolved_mapped_path_with, resolve_path_mappings,
};
pub use reachability::{is_remote_unreachable, was_skipped_as_unreachable};
use remote_http::HttpRemoteCache;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub use remote_http::fuzz_decode_blob_pack;
pub(crate) use remote_http::{BlobPackLimits, blob_pack_chunk};
use remote_oci::OciRemoteCache;
pub use remote_oci::{OciRemoteCacheConfig, parse_oci_url, reject_oci_parent_segments};
use remote_s3::S3RemoteCache;
pub use remote_s3::{
    DEFAULT_S3_COMPRESSION_LEVEL, MAX_S3_COMPRESSION_LEVEL, MIN_S3_COMPRESSION_LEVEL,
    S3Compression, S3ConditionalWrites, S3RemoteCacheConfig, validate_s3_compression_level,
};
pub use shared_file::{clone_or_copy, open_shared_lock, shared_tempfile_builder};
pub use sigv4::S3Credentials;

/// The directory, at the root of a result's output tree, holding the record
/// of the incremental state the compile finished with.
///
/// It holds one file, [`INCREMENTAL_STATE_RECORD`]: where and by what the
/// state was recorded, and the digest of the packed state. The packed state
/// is an ordinary stored object that no tree names, so a result's tree is
/// complete whether or not its packed state is present, and a store or
/// remote that lacks it still serves the result.
///
/// The directory is not an output. Prefetch and a hit fetch it like any other
/// part of the tree, but restoring a result never writes it into the target
/// directory. The leading dot keeps it from colliding with anything a
/// compiler names, and an output tree lists compiler outputs as files, never
/// as directories.
pub const INCREMENTAL_STATE_DIRECTORY: &str = ".mbx-incremental-state";

/// The one file in [`INCREMENTAL_STATE_DIRECTORY`].
pub const INCREMENTAL_STATE_RECORD: &str = "state.json";

/// Whether a child of the directory at `parent` is left out of what a
/// restore writes: [`INCREMENTAL_STATE_DIRECTORY`] at the root of an output
/// tree.
pub fn is_incremental_state_entry(parent_is_output_root: bool, child: &CacheDirectoryNode) -> bool {
    parent_is_output_root && child.name == INCREMENTAL_STATE_DIRECTORY
}

/// The packed incremental state named by the state record in an output tree
/// rooted at `root`, read through `read`.
///
/// This decides which object, besides a result's tree, belongs with the
/// result: stores walking what a result reaches add it when they hold it and
/// skip it otherwise. Anything missing or unreadable along the way, and a
/// record naming no packed state, gives `None`.
pub fn incremental_state_object(
    root: &CacheDirectory,
    mut read: impl FnMut(&CacheDigest) -> Option<Vec<u8>>,
) -> Option<CacheDigest> {
    #[derive(Deserialize)]
    struct Record {
        #[serde(default)]
        packed_state: Option<CacheDigest>,
    }
    let child = root
        .directories
        .iter()
        .find(|child| child.name == INCREMENTAL_STATE_DIRECTORY)?;
    let directory: CacheDirectory = serde_json::from_slice(&read(&child.digest)?).ok()?;
    let record = directory
        .files
        .iter()
        .find(|file| file.name == INCREMENTAL_STATE_RECORD)?;
    serde_json::from_slice::<Record>(&read(&record.digest)?)
        .ok()?
        .packed_state
}
/// Cap the JSON bodies a remote cache can hand back. Blob downloads are bounded
/// by the size their digest promises, but action results and manifests carry no
/// such claim, so without an explicit ceiling a hostile or broken server can
/// stream until this process runs out of memory -- for manifests, long before
/// `validate_task_manifest` ever sees the payload. The bound matches the agent's
/// own request ceiling so both ends of the protocol refuse the same magnitude.
const MAX_REMOTE_JSON_BYTES: u64 = 16 * 1024 * 1024;
/// Ceiling on the opaque part of an entity tag this client will carry back.
///
/// A tag is only ever echoed into `If-Match`, so its length is bounded to keep
/// a server from choosing how large a request header this client sends.
const MAX_ETAG_BYTES: usize = 256;
// Match the server's default maximum while retaining a client-side ceiling
// when the remote advertises or names something larger.
const MAX_REMOTE_BLOB_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const MAX_STAGED_BLOB_PACK_BYTES: u64 = 256 * 1024 * 1024;
const MAX_STAGED_BLOB_PACK_ITEMS: usize = 2 * 1024;
const BLOB_PACK_TIMEOUT_BYTES_PER_UNIT: u64 = MAX_STAGED_BLOB_PACK_BYTES / 4;
const BLOB_PACK_TIMEOUT_ITEMS_PER_UNIT: usize = MAX_STAGED_BLOB_PACK_ITEMS / 4;
/// Bytes read from one pack member before the next chunk is yielded.
const PACK_STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// Actions looked up in one batched request.
///
/// A prefetch wants its first results back while the rest are still being
/// answered, so a batch stays small enough to keep the download pipeline fed
/// rather than as large as a server would accept.
const MAX_ACTION_BATCH_ITEMS: usize = 256;
/// Ceiling on one batched action-result response, scaled by what was asked for.
const MAX_ACTION_RESULT_BYTES: u64 = 64 * 1024;

/// Serialize a protocol object using the JSON Canonicalization Scheme.
///
/// Action digests are computed from these bytes, so callers must not use
/// serde's struct field order as part of the wire contract.
pub fn canonical_json(value: &impl Serialize) -> Result<Vec<u8>> {
    Ok(mbx_cache_protocol::canonical_json(value)?)
}

#[derive(
    Debug,
    Clone,
    Copy,
    Serialize,
    Deserialize,
    Default,
    strum::EnumString,
    strum::Display,
    PartialEq,
    Eq,
)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
/// Operations permitted against a configured remote cache.
pub enum RemoteCacheMode {
    /// Permit reads from and writes to the remote cache.
    #[default]
    ReadWrite,
    /// Permit reads but never publish new objects.
    ReadOnly,
    /// Publish objects but never satisfy lookups from the remote cache.
    WriteOnly,
}

impl RemoteCacheMode {
    /// Whether this mode permits remote cache reads.
    pub fn reads(self) -> bool {
        matches!(self, Self::ReadWrite | Self::ReadOnly)
    }

    /// Whether this mode permits remote cache writes.
    pub fn writes(self) -> bool {
        matches!(self, Self::ReadWrite | Self::WriteOnly)
    }
}

/// Connection, authentication, and retry settings for [`RemoteCacheClient`].
pub struct RemoteCacheConfig {
    /// Base URL of the remote cache service.
    pub base_url: Url,
    /// Server-side namespace used to isolate cache objects.
    pub namespace: String,
    /// Static bearer token, if configured directly.
    pub token: Option<String>,
    /// File containing a bearer token that may be refreshed externally.
    pub token_file: Option<PathBuf>,
    /// Audience used when obtaining an OIDC token from the CI environment.
    pub oidc_audience: Option<String>,
    /// Maximum time allowed to establish a connection.
    pub connect_timeout: Duration,
    /// Maximum time without progress: without response data for ordinary
    /// requests, and without the server taking more of the body or answering
    /// for blob uploads.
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

/// Backing data for a blob upload.
pub enum BlobSource {
    /// Bytes held in memory.
    Bytes(Vec<u8>),
    /// A temporary file whose lifetime is owned by the upload.
    File(tempfile::NamedTempFile),
    /// A persistent file at the given path.
    Path(PathBuf),
}

/// A digest paired with the data to upload under that digest.
pub struct BlobUpload {
    /// Expected digest and length of the source data.
    pub digest: CacheDigest,
    /// Data source read by [`RemoteCacheClient::put_blob`].
    pub source: BlobSource,
}

/// Task action-manifest bytes returned with their concurrency token.
pub struct RemoteActionManifest {
    /// Raw canonical manifest JSON.
    pub bytes: Vec<u8>,
    /// Entity tag used for conditional manifest replacement.
    pub etag: String,
}

/// A verified set of remote CAS objects downloaded through blob-pack streams.
pub struct RemoteBlobPack {
    _directory: tempfile::TempDir,
    /// Verified blobs paired with paths in this pack's temporary directory.
    pub blobs: Vec<(CacheDigest, PathBuf)>,
    /// Number of HTTP pack requests needed to retrieve the requested set.
    pub requests: u64,
    /// Unique digests requested from the remote service.
    pub requested: Vec<CacheDigest>,
    /// Number of verified blob frames received.
    pub blob_count: u64,
    /// Total unframed blob payload bytes received.
    pub payload_bytes: u64,
    /// Total bytes received including framing.
    pub framed_bytes: u64,
}

/// What a server did with the blobs in an uploaded pack.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct BlobPackReceipt {
    /// Blobs this request added to the remote cache.
    #[serde(default)]
    pub created: u64,
    /// Blobs the remote cache already held.
    #[serde(default)]
    pub existing: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Result of a conditional task-manifest write.
pub enum ManifestPutOutcome {
    /// The manifest was stored.
    Stored,
    /// The supplied entity-tag precondition did not match.
    PreconditionFailed,
    /// The store does not implement the precondition, or this session has
    /// already found that out, and nothing was written.
    ///
    /// Re-read the manifest, merge, and write it with
    /// [`RemoteCacheClient::put_action_manifest_unconditionally`].
    ConditionsUnsupported,
}

/// A client for a remote mbx cache.
///
/// The client validates digests, response sizes, media types, and redirects at
/// the protocol boundary. It is safe to share between asynchronous tasks.
///
/// Which service is on the other end is not part of this type's contract. A
/// cache server speaks the full protocol; an object store answers the same
/// lookups without the extensions built on top of it, and reports that by
/// declining them rather than by failing.
pub struct RemoteCacheClient {
    backend: Backend,
}

/// The service a [`RemoteCacheClient`] talks to.
///
/// Backends are a closed set, so they dispatch through an enum rather than a
/// trait: an `async fn` in a trait is not object-safe, and boxing every call to
/// work around that would buy nothing here.
enum Backend {
    Http(HttpRemoteCache),
    S3(S3RemoteCache),
    Oci(OciRemoteCache),
}

impl RemoteCacheClient {
    /// Construct a client and validate its URL and authentication settings.
    pub fn new(config: RemoteCacheConfig) -> Result<Self> {
        Ok(Self {
            backend: Backend::Http(HttpRemoteCache::new(config)?),
        })
    }

    /// Bound the wall clock this session may lose to reads that fail.
    ///
    /// `download_timeout` bounds one logical download; this bounds their sum.
    /// Without it an unhealthy server charges every object that deadline again,
    /// so a build can spend longer failing to read the cache than it would have
    /// spent compiling. Reads are best effort, so exhausting this budget stops
    /// them for the rest of the session rather than failing the build.
    ///
    /// `Duration::ZERO` keeps reading however long the remote takes to fail.
    pub fn with_read_stall_budget(mut self, budget: Duration) -> Self {
        match &mut self.backend {
            Backend::Http(client) => client.set_read_stall_budget(budget),
            Backend::S3(store) => store.set_read_stall_budget(budget),
            Backend::Oci(store) => store.set_read_stall_budget(budget),
        }
        self
    }

    /// Bound the wall clock this session may lose to uploads that fail.
    ///
    /// Every failed transient attempt (a timeout, a refused connection, a 5xx)
    /// is charged against the budget. Once it is spent, uploads stop for the
    /// rest of the session and builds finish locally, instead of each queued
    /// object waiting out its own timeouts against a server that is down.
    /// Uploads are best effort, so abandoning them never fails the build.
    ///
    /// `Duration::ZERO` keeps uploading however long the remote takes to fail.
    pub fn with_write_stall_budget(mut self, budget: Duration) -> Self {
        match &mut self.backend {
            Backend::Http(client) => client.set_write_stall_budget(budget),
            Backend::S3(store) => store.set_write_stall_budget(budget),
            Backend::Oci(store) => store.set_write_stall_budget(budget),
        }
        self
    }

    /// Whether this session has stopped uploading because the remote kept
    /// failing. See [`Self::with_write_stall_budget`].
    pub fn writes_abandoned(&self) -> bool {
        match &self.backend {
            Backend::Http(client) => client.writes_abandoned(),
            Backend::S3(store) => store.writes_abandoned(),
            Backend::Oci(store) => store.writes_abandoned(),
        }
    }

    /// Whether requests are being skipped because the remote cannot be reached.
    ///
    /// A few connections in a row that could not be opened, with no response
    /// between them, make the remote unreachable. Until it answers a background
    /// probe, every operation on this client fails at once with an error
    /// [`is_remote_unreachable`] recognises, instead of each being sent and
    /// retried against a server that is not there. This is reported once, when
    /// it happens and when it ends.
    pub fn is_unreachable(&self) -> bool {
        match &self.backend {
            Backend::Http(client) => client.is_unreachable(),
            Backend::S3(store) => store.is_unreachable(),
            Backend::Oci(store) => store.is_unreachable(),
        }
    }

    /// Construct a client backed directly by an S3-compatible object store.
    ///
    /// The store answers the same lookups a cache server does, without the
    /// extensions built on top of the protocol. Without credentials in `config`
    /// the client only reads. See [`S3RemoteCacheConfig`].
    pub fn new_s3(config: S3RemoteCacheConfig) -> Result<Self> {
        Ok(Self {
            backend: Backend::S3(S3RemoteCache::new(config)?),
        })
    }

    /// Construct a client backed by an OCI registry.
    ///
    /// The registry answers the same lookups a cache server does, without the
    /// extensions built on top of the protocol. See [`OciRemoteCacheConfig`].
    pub fn new_oci(config: OciRemoteCacheConfig) -> Result<Self> {
        Ok(Self {
            backend: Backend::Oci(OciRemoteCache::new(config)?),
        })
    }

    /// Construct an S3 client whose credentials come from an EC2 instance role
    /// and are renewed before they expire.
    ///
    /// `config.credentials` and `expires_at` are the credentials the role
    /// returned when `provider` was first asked, and the instant they lapse.
    /// From then on the client fetches a new set from `provider` shortly
    /// before that, so a session that outlives its credentials keeps working.
    pub fn new_s3_with_instance_role(
        config: S3RemoteCacheConfig,
        provider: InstanceRoleCredentials,
        expires_at: std::time::SystemTime,
    ) -> Result<Self> {
        Ok(Self {
            backend: Backend::S3(
                S3RemoteCache::new(config)?.with_instance_role(provider, expires_at),
            ),
        })
    }

    /// Connect to the service, authenticate, and negotiate protocol capabilities.
    ///
    /// This performs no cache reads or writes. It is intended for diagnostics
    /// that need to distinguish a valid client configuration from a reachable,
    /// compatible remote cache.
    pub async fn check_connection(&self) -> Result<()> {
        match &self.backend {
            Backend::Http(client) => client.check_connection().await,
            Backend::S3(store) => store.check_connection().await,
            Backend::Oci(store) => store.check_connection().await,
        }
    }

    /// The newest action descriptor schema the service accepts, per action kind.
    ///
    /// Taken from the service's capability advertisement. An empty map means
    /// the service advertises no schemas, as an object store never does, which
    /// says nothing about what it accepts.
    pub async fn action_schemas(&self) -> Result<BTreeMap<String, u8>> {
        match &self.backend {
            Backend::Http(client) => client.action_schemas().await,
            Backend::S3(_) | Backend::Oci(_) => Ok(BTreeMap::new()),
        }
    }

    /// Whether to publish a `kind` action described with schema `schema`.
    ///
    /// `false` when the service advertises an older schema for `kind`, which it
    /// would reject. The first refusal for a kind in a session is logged.
    ///
    /// An error is the upload not being sent, because asking the service is
    /// what showed it to be unreachable.
    pub(crate) async fn accepts_action_schema(&self, kind: &str, schema: u8) -> Result<bool> {
        match &self.backend {
            Backend::Http(client) => client.accepts_action_schema(kind, schema).await,
            // An object store stores whatever it is given.
            Backend::S3(_) | Backend::Oci(_) => Ok(true),
        }
    }

    /// Download verified CAS objects using the server's negotiated blob-pack extension.
    ///
    /// `None` means the service does not support blob packs. Objects omitted by a
    /// supported server are absent from `blobs`, so callers can retry them through
    /// the ordinary single-blob endpoint.
    pub async fn get_blob_pack(
        &self,
        digests: &[CacheDigest],
        staging_dir: &Path,
    ) -> Result<Option<RemoteBlobPack>> {
        match &self.backend {
            Backend::Http(client) => client.get_blob_pack(digests, staging_dir).await,
            Backend::S3(store) => store.get_blob_pack(digests, staging_dir).await,
            Backend::Oci(store) => store.get_blob_pack(digests, staging_dir).await,
        }
    }

    pub(crate) async fn get_blob_pack_with_limit(
        &self,
        digests: &[CacheDigest],
        staging_dir: &Path,
        max_bytes: u64,
    ) -> Result<Option<RemoteBlobPack>> {
        match &self.backend {
            Backend::Http(client) => {
                client
                    .get_blob_pack_with_limit(digests, staging_dir, max_bytes)
                    .await
            }
            Backend::S3(store) => {
                store
                    .get_blob_pack_with_limit(digests, staging_dir, max_bytes)
                    .await
            }
            Backend::Oci(store) => {
                store
                    .get_blob_pack_with_limit(digests, staging_dir, max_bytes)
                    .await
            }
        }
    }

    /// How many blobs, and how many payload bytes, one downloaded pack may carry.
    pub(crate) async fn blob_pack_limits(&self) -> Result<Option<BlobPackLimits>> {
        match &self.backend {
            Backend::Http(client) => client.blob_pack_limits().await,
            Backend::S3(_) | Backend::Oci(_) => Ok(None),
        }
    }

    /// Fetch and validate an action-result record, returning `None` on a miss.
    pub async fn get_action_result(
        &self,
        action: &CacheDigest,
    ) -> Result<Option<RemoteActionResult>> {
        match &self.backend {
            Backend::Http(client) => client.get_action_result(action).await,
            Backend::S3(store) => store.get_action_result(action).await,
            Backend::Oci(store) => store.get_action_result(action).await,
        }
    }

    /// How many actions one batched lookup may ask about.
    ///
    /// `None` means the service does not answer batched lookups.
    pub(crate) async fn action_batch_limit(&self) -> Result<Option<usize>> {
        match &self.backend {
            Backend::Http(client) => client.action_batch_limit().await,
            Backend::S3(store) => store.action_batch_limit().await,
            Backend::Oci(store) => store.action_batch_limit().await,
        }
    }

    /// Look up several action results in one request.
    ///
    /// `None` means the service does not answer batched lookups, leaving the
    /// caller to ask for each action individually. The response carries only the
    /// results the service holds, in no particular order, so each record is bound
    /// to its request by the action digest it names rather than by position.
    pub async fn get_action_results(
        &self,
        actions: &[CacheDigest],
    ) -> Result<Option<Vec<RemoteActionResult>>> {
        match &self.backend {
            Backend::Http(client) => client.get_action_results(actions).await,
            Backend::S3(store) => store.get_action_results(actions).await,
            Backend::Oci(store) => store.get_action_results(actions).await,
        }
    }

    /// Canonically serialize and store an action-result record.
    pub async fn put_action_result(&self, result: &RemoteActionResult) -> Result<()> {
        match &self.backend {
            Backend::Http(client) => client.put_action_result(result).await,
            Backend::S3(store) => store.put_action_result(result).await,
            Backend::Oci(store) => store.put_action_result(result).await,
        }
    }

    /// Publish a result over one of `broken`, which can no longer be restored.
    ///
    /// A bucket keeps the first record written for an action unless told to
    /// overwrite it. A server is sent the result as usual and decides.
    pub(crate) async fn replace_action_result(
        &self,
        result: &RemoteActionResult,
        broken: &[RemoteActionResult],
    ) -> Result<()> {
        match &self.backend {
            Backend::Http(client) => client.put_action_result(result).await,
            Backend::S3(store) => store.replace_action_result(result, broken).await,
            Backend::Oci(store) => store.replace_action_result(result, broken).await,
        }
    }

    /// Atomically join or claim a server-wide compilation promise.
    ///
    /// `None` means this backend does not support ephemeral coordination.
    pub async fn join_action_promise(
        &self,
        invocation: &CacheDigest,
        adapter: &str,
    ) -> Result<Option<ActionPromiseState>> {
        match &self.backend {
            Backend::Http(client) => client.join_action_promise(invocation, adapter).await,
            Backend::S3(_) | Backend::Oci(_) => Ok(None),
        }
    }

    /// Complete a claimed promise after its action result has been published.
    ///
    /// `false` means this backend does not support ephemeral coordination.
    pub async fn complete_action_promise(
        &self,
        invocation: &CacheDigest,
        completion: &ActionPromiseCompletion,
    ) -> Result<bool> {
        match &self.backend {
            Backend::Http(client) => client.complete_action_promise(invocation, completion).await,
            Backend::S3(_) | Backend::Oci(_) => Ok(false),
        }
    }

    /// Fetch a task action manifest and the entity tag needed to update it.
    pub async fn get_action_manifest(
        &self,
        key: &CacheDigest,
    ) -> Result<Option<RemoteActionManifest>> {
        match &self.backend {
            Backend::Http(client) => client.get_action_manifest(key).await,
            Backend::S3(store) => store.get_action_manifest(key).await,
            Backend::Oci(store) => store.get_action_manifest(key).await,
        }
    }

    /// Store a task action manifest, optionally requiring an entity-tag match.
    pub async fn put_action_manifest(
        &self,
        key: &CacheDigest,
        bytes: &[u8],
        expected_etag: Option<&str>,
    ) -> Result<ManifestPutOutcome> {
        match &self.backend {
            Backend::Http(client) => client.put_action_manifest(key, bytes, expected_etag).await,
            Backend::S3(store) => store.put_action_manifest(key, bytes, expected_etag).await,
            Backend::Oci(store) => store.put_action_manifest(key, bytes, expected_etag).await,
        }
    }

    /// Whether a manifest update is guarded by the entity tag it was read with.
    ///
    /// When it is not, another writer can replace the manifest between a read
    /// and the write that follows it, so a caller should read as close to its
    /// write as it can.
    pub fn manifest_writes_are_conditional(&self) -> bool {
        match &self.backend {
            Backend::Http(_) => true,
            Backend::S3(store) => store.manifest_writes_are_conditional(),
            Backend::Oci(store) => store.manifest_writes_are_conditional(),
        }
    }

    /// Store a task action manifest without a precondition.
    ///
    /// Only for a store whose manifest writes are not conditional, or one that
    /// answered [`ManifestPutOutcome::ConditionsUnsupported`]. `manifest`
    /// produces the bytes for each attempt, including retries, so it should
    /// re-read and merge the current manifest each time it is called.
    pub async fn put_action_manifest_unconditionally<F, Fut>(
        &self,
        key: &CacheDigest,
        manifest: F,
    ) -> Result<()>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<u8>>>,
    {
        match &self.backend {
            Backend::Http(_) => {
                bail!("the HTTP remote cache does not take unconditional manifest writes")
            }
            Backend::S3(store) => {
                store
                    .put_action_manifest_unconditionally(key, manifest)
                    .await
            }
            Backend::Oci(store) => {
                store
                    .put_action_manifest_unconditionally(key, manifest)
                    .await
            }
        }
    }

    /// Download a small blob into memory and verify its digest.
    pub async fn get_blob(
        &self,
        digest: &CacheDigest,
        media_type: &'static str,
    ) -> Result<Vec<u8>> {
        match &self.backend {
            Backend::Http(client) => client.get_blob(digest, media_type).await,
            Backend::S3(store) => store.get_blob(digest, media_type).await,
            Backend::Oci(store) => store.get_blob(digest, media_type).await,
        }
    }

    /// Download a blob to a temporary file and verify its digest.
    pub async fn get_blob_file(
        &self,
        digest: &CacheDigest,
        staging_dir: &Path,
    ) -> Result<tempfile::NamedTempFile> {
        match &self.backend {
            Backend::Http(client) => client.get_blob_file(digest, staging_dir).await,
            Backend::S3(store) => store.get_blob_file(digest, staging_dir).await,
            Backend::Oci(store) => store.get_blob_file(digest, staging_dir).await,
        }
    }

    /// How many blobs, and how many payload bytes, one uploaded pack may carry.
    ///
    /// `None` means the service does not accept packed uploads.
    pub(crate) async fn blob_pack_upload_limits(&self) -> Result<Option<BlobPackLimits>> {
        match &self.backend {
            Backend::Http(client) => client.blob_pack_upload_limits().await,
            Backend::S3(store) => store.blob_pack_upload_limits().await,
            Backend::Oci(store) => store.blob_pack_upload_limits().await,
        }
    }

    /// Upload several content-addressed blobs in one framed request.
    ///
    /// `None` means the service does not accept packed uploads, leaving the
    /// caller to send each blob on its own. A rejected pack is reported as an
    /// error and publishes nothing the caller may rely on: a server verifies
    /// each frame as it arrives, so an accepted prefix may exist, but every blob
    /// is content-addressed and storing one twice is not an error.
    pub async fn put_blob_pack(&self, uploads: &[BlobUpload]) -> Result<Option<BlobPackReceipt>> {
        match &self.backend {
            Backend::Http(client) => client.put_blob_pack(uploads).await,
            Backend::S3(store) => store.put_blob_pack(uploads).await,
            Backend::Oci(store) => store.put_blob_pack(uploads).await,
        }
    }

    /// Verify and upload a content-addressed blob.
    pub async fn put_blob(&self, upload: &BlobUpload) -> Result<()> {
        match &self.backend {
            Backend::Http(client) => client.put_blob(upload).await,
            Backend::S3(store) => store.put_blob(upload).await,
            Backend::Oci(store) => store.put_blob(upload).await,
        }
    }
}

/// Buffer a JSON response body, refusing to grow past [`MAX_REMOTE_JSON_BYTES`].
///
/// A declared `Content-Length` is rejected up front so an oversized body costs
/// nothing to refuse; the streaming check then covers servers that understate or
/// omit it.
async fn read_bounded_json(response: reqwest::Response, what: &str) -> Result<Vec<u8>> {
    read_json_within(response, what, MAX_REMOTE_JSON_BYTES).await
}

async fn read_json_within(response: reqwest::Response, what: &str, limit: u64) -> Result<Vec<u8>> {
    read_json_idle(response, what, limit, Duration::MAX).await
}

/// [`read_json_within`] that also fails once the body sends nothing for `idle`,
/// for a response from a client without a read timeout.
async fn read_json_idle(
    response: reqwest::Response,
    what: &str,
    limit: u64,
    idle: Duration,
) -> Result<Vec<u8>> {
    if let Some(length) = response.content_length()
        && length > limit
    {
        bail!("remote cache {what} declared {length} bytes, over the {limit} byte limit");
    }
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = tokio::time::timeout(idle, response.chunk())
        .await
        .map_err(|_| {
            jdx_err::Report::new(TransientRequest::Other("the response stopped arriving"))
                .wrap_err(format!("remote cache {what} sent nothing for {idle:?}"))
        })??
    {
        if bytes.len() as u64 + chunk.len() as u64 > limit {
            bail!("remote cache {what} exceeded the {limit} byte limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
/// Read the entity tag that a later conditional update has to send back.
///
/// The tag is carried through opaquely, and nothing may infer content from it.
/// RFC 9110 section 8.8.3.3 requires an intermediary that re-encodes a response
/// to vary the strong tag along with it, and proxies do: Caddy appends the
/// content coding, so a manifest served through compression arrives tagged
/// `"<hash>-zstd"`. What the body actually is gets established by the caller
/// comparing it against canonical JSON, not by the shape of this header.
fn parse_strong_etag(value: Option<&HeaderValue>) -> Result<String> {
    let value = value
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| err!("remote action manifest response is missing an ETag"))?;
    if value.starts_with("W/") {
        // If-Match rejects a weak validator, so an update could not tell that it
        // was overwriting a manifest someone else had published.
        bail!("remote action manifest response has a weak ETag");
    }
    let etag = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .filter(|value| is_entity_tag(value))
        .ok_or_else(|| err!("remote action manifest response has an invalid ETag"))?;
    Ok(etag.to_owned())
}

fn quoted_etag(etag: &str) -> Result<HeaderValue> {
    if !is_entity_tag(etag) {
        bail!("invalid remote action manifest ETag");
    }
    Ok(HeaderValue::from_str(&format!("\"{etag}\""))?)
}

/// Whether this is the opaque body of a strong entity tag (RFC 9110 `etagc`).
///
/// `HeaderValue::to_str` has already ruled out anything but visible ASCII, so
/// the double quote that would end the tag early is all that is left to reject.
fn is_entity_tag(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ETAG_BYTES
        && value.bytes().all(|byte| matches!(byte, 0x21 | 0x23..=0x7e))
}
fn retry_delays(retries: i64) -> impl Iterator<Item = Duration> {
    [200u64, 1_000, 4_000, 15_000]
        .into_iter()
        .chain(std::iter::repeat(15_000))
        .map(Duration::from_millis)
        .map(|duration| {
            let factor = 0.5 + rand::random::<f64>() * 0.5;
            Duration::from_secs_f64(duration.as_secs_f64() * factor)
        })
        .take(retries.max(0) as usize)
}

/// hyper-util exposes DNS failures in the error chain as a `dns error` source,
/// but reqwest intentionally erases the concrete connector type. Match that
/// stable connector error label rather than platform-specific resolver text.
fn is_dns_error(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(source) = current {
        if source.to_string() == "dns error" {
            return true;
        }
        current = source.source();
    }
    false
}

/// A failure a backend has identified as worth retrying.
///
/// [`is_transient`] recognizes the statuses that are transient for any HTTP
/// service. A backend that knows one of its own -- S3 answers `409` while a
/// concurrent conditional write to the same key is in flight, and asks that it
/// be retried -- attaches this instead of teaching that function about it.
#[derive(Debug)]
pub(crate) enum TransientRequest {
    Other(&'static str),
    /// A concurrent conditional write to the same key, which says another
    /// writer got there first, not that the remote is unhealthy.
    Conflict,
    S3 {
        throttled: bool,
        retry_after: Option<Duration>,
    },
    /// A registry asked to be retried. `throttled` is HTTP 429.
    Registry {
        throttled: bool,
        retry_after: Option<Duration>,
    },
}

/// The remote cache does not hold a blob it was asked for.
///
/// Expected once a bucket or server has expired a blob that a result still
/// names, which costs that result and nothing else.
#[derive(Debug)]
pub(crate) struct RemoteBlobAbsent;

impl std::fmt::Display for RemoteBlobAbsent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the remote cache does not hold this blob")
    }
}

/// Whether a remote request failed because the server rate limited it.
///
/// S3 throttling is reported as HTTP 429 or HTTP 503 with the `SlowDown` code.
pub fn is_remote_throttled(error: &jdx_err::Report) -> bool {
    matches!(
        error.downcast_ref::<TransientRequest>(),
        Some(
            TransientRequest::S3 {
                throttled: true,
                ..
            } | TransientRequest::Registry {
                throttled: true,
                ..
            },
        )
    ) || error.chain().any(|source| {
        matches!(
            source.downcast_ref::<TransientRequest>(),
            Some(
                TransientRequest::S3 {
                    throttled: true,
                    ..
                } | TransientRequest::Registry {
                    throttled: true,
                    ..
                }
            )
        ) || source
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
            == Some(reqwest::StatusCode::TOO_MANY_REQUESTS)
    })
}

/// Whether an OCI registry answered 429. Only registries pause every request
/// on it; S3 keeps its per-request retry accounting.
/// Whether the error came from an OCI registry, not S3 or the cache server.
pub(crate) fn is_registry_error(error: &jdx_err::Report) -> bool {
    error.chain().any(|source| {
        matches!(
            source.downcast_ref::<TransientRequest>(),
            Some(TransientRequest::Registry { .. })
        )
    })
}

pub(crate) fn is_registry_throttled(error: &jdx_err::Report) -> bool {
    error.chain().any(|source| {
        matches!(
            source.downcast_ref::<TransientRequest>(),
            Some(TransientRequest::Registry {
                throttled: true,
                ..
            })
        )
    })
}

impl std::fmt::Display for TransientRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Other(message) => message,
            Self::Conflict => "conditional request conflict",
            Self::S3 { .. } | Self::Registry { .. } => "the store asked to be retried",
        })
    }
}

impl std::error::Error for TransientRequest {}

/// How long the remote asked to be left alone before a failed request is
/// tried again, from a `Retry-After` header on a throttled or unavailable S3
/// response.
pub(crate) fn requested_retry_wait(error: &jdx_err::Report) -> Option<Duration> {
    match error.downcast_ref::<TransientRequest>() {
        Some(
            TransientRequest::S3 {
                retry_after: Some(retry_after),
                ..
            }
            | TransientRequest::Registry {
                retry_after: Some(retry_after),
                ..
            },
        ) => Some(*retry_after),
        _ => None,
    }
}

/// Whether a remote write failed because a concurrent conditional write to the
/// same key won the race. It is retried like any transient failure, but says
/// nothing about the remote's health.
pub(crate) fn is_write_conflict(error: &jdx_err::Report) -> bool {
    error
        .chain()
        .any(|source| matches!(source.downcast_ref(), Some(TransientRequest::Conflict)))
}

pub(crate) fn is_transient(error: &jdx_err::Report) -> bool {
    // The connection failure underneath is transient, but the remote has been
    // found unreachable, and another attempt would only be refused.
    if is_remote_unreachable(error) {
        return false;
    }
    // An unavailable hostname is a deterministic configuration error. reqwest
    // categorizes it as a connect error, but retrying only delays the diagnosis.
    if is_dns_error(error.as_ref()) {
        return false;
    }
    error.chain().any(|source| {
        if source.downcast_ref::<TransientRequest>().is_some() {
            return true;
        }
        let Some(error) = source.downcast_ref::<reqwest::Error>() else {
            return false;
        };
        if error.is_timeout() || error.is_connect() || error.is_body() {
            return true;
        }
        error.status().is_some_and(|status| {
            let status = status.as_u16();
            status == 408 || status == 429 || (500..600).contains(&status)
        })
    })
}

/// Most retries one request spends on 429s once its ordinary retries are used.
const MAX_THROTTLED_RETRIES: u32 = 100;
/// The longest one throttled retry of a request without a stall budget sleeps,
/// and the most such a request sleeps in all. A request that is not extended
/// for throttling gives up instead when asked to wait longer than the first,
/// and an extended one when asked to wait past its lookup deadline.
const MAX_UNBUDGETED_THROTTLE_WAIT: Duration = Duration::from_secs(30);
const MAX_UNBUDGETED_THROTTLE_TOTAL: Duration = Duration::from_secs(300);

/// `url` as an error may show it. A registry can put a signature or a session
/// token in the query of the upload address it hands out.
pub(crate) fn without_query(url: &Url) -> Url {
    let mut url = url.clone();
    // These fail only for a URL that cannot hold credentials.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url
}

/// `error` without the query of the URL it names, for the same reason.
pub(crate) fn without_error_query(mut error: reqwest::Error) -> reqwest::Error {
    if let Some(url) = error.url_mut() {
        url.set_query(None);
    }
    error
}

async fn retry_async<F, Fut, T>(verb: &str, url: &Url, retries: i64, operation: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    retry_async_within(None, verb, url, retries, operation).await
}

/// [`retry_async`], charging any wait the remote asks for before a retry
/// (`Retry-After`) against `budget`.
///
/// The wait is charged only when a retry follows, since only then is it slept
/// out. A store that asks for longer than the budget has left thereby spends
/// it at once, and the operation is abandoned instead of holding the build
/// open for the wait. A conflicting conditional write is not charged.
async fn retry_async_within<F, Fut, T>(
    budget: Option<&stall::StallBudget>,
    verb: &str,
    url: &Url,
    retries: i64,
    operation: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    retry_with(budget, budget.is_some(), verb, url, retries, operation).await
}

/// [`retry_async`] for a request that shares a registry's throttle pause but
/// not its upload budget: a 429 does not use up its ordinary retries.
async fn retry_async_throttled<F, Fut, T>(
    verb: &str,
    url: &Url,
    retries: i64,
    operation: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    retry_with(None, true, verb, url, retries, operation).await
}

async fn retry_with<F, Fut, T>(
    budget: Option<&stall::StallBudget>,
    extend_throttled: bool,
    verb: &str,
    url: &Url,
    retries: i64,
    mut operation: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut delays = retry_delays(retries);
    let mut attempt = 1;
    let mut failed_attempt = None;
    let mut throttled_retries = 0u32;
    let mut throttled_wait = Duration::ZERO;
    loop {
        let started_at = Instant::now();
        match operation().await {
            Ok(value) => return Ok(value),
            Err(error) if is_transient(&error) => {
                // A throttling registry is busy, not failing: its pauses are
                // bounded by the stall budget's throttle allowance, so they do
                // not use up the retries meant for ordinary failures.
                let throttled = extend_throttled && is_registry_throttled(&error);
                throttled_retries += u32::from(throttled);
                let delay = if throttled {
                    if throttled_retries > MAX_THROTTLED_RETRIES {
                        return Err(error);
                    }
                    Duration::from_millis(200)
                } else {
                    let Some(delay) = delays.next() else {
                        return Err(error);
                    };
                    delay
                };
                let requested = requested_retry_wait(&error);
                // A read has no budget to charge, and the store may ask for any
                // time at all. Not retrying costs a local build, while a lookup
                // that waited past its deadline would fail anyway.
                let longest = if extend_throttled {
                    stall::LOOKUP_DEADLINE
                        .try_with(stall::LookupDeadline::remaining)
                        .unwrap_or(MAX_UNBUDGETED_THROTTLE_TOTAL)
                } else {
                    MAX_UNBUDGETED_THROTTLE_WAIT
                };
                if budget.is_none()
                    && let Some(wait) = requested
                    && wait > longest
                {
                    warn!(
                        "HTTP {verb} {} attempt {attempt} failed: {error}; not retrying, because the remote asked for a {wait:?} wait",
                        without_query(url)
                    );
                    return Err(error);
                }
                if let (Some(budget), Some(wait)) = (budget, requested)
                    && !is_write_conflict(&error)
                    && !is_registry_throttled(&error)
                {
                    budget.charge(wait);
                    budget.check()?;
                }
                let delay = match requested {
                    Some(retry_after) => delay.max(retry_after),
                    None => delay,
                };
                // A request with no upload budget to abandon (a read) bounds its
                // own throttle waits: one wait is capped, and so is their total.
                let unbounded = budget.is_none_or(stall::StallBudget::is_unlimited);
                let delay = if extend_throttled && unbounded && is_registry_error(&error) {
                    let delay = delay.min(MAX_UNBUDGETED_THROTTLE_WAIT);
                    throttled_wait += delay;
                    if throttled_wait > MAX_UNBUDGETED_THROTTLE_TOTAL {
                        return Err(error);
                    }
                    delay
                } else {
                    delay
                };
                warn!(
                    "HTTP {verb} {} attempt {attempt} failed after {:?} (transient): {error}; retrying in {delay:?}",
                    without_query(url),
                    started_at.elapsed()
                );
                // Sliced, so a session whose uploads were abandoned meanwhile
                // does not sleep out a long `Retry-After`.
                let wake = Instant::now() + delay;
                loop {
                    let left = wake.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    let slice = left.min(Duration::from_secs(1));
                    tokio::time::sleep(slice).await;
                    if throttled {
                        // Waiting on a registry is not time it cost an attempt.
                        stall::note_paused(slice);
                    }
                    if let Some(budget) = budget {
                        budget.check()?;
                    }
                    // A lookup's deadline ends the sleep too, not only the
                    // wait on a shared pause.
                    stall::LOOKUP_DEADLINE
                        .try_with(stall::LookupDeadline::check)
                        .unwrap_or(Ok(()))?;
                }
                attempt += 1;
                failed_attempt = Some(error);
            }
            // The remote became unreachable while this operation waited to
            // retry, so the retry was refused unsent. The operation itself was
            // sent and failed, and has to reach its caller as that rather than
            // as one that was skipped.
            Err(error) if was_skipped_as_unreachable(&error) => {
                return Err(match failed_attempt {
                    Some(earlier) => reachability::RemoteUnreachable::after_failed_attempt(earlier),
                    None => error,
                });
            }
            Err(error) => return Err(error),
        }
    }
}
