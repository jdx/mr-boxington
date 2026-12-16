use crate::CacheDigest;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

/// Aggregate cache activity for one task session.
///
/// The agent produces these; nothing outside this crate has cause to build one.
/// Saying so keeps a new counter from being a breaking change, which is what
/// this type exists to accumulate -- reach for [`AgentStats::default`] and
/// assign the fields a test needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgentStats {
    /// Cumulative exclusive wrapper durations, including an unattributed remainder.
    pub wrapper_phases_ns: BTreeMap<String, u64>,
    /// End-to-end lifetime of the task-scoped cache session.
    pub session_duration_ns: u64,
    /// Compilations that looked up an action result: each hit, miss, and
    /// verification, counted when that outcome is recorded rather than per
    /// read, so the three always add up to this.
    pub lookups: u64,
    /// Compilations no action-result lookup was possible for, because no usable
    /// action key was available.
    ///
    /// Counted separately from a miss, which is a lookup that found nothing.
    /// Both compile, but only a miss says a lookup happened.
    pub unconsulted: u64,
    /// Number of lookups that found a valid local action result.
    pub hits: u64,
    /// The hits whose result this session did not have to ask the remote
    /// cache for.
    pub local_hits: HitSourceStats,
    /// The hits that were the first use of a result this session fetched from
    /// the remote cache, on demand or ahead of time. With
    /// [`Self::local_hits`] these add up to [`Self::hits`].
    pub remote_hits: HitSourceStats,
    /// Compilations that kept private incremental state, so their results were
    /// not stored.
    ///
    /// Counted beside the lookup outcome rather than instead of it: these
    /// compilations both consulted the cache, or did not, and withheld their
    /// result, and a summary that reports only one of those is wrong about the
    /// other.
    pub incremental_compilations: u64,
    /// Compilations that started from incremental state fetched with an
    /// earlier cached result.
    pub shared_state_restored_compilations: u64,
    /// Compilations that started from incremental state this checkout kept
    /// from an earlier build, as on a persistent CI volume or a developer's
    /// machine.
    pub private_state_existing_compilations: u64,
    /// Compilations that kept incremental state but had none to start from.
    pub private_state_cold_compilations: u64,
    /// Packed incremental state read from the local store or downloaded.
    pub shared_state_fetched_bytes: u64,
    /// Cumulative time spent fetching packed incremental state.
    pub shared_state_fetch_duration_ns: u64,
    /// Incremental state files unpacked into units, before compression.
    pub shared_state_unpacked_bytes: u64,
    /// Cumulative time spent unpacking incremental state.
    pub shared_state_unpack_duration_ns: u64,
    /// Units whose incremental state was packed and stored with their result.
    pub shared_state_packed_units: u64,
    /// Packed incremental state stored with results, after compression.
    pub shared_state_packed_bytes: u64,
    /// Cumulative time spent packing incremental state.
    pub shared_state_pack_duration_ns: u64,
    /// Number of newly stored content-addressed objects.
    pub stores: u64,
    /// Total size of newly stored objects.
    pub stored_bytes: u64,
    /// Number of cache hits compiled again for qualification.
    pub verifications: u64,
    /// Number of qualification builds that diverged from the cached result.
    pub divergences: u64,
    /// CAS payload bytes downloaded from the remote cache.
    pub downloaded_bytes: u64,
    /// CAS payload bytes uploaded to the remote cache.
    pub uploaded_bytes: u64,
    /// Objects published to the remote cache after the build asked for them.
    ///
    /// A store request returns once the object is in the local CAS, so the
    /// upload it implies happens off the build's critical path. This counts the
    /// blobs and action results that publication actually completed for.
    pub background_uploads: u64,
    /// Queued uploads that did not publish, having been reported and recovered
    /// from.
    pub background_upload_failures: u64,
    /// Framed requests that published several blobs at once.
    pub remote_blob_pack_uploads: u64,
    /// Blobs published through those framed requests.
    pub remote_blob_pack_upload_blobs: u64,
    /// Time the session spent waiting for queued uploads once the build ended.
    pub upload_drain_duration_ns: u64,
    /// Complete actions staged before an adapter requested them.
    pub prefetched_actions: u64,
    /// Predictions carried by the task manifest this session loaded.
    ///
    /// Zero means no earlier build left a manifest behind -- a genuinely cold
    /// start. A manifest is shared by every command a workspace runs, so how
    /// many it holds says little about why this build matched none of them;
    /// [`Self::compiler_changes`] says when a compiler change is why.
    pub predictions_loaded: u64,
    /// Compilations that were not cacheable, counted by reason.
    pub bypasses: BTreeMap<String, u64>,
    /// Estimated compiler time avoided by restored action hits.
    pub avoided_compiler_duration_ns: u64,
    /// Real compiler work performed in this session, grouped by outcome.
    pub compiler: BTreeMap<String, CompilerStats>,
    /// Compilations that found no prediction although earlier builds had
    /// recorded their kind -- only ever with other compilers.
    ///
    /// Keyed by the compiler those builds most recently used and the one this
    /// build uses. A prediction is found by an invocation digest that includes
    /// the compiler, so a toolchain change leaves every one of them unusable.
    /// A kind no earlier build recorded is not counted: a new command's first
    /// run matches nothing either, and nothing about the compiler changed.
    pub compiler_changes: BTreeMap<(String, String), u64>,
    /// Observed outcomes keyed by crate name and Cargo unit fingerprint.
    pub unit_outcomes: BTreeMap<String, BTreeSet<String>>,
    /// Cumulative real compiler time by crate name.
    pub slow_compilations: BTreeMap<String, u64>,
    /// Remote cache operations that failed and were degraded to a local result.
    ///
    /// A remote cache that cannot be reached, or that answers in a way this
    /// client refuses, costs hit rate rather than correctness, so every one of
    /// these is recovered from rather than raised. Counting them is what keeps a
    /// remote that is failing every request from reading as one that merely had
    /// nothing to offer.
    pub remote_failures: u64,
    /// Remote cache lookups and uploads not attempted because the remote was
    /// unreachable.
    ///
    /// Once a few connections in a row fail, the session stops asking until
    /// the remote answers again. What it left out in the meantime is counted
    /// here rather than in `remote_failures`, which counts requests that were
    /// tried.
    pub remote_skipped: u64,
    /// Blobs that results named and the remote cache no longer held, which a
    /// bucket or server that expires objects leaves behind.
    pub remote_absent_blobs: u64,
    /// Number of task manifest requests made to the remote cache.
    pub remote_manifest_lookups: u64,
    /// Cumulative time spent requesting remote task manifests.
    pub remote_manifest_lookup_duration_ns: u64,
    /// Number of action-result requests made to the remote cache.
    pub remote_action_lookups: u64,
    /// Cumulative time spent requesting remote action results.
    pub remote_action_lookup_duration_ns: u64,
    /// Number of blob requests made to the remote cache.
    pub remote_blob_requests: u64,
    /// Number of packed blob requests made to the remote cache.
    pub remote_blob_pack_requests: u64,
    /// Number of verified blobs received through packed responses.
    pub remote_blob_pack_blobs: u64,
    /// Cumulative time spent downloading and verifying remote blobs.
    pub remote_blob_transfer_duration_ns: u64,
    /// Cumulative time spent ingesting downloaded blobs into the local CAS.
    pub local_cas_write_duration_ns: u64,
    /// Number of speculative prefetch runs started for task manifests.
    pub prefetch_runs: u64,
    /// Wall time during which at least one speculative task-manifest prefetch
    /// run was active, including a run still active when the stats were read.
    /// Overlapping runs are counted once.
    pub prefetch_duration_ns: u64,
    /// Cumulative time spent staging or materializing and validating cached outputs.
    pub materialization_duration_ns: u64,
    /// Number of compiler output files restored from action hits.
    pub restored_output_files: u64,
    /// Declared size of compiler output files restored from action hits.
    pub restored_output_bytes: u64,
    /// Number of restored output files materialized with filesystem reflinks.
    pub reflinked_output_files: u64,
    /// Declared size of outputs materialized with filesystem reflinks.
    pub reflinked_output_bytes: u64,
    /// Restored output files that share an inode with their CAS blob.
    pub hardlinked_output_files: u64,
    /// Declared size of restored outputs that share an inode with their blob.
    pub hardlinked_output_bytes: u64,
    /// Number of restored output files materialized by copying their bytes.
    pub copied_output_files: u64,
    /// Declared size of outputs materialized by copying their bytes.
    pub copied_output_bytes: u64,
    /// Number of output files kept in place, already holding the cached bytes.
    pub reused_output_files: u64,
    /// Declared size of outputs kept in place.
    pub reused_output_bytes: u64,
}

/// Count and cumulative wall time for one compiler-invocation outcome.
///
/// Non-exhaustive for the same reason as [`AgentStats`], which holds these:
/// leaving the outer bag open does not help if describing an outcome in more
/// detail still breaks the type inside it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CompilerStats {
    /// Number of compiler invocations observed.
    pub invocations: u64,
    /// Cumulative wall time spent in those invocations.
    pub duration_ns: u64,
}

impl CompilerStats {
    /// The counts observed for one outcome.
    pub fn new(invocations: u64, duration_ns: u64) -> Self {
        Self {
            invocations,
            duration_ns,
        }
    }
}

/// The hits served from one source, and the compiler time they avoided.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct HitSourceStats {
    /// Number of hits.
    pub hits: u64,
    /// Compiler wall time recorded when these actions were produced.
    pub avoided_compiler_duration_ns: u64,
    /// Compiler CPU time recorded when these actions were produced.
    pub avoided_compiler_cpu_ns: u64,
    /// Hits whose action carried a CPU time. The rest add nothing to
    /// [`Self::avoided_compiler_cpu_ns`].
    pub cpu_timed_hits: u64,
}

impl HitSourceStats {
    /// Count one hit and the compiler time its restore says it avoided.
    pub(crate) fn add_hit(&mut self, restore: &crate::RestoreStats) {
        self.hits = self.hits.saturating_add(1);
        self.avoided_compiler_duration_ns = self
            .avoided_compiler_duration_ns
            .saturating_add(restore.avoided_compiler_duration_ns);
        self.avoided_compiler_cpu_ns = self
            .avoided_compiler_cpu_ns
            .saturating_add(restore.avoided_compiler_cpu_ns);
        if restore.avoided_compiler_cpu_ns > 0 {
            self.cpu_timed_hits = self.cpu_timed_hits.saturating_add(1);
        }
    }
}

/// Tracks, per action, whether the next hit is the first use of a download.
///
/// A prefetch can finish after a hit has already used the action, which must
/// then never be marked as unused again. Callers hold the action's
/// publication lock, so a result and its mark change together.
#[derive(Debug, Default)]
pub(crate) struct FirstUses(Mutex<BTreeMap<CacheDigest, bool>>);

impl FirstUses {
    /// A prefetch published this result.
    pub(crate) fn published(&self, action: &CacheDigest) {
        self.0.lock().unwrap().entry(action.clone()).or_insert(true);
    }

    /// This session compiled the result itself.
    pub(crate) fn produced(&self, action: &CacheDigest) {
        self.0.lock().unwrap().insert(action.clone(), false);
    }

    /// Records a hit, and says whether it was a remote one: it either fetched
    /// the result itself or is the first to use a prefetched one.
    pub(crate) fn hit(&self, action: &CacheDigest, fetched: bool) -> bool {
        let unused = self.0.lock().unwrap().insert(action.clone(), false) == Some(true);
        fetched || unused
    }
}
