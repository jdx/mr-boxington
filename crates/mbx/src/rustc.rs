use crate::materialize::{
    CachedCompilation, CachedOutput, Materialization, StagedOutputs, apply_file_mode,
    denormalize_output_json, denormalize_output_text, executable_mode_matches, exit_code,
    file_mode, find_blobs, normalize_output_text, persist_outputs, read_canonical_blob,
    read_verified_blob, record_action_hit_with_metadata, record_verification, replay_bytes,
    resolve_executable, stage_verified_cached_output, staging_directory, validate_file_mode,
};
use crate::{incremental, session, util::workspace_root};
use jdx_err::{Context, Result, bail};
use mbx_cache_core::{
    ActionDiagnostic, ActionPrediction, AgentRequest, AgentResponse, COMPILATION_RECORDED,
    COMPILATION_UNCONSULTED, CacheDigest, CacheDirectory, CacheFileNode, CompilationRecord,
    CompileMetadata, FileDigestScope, FileIdentity, FileSnapshot, IncrementalState, PinnedFile,
    RecordedFileDigest, RemoteActionResult, RestoreStats, RustcMetadata, SharedStateMetrics,
    canonical_json,
};
use mbx_cache_rustc::{
    ActionContext, ActionInput, BypassReason, CompilerIdentity, DiscoveredInputs, LinkerIdentity,
    ParseOptions, PathMapping, RustcAction, RustcDepInfo, RustcInputPrediction, RustcInvocation,
    RustcOutputs, normalize_input_path, normalize_mapped_path, redact_environment,
    restore_environment,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Instant, SystemTime};

#[derive(Clone, Debug, Default)]
struct CompileTiming {
    crate_name: String,
    duration_ns: u64,
    /// Zero where the platform does not report it.
    cpu_ns: u64,
}

/// Consecutive misses with changed content before an external unit compiles
/// incrementally.
///
/// One changed key is an edit; a run of them is a developer working here. The
/// threshold is what separates the two, and it is small because the cost of
/// guessing wrong is one uncached compilation the unit was going to pay anyway.
const HOT_STREAK_THRESHOLD: u32 = 3;

/// A workspace unit is hot on its first edit. Churn is measured from each
/// unit's own sources, so a dependent is only dragged along when it links
/// the private artifact the hot unit produced; see [`links_private_artifact`].
const WORKSPACE_HOT_STREAK_THRESHOLD: u32 = 1;

/// Schema version of the per-checkout churn record. Version 2 fingerprints the
/// environment a unit reads along with its sources; a version 1 record cannot
/// be compared with it, so it starts the unit's streak afresh.
const CHURN_STATE_VERSION: u8 = 2;

/// Schema version of a private-artifact marker.
const PRIVATE_ARTIFACT_VERSION: u8 = 1;

/// What a churning unit gets: its own incremental state, and no publication.
#[derive(Clone, Debug, Default)]
struct LearnedPlan {
    /// Whether this unit has churned often enough to keep incremental state.
    hot: bool,
    /// Whether the unit compiles without state for a reason that looking at it
    /// again would not change: its state is past the budget, or could hide a
    /// change to a file.
    state_refused: bool,
    /// Consecutive changed-content misses, including this one.
    streak: u32,
    /// Where that state lives, once somewhere to put it has been resolved.
    directory: Option<PathBuf>,
    /// Where that state came from, for the compilation's event row.
    incremental_state: Option<IncrementalState>,
    /// Where to record what this compilation compiled, and what that was.
    record: Option<(PathBuf, CacheDigest)>,
}

impl LearnedPlan {
    /// Find somewhere to keep this checkout's state for a unit that earned it.
    fn resolved(mut self, compilation: &Compilation<'_>, unit: &CacheDigest) -> Self {
        if self.hot {
            // Check this checkout's state before engaging private compilation.
            let directory = incremental_unit_path(unit);
            if state_would_hide_a_file(compilation) {
                if let Some(directory) = &directory {
                    discard_hiding_state(directory);
                }
                self.state_refused = true;
                self.hot = false;
                self.directory = None;
                return self;
            }
            let rejected = directory
                .as_deref()
                .zip(session::incremental_budget())
                .filter(|(directory, budget)| {
                    incremental_state_exceeds_backstop(directory, Some(*budget))
                });
            if let Some((directory, budget)) = rejected {
                // Hits stop refreshing its last use, so it is collected.
                incremental::mark_rejected(directory, budget);
                self.state_refused = true;
                self.hot = false;
                self.directory = None;
            } else {
                let (path, state) =
                    incremental_directory_with_state(unit, compilation.invocation.crate_name());
                self.directory = path;
                self.incremental_state = state;
                if let Some(directory) = &self.directory {
                    incremental::clear_rejection(directory);
                }
            }
        }
        self
    }

    /// Record what this crate compiled, now that it has.
    ///
    /// Deliberately after the compiler succeeds rather than before it runs. A
    /// failed compilation leaves nothing behind to compare against, so
    /// recording its sources would make the retry that follows -- with nothing
    /// edited in between -- look like a crate that had settled, and drop it
    /// back to compiling from scratch.
    fn record_compiled(&self, dep_info: Option<String>) -> bool {
        let Some((path, sources)) = &self.record else {
            return false;
        };
        let included = dep_info.is_some();
        if let Err(error) = write_churn_state(path, sources, self.streak, dep_info, None) {
            session::report_shim_warning(&format!(
                "churn was not recorded for this crate: {error:#}"
            ));
            return false;
        }
        included
    }

    /// Whether this compilation actually carries incremental state. A hot unit
    /// with nowhere to keep it compiles and publishes like any other miss.
    fn engaged(&self) -> bool {
        self.directory.is_some()
    }
}

/// What one checkout last compiled for one unit, and how long its sources have
/// been moving.
///
/// Kept beside the incremental state it decides, in a checkout-specific cache
/// directory, rather than in the prediction manifest: a manifest is shared by
/// every worktree resolving the same lockfile, so a streak recorded there would
/// let one developer's edit loop mark a crate hot for a sibling worktree that
/// is merely building it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChurnState {
    /// Version of this record's schema.
    version: u8,
    /// [`churn_fingerprint`] of what was compiled here last time.
    sources: String,
    /// Consecutive compilations whose sources had changed.
    streak: u32,
    /// The dep-info the unit last compiled with, for a Cargo that empties the
    /// unit's output directory before recompiling it; see [`save_dep_info`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dep_info: Option<String>,
    /// The result this checkout last restored for the unit, when its state may
    /// be fetched for the unit's next edit; see [`restored_action`]. A unit
    /// that has compiled here since has state of its own and needs none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restored: Option<CacheDigest>,
}

/// An output this checkout last compiled with private incremental state.
///
/// Kept beside the churn records, keyed by the output's path, so the crates
/// that link it can tell a private artifact from a published one without
/// knowing which unit produced it. Written before the compiler runs rather
/// than after: Cargo starts a dependent as soon as this unit's metadata
/// exists, while the compiler is still running here.
#[derive(Debug, Serialize, Deserialize)]
struct PrivateArtifact {
    /// Version of this marker's schema.
    version: u8,
    /// Absolute path of the artifact, as the compiler was told to write it.
    path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    producer: Option<String>,
}

#[derive(Serialize)]
struct BuildScriptBinaryIdentity<'a> {
    digest: &'a CacheDigest,
    kind: &'static str,
    output_name: &'a str,
    version: u8,
}

/// What every step of one compilation needs to identify it.
struct Compilation<'a> {
    rustc: &'a OsStr,
    arguments: &'a [OsString],
    invocation: &'a RustcInvocation,
    working_dir: &'a Path,
    portable: &'a Portable,
    /// Identity of the linker, for an invocation whose key must describe it.
    linker: Option<LinkerIdentity>,
    /// The state generation a result carrying incremental state is keyed
    /// under, for a unit that shares its state through the cache; see
    /// [`LookupFirst::EagerPublish`].
    incremental_state: Option<String>,
    /// Memoized invocation digest so repeated callers within one compilation
    /// (incremental identity, predictions, flights) avoid re-normalizing every
    /// `--extern` and required input path from scratch.
    invocation_digest: std::cell::OnceCell<CacheDigest>,
    /// [`compiler_files`] from before the compiler ran.
    compiler_files: BTreeMap<String, Option<String>>,
    /// The action key of the last lookup that missed, for a workspace crate's
    /// flight; see [`join_flight`].
    missed: std::cell::RefCell<Option<CacheDigest>>,
}

impl Compilation<'_> {
    fn invocation_digest(&self) -> Result<CacheDigest> {
        if let Some(digest) = self.invocation_digest.get() {
            return Ok(digest.clone());
        }
        let context =
            base_action_context(self.rustc, self.working_dir, self.portable, self.invocation)?;
        self.invocation_digest_with(&context)
    }

    fn invocation_digest_with(&self, context: &ActionContext) -> Result<CacheDigest> {
        if let Some(digest) = self.invocation_digest.get() {
            return Ok(digest.clone());
        }
        let digest = self.invocation.invocation_digest(context)?;
        let _ = self.invocation_digest.set(digest.clone());
        Ok(digest)
    }
}

/// Restore a compilation or run rustc and publish a validated result. Cargo's
/// build-script declarations supplement dep-info when identifying inputs;
/// unsupported or unsafe input trees let the caller fall back to uncached rustc.
pub(crate) fn compile(
    rustc: &OsStr,
    arguments: &[OsString],
    wrapper_argument: Option<&OsStr>,
) -> Result<ExitCode> {
    let exit = compile_cached(rustc, arguments, wrapper_argument)?;
    // Whether the program was just linked or restored, its debug map names
    // the objects relative to the profile directory; see `debug_map`.
    if let Err(error) = locate_debug_objects(arguments) {
        session::report_shim_warning(&format!(
            "debug info may not resolve in backtraces: {error:#}"
        ));
    }
    Ok(exit)
}

/// Point the debug map of a program linked under this shim's `-oso_prefix` at
/// this checkout's objects. Build scripts and proc macros are left as linked:
/// their bytes key other compilations, which checkouts share.
fn locate_debug_objects(arguments: &[OsString]) -> Result<()> {
    let Cow::Owned(extended) = with_oso_prefix(arguments, true) else {
        return Ok(());
    };
    let Some(prefix) = appended_oso_prefix(&extended) else {
        return Ok(());
    };
    let invocation =
        RustcInvocation::parse_with(&extended, ParseOptions::caching_native_links(true))?;
    if !invocation.links_natively()
        || matches!(
            compiler_unit_kind(&extended, invocation.crate_name()).as_deref(),
            Some("build-script" | "proc-macro")
        )
    {
        return Ok(());
    }
    let outputs = invocation.outputs(&std::env::current_dir()?)?;
    for path in &outputs.files {
        if outputs.is_executable(path) && path.is_file() {
            crate::debug_map::make_absolute(path, Path::new(prefix))?;
        }
    }
    Ok(())
}

/// The directory of the `-oso_prefix` [`with_oso_prefix`] appended. Path
/// remapping flags may follow it.
fn appended_oso_prefix(arguments: &[OsString]) -> Option<&str> {
    arguments.iter().rev().find_map(|argument| {
        argument
            .to_str()?
            .strip_prefix("-Clink-arg=-Wl,-oso_prefix,")
    })
}

fn compile_cached(
    rustc: &OsStr,
    arguments: &[OsString],
    wrapper_argument: Option<&OsStr>,
) -> Result<ExitCode> {
    let cargo_arguments = arguments;
    let setup = crate::phase_timing::phase("key");
    let working_dir = std::env::current_dir()?;
    // The orchestrated session supplies the target root. A persistent wrapper
    // has no parent session, so first parse just enough of the invocation to
    // learn its output directory and use that as the stable target mapping.
    let cache_native_links = session::cache_links_requested();
    // Scanned after response-file expansion, so a `--target`, `--out-dir`, or
    // crate type inside an `@argfile` is seen; an expansion the parser would
    // refuse is left as is, since parsing fails on it below anyway.
    let expanded = RustcInvocation::expand_arguments(arguments);
    let scanned = expanded.as_deref().unwrap_or(arguments);
    // A platform without native-link action caching still needs to observe a
    // build-script executable so execution caching can key it by its exact
    // bytes. Parsing it is safe: the linked output itself is not published.
    let execution_only_build_script = session::build_script_execution_requested()
        && !cache_native_links
        && session::compiles_only_a_binary(scanned)
        && session::crate_name_argument(scanned)
            .is_some_and(|name| session::is_cargo_build_script(&name));
    let options =
        ParseOptions::caching_native_links(cache_native_links || execution_only_build_script)
            .with_custom_target_search(custom_target_may_resolve(rustc, scanned));
    // Appended before anything parses: the debug-map rule inside the parser is
    // exactly what this flag satisfies, so an invocation that would bypass
    // without it has to carry it going in.
    let arguments = with_oso_prefix(arguments, cache_native_links || execution_only_build_script);
    let arguments = arguments.as_ref();
    let initial_invocation = RustcInvocation::parse_with_split_dwarf(arguments, options)?;
    // Keep Cargo's original OUT_DIR: stabilization moves generated sources to
    // a content-addressed tree that has no Cargo-recorded build-script stdout.
    let cargo_out_dir = std::env::var_os("OUT_DIR");
    let build_script_inputs = if session::is_cargo_build_script(initial_invocation.crate_name())
        && session::compiles_only_a_binary(scanned)
    {
        None
    } else {
        cargo_out_dir
            .as_deref()
            .map(|out_dir| {
                let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
                    .ok_or_else(|| jdx_err::err!("OUT_DIR has no CARGO_MANIFEST_DIR"))?;
                crate::build_script::CompilationInputs::for_package(
                    Path::new(out_dir),
                    Path::new(&manifest_dir),
                    crate::build_script::cannot_run_proc_macro(scanned),
                )
            })
            .transpose()?
            .flatten()
    };
    // Before the key, remapping, or compiler reads OUT_DIR, decide which
    // generated tree this compilation will use.
    let stable_out_dir = crate::out_dir::stabilize_for(initial_invocation.source());
    let initial_outputs = initial_invocation.outputs(&working_dir)?;
    // Whether incremental state should survive the build script writing
    // something else, and if so what would make that wrong. It decides what the
    // artifact records and so what the key holds, and does not depend on
    // whether this build keeps state: one that does not has to agree with one
    // that does.
    let state_outlives_out_dir = stable_out_dir
        .as_deref()
        .filter(|_| {
            compiles_a_program(scanned)
                && mbx_incremental_is_safe(arguments, compiler_builds_sessions_from_scratch(rustc))
        })
        .and_then(|stable| {
            let assembly = crate::out_dir::UntrackedAssembly::new(stable)?;
            let listed = compiled_files(&initial_outputs.dep_info, &working_dir);
            (!assembly.possible(
                initial_invocation.source(),
                stable,
                &listed.unwrap_or_default(),
            ))
            .then_some(assembly)
        });
    let retry_out_dir = stable_out_dir
        .filter(|_| {
            // Proc macros can be re-exported by an ordinary rlib, as in
            // Tauri. Requiring a direct dynamic-library extern misses them.
            scanned.iter().any(|arg| {
                arg.to_str()
                    .is_some_and(|arg| arg == "--extern" || arg.starts_with("--extern="))
            })
        })
        .and(cargo_out_dir);
    let mut portable = Portable::detect(
        &working_dir,
        Some(&initial_outputs.directory),
        initial_invocation.target(),
    );
    if state_outlives_out_dir.is_some() {
        portable.remap_every_out_dir();
    }
    portable.build_script_inputs = build_script_inputs;
    if instruments_coverage(arguments) {
        portable.key_workspace_to_checkout(session::share_workspace_root_requested());
    }
    portable.map_external_native_paths(&initial_invocation, &working_dir);
    let mut arguments = portable.applied_to(arguments);
    // Include the flag in both parsing/key construction and execution. This
    // separates old path-bearing artifacts without changing content hashing.
    if let Some(argument) = initial_invocation.portable_install_name(&initial_outputs) {
        arguments.push(argument.into());
    }
    let invocation = RustcInvocation::parse_with_split_dwarf(&arguments, options)?;
    let outputs = invocation.outputs(&working_dir)?;

    drop(setup);
    if execution_only_build_script {
        return compile_execution_only_build_script(
            rustc,
            wrapper_argument,
            &arguments,
            &working_dir,
            &invocation,
            &outputs,
            &portable,
        );
    }

    // Whatever this compilation ends up doing -- restoring, publishing, or
    // keeping private state -- the outputs it is about to write are no longer
    // the private artifacts an earlier compilation marked them as. A hot
    // compilation marks them again below, before the compiler starts.
    if let Some(root) = incremental_root() {
        forget_private_artifacts(&root, &outputs);
    }
    unrecorded_inputs(rustc, &working_dir, &invocation)?;
    let compiler_files = compiler_files(rustc, &working_dir, &invocation)?;
    let _verification = session::verification::select(|| {
        let context = base_action_context(rustc, &working_dir, &portable, &invocation)?;
        Ok(invocation.invocation_digest(&context)?)
    })?;
    let verify = session::verify_requested();
    // A shadow compilation compares its result against a cached one, which an
    // incremental artifact would never match, so the two modes are exclusive.
    let fresh_sessions = compiler_builds_sessions_from_scratch(rustc);
    let incremental_safe = mbx_incremental_is_safe(&arguments, fresh_sessions);
    let learned_requested = session::learned_incremental_requested();
    let eager_requested = session::eager_incremental_requested();
    if !incremental_safe
        && (learned_requested || eager_requested)
        && let Some(reason) = mbx_incremental_unsafe_reason(&arguments, fresh_sessions)
    {
        let crate_name =
            session::crate_name_argument(&arguments).unwrap_or_else(|| "unknown crate".to_owned());
        session::report_shim_debug(&format!(
            "mbx incremental reuse disabled for {crate_name}: {reason}"
        ));
    }
    let learned_enabled = learned_requested && !verify && incremental_safe;
    let baseline_enabled =
        learned_enabled && !eager_requested && session::baseline_incremental_requested();
    let mut verification = None;
    let mut action_lookup_attempted = false;
    let mut current_diagnostic = None;
    // Taken before the linker is identified, so that a `-B` linker replaced at
    // any point from there to the end of the link is noticed.
    let prefix_linkers = crate::linker::PrefixWatch::start(invocation.driver_prefixes());
    // Probed once, before anything that would swallow the answer: a host whose
    // linker cannot be described bypasses here, where the reason is recorded,
    // rather than deep inside key construction where it becomes a warning
    // nobody counts.
    let (linker, driver_link_state) = linker_for(&invocation, rustc)?;
    let mut compilation = Compilation {
        rustc,
        arguments: &arguments,
        invocation: &invocation,
        working_dir: &working_dir,
        portable: &portable,
        linker,
        incremental_state: None,
        invocation_digest: std::cell::OnceCell::new(),
        compiler_files,
        missed: Default::default(),
    };
    // Known before any lookup when the last dep-info is there. Without it, the
    // lookup and the publication each find out from the files they are given.
    if let Some(files) = compiled_files(&outputs.dep_info, &working_dir)
        && let Err(refused) = refuse_untracked_assembly(
            &working_dir.join(invocation.source()),
            files.iter().map(PathBuf::as_path),
        )
    {
        discard_unit_hiding_state(&compilation);
        return Err(refused.into());
    }
    // Verification may select a consumer of an unsampled private artifact,
    // and Cargo may also retain such an artifact from an earlier build. The
    // consumer must stay private even when it compiles without incremental state.
    if learned_enabled {
        restore_dep_info(&compilation, &outputs);
    }
    let (private_inputs, private_dependencies, private_dependencies_more) =
        private_artifact_inputs(&compilation);
    let unit_kind = compiler_unit_kind(&arguments, invocation.crate_name());
    let mut learned = if !verify
        && ((eager_requested && incremental_safe) || (learned_enabled && private_inputs))
    {
        eager_incremental_plan(&compilation, private_inputs)
    } else {
        reuse_hot_workspace_plan(
            &compilation,
            &outputs,
            learned_enabled,
            private_inputs,
            ChangedEnvironment::LookUp,
        )
    };
    // A learned build keeps state for a workspace unit from the first time it
    // compiles the unit, so the unit's first edit has state to start from
    // instead of compiling from scratch to create it. Every lookup and stored
    // result of such a unit is keyed as a result compiled with state is, so a
    // plain key still only ever names one compiled without. The reverse does
    // not hold and need not: a unit that ends up compiling without state, as
    // when its state is past its budget, keeps that key, as a CI unit whose
    // fetched state belongs to another checkout path does. A key of its own
    // would stop it restoring what other checkouts stored, and them restoring
    // what it stores.
    let workspace_baseline =
        baseline_enabled && !private_inputs && source_is_in_workspace(&compilation);
    let mut baseline = false;
    if workspace_baseline
        && !learned.engaged()
        && let Some(plan) = baseline_incremental_plan(&compilation, &outputs)
    {
        baseline = plan.engaged();
        learned = plan;
    }
    // A workspace crate whose sources changed again is planned for private
    // incremental state without a lookup. Returning to content the cache holds,
    // as after a branch switch or a revert, would then recompile the crate and
    // all its dependents. Set the plan aside, look up first, and take it back
    // on a miss.
    let lookup_first = lookup_before_private_state(
        verify,
        private_inputs,
        eager_requested,
        session::shared_incremental_requested(),
        baseline,
        learned.engaged(),
        learned.record.is_some(),
        outputs.dep_info.is_file(),
    );
    // Shared incremental state: an eager unit compiled this way is stored like
    // any miss, under a key of its own and with its state attached, so its
    // outputs are not private and its dependents may hit too.
    let carry_state = lookup_first == LookupFirst::EagerPublish;
    // A baseline is stored the same way, without its state unless
    // `carry_baseline` below.
    let publish_eager = carry_state || lookup_first == LookupFirst::Baseline;
    // With `shared_incremental_any_path`, a unit that carries state compiles
    // with its working directory remapped, so the state fits any checkout. In
    // a learned build that is every workspace unit, edited or not and private
    // or not: rustc uses state only under the flags it was compiled with, and
    // an edit starts from the state its unedited result carried.
    let cwd_remap = ((carry_state || (baseline_enabled && source_is_in_workspace(&compilation)))
        && wrapper_argument.is_none()
        && session::shared_incremental_any_path_requested())
    .then(|| cwd_remap_for(rustc, &arguments, invocation.crate_name()))
    .flatten();
    // What the compiler is given beside that flag. The key is not affected.
    // Whether it names a program's output directory as Cargo did, not as
    // `with_oso_prefix` does.
    let mut out_dir_as_given = false;
    let remapped = cwd_remap.map(|remap| {
        let (mut arguments, prefix) = portable.for_cwd_remap(&arguments, &working_dir);
        // A managed `target` is a link out of the checkout, so the physical
        // directory differs in every checkout. Build scripts and proc macros
        // keep it: their bytes key other compilations, and a link naming
        // objects by two spellings is not the same in every checkout.
        if !matches!(unit_kind.as_deref(), Some("build-script" | "proc-macro")) {
            out_dir_as_given = restore_out_dir(&mut arguments, cargo_arguments);
        }
        let out_dir = RelativeOutDir::new(arguments, &working_dir, invocation.target());
        (remap, out_dir, prefix)
    });
    if publish_eager || workspace_baseline {
        compilation.incremental_state = Some(if cwd_remap.is_some() {
            // Its debug info differs from a result compiled without the flag.
            let suffix = incremental::archive::CWD_REMAP_SUFFIX;
            format!("{}{suffix}", incremental::STATE_GENERATION)
        } else {
            incremental::STATE_GENERATION.into()
        });
    }
    // Such a learned build attaches a baseline's state to its result, and
    // starts an edit from the state of the result this checkout restored.
    // State that fits only this checkout is no use to another, so without the
    // remap a baseline is stored without it.
    let carry_baseline = cwd_remap.is_some() && !carry_state;
    // Whether the state this compilation leaves was compiled remapped. Unlike
    // the key, it follows what the compiler was actually given.
    let mut cwd_remapped = cwd_remap.is_some();
    let hot_after_lookup = if lookup_first == LookupFirst::No {
        None
    } else {
        Some(std::mem::take(&mut learned))
    };
    let mut unshareable = false;
    let mut dep_info_missed = false;
    if !private_inputs
        && !learned.engaged()
        && outputs.dep_info.is_file()
        && let Ok((candidates, discovered)) =
            action_from_current_dep_info(&compilation, &outputs.dep_info)
                .inspect_err(|error| unshareable = is_unshareable_search_path(error))
    {
        current_diagnostic = candidates
            .ordered()
            .next()
            .and_then(|action| compilation_action_diagnostic(&compilation, action).ok());
        action_lookup_attempted = true;
        match restore_candidates(
            &candidates,
            &outputs,
            &discovered,
            !verify,
            &portable.mappings,
            unit_kind.as_deref(),
        ) {
            Ok(Some((action, mut cached))) => {
                match refresh_prediction(&compilation, &action, &discovered) {
                    Ok(timing) => {
                        cached.restore.avoided_compiler_duration_ns = timing.duration_ns;
                        cached.restore.avoided_compiler_cpu_ns = timing.cpu_ns;
                    }
                    Err(error) => {
                        session::report_shim_warning(&format!(
                            "compiler timing was not refreshed: {error:#}"
                        ));
                    }
                }
                if learned_enabled && source_is_in_workspace(&compilation) {
                    record_learned_baseline_with_dep_info(
                        &compilation,
                        &discovered,
                        Some(&outputs.dep_info),
                        Some(&action),
                    );
                }
                if verify {
                    verification = Some(cached);
                } else {
                    let diagnostic = if candidates
                        .ordered()
                        .next()
                        .is_some_and(|candidate| candidate.digest == action)
                    {
                        current_diagnostic.take()
                    } else {
                        candidates
                            .ordered()
                            .find(|candidate| candidate.digest == action)
                            .and_then(|candidate| {
                                compilation_action_diagnostic(&compilation, candidate).ok()
                            })
                    };
                    record_action_hit_with_metadata(
                        &action,
                        cached.restore,
                        invocation.crate_name(),
                        diagnostic,
                        Some(CompileMetadata {
                            unit_kind: unit_kind.clone(),
                            ..Default::default()
                        }),
                    );
                    mark_host_outputs(&invocation, &arguments, &outputs, &action);
                    let _ = replay_bytes(&cached.stdout, &cached.stderr);
                    return Ok(ExitCode::SUCCESS);
                }
            }
            Ok(None) => {
                dep_info_missed = true;
                compilation
                    .missed
                    .replace(Some(candidates.publishable().digest.clone()));
                // The fast plan already measured this unit for this compile.
                if !learned.state_refused && hot_after_lookup.is_none() {
                    learned = plan_learned_reuse(&compilation, &discovered, &[], learned_enabled);
                }
            }
            Err(error) => {
                session::report_restore_failure("result was not restored", &error);
            }
        }
    }
    // A compilation that cannot be keyed for the cache still has sources worth
    // watching: private incremental state needs no shareable key.
    if unshareable
        && hot_after_lookup.is_none()
        && learned_enabled
        && !learned.engaged()
        && learned.record.is_none()
    {
        learned = plan_learned_without_action_key(&compilation, &outputs);
    }
    let mut prediction_missing = private_inputs;
    let mut prediction_error = false;
    // This checkout's dep-info lists what the crate read when it was last built
    // here. After moving to a commit that added a source file it still lists the
    // old files, so its key misses even when another checkout stored the crate.
    // The prediction has that checkout's list, so try it before compiling, even
    // when the miss planned private state.
    if !private_inputs && (dep_info_missed || (!learned.engaged() && !action_lookup_attempted)) {
        match restore_predicted_result(
            &compilation,
            &outputs,
            !verify,
            &mut action_lookup_attempted,
            learned_enabled,
            &mut learned,
            // A second miss keeps describing this checkout's own inputs.
            (!dep_info_missed).then_some(&mut current_diagnostic),
        ) {
            Ok(Some(cached)) => {
                if verify {
                    verification = Some(cached);
                } else {
                    mark_host_outputs(&invocation, &arguments, &outputs, &cached.action);
                    let _ = replay_bytes(&cached.stdout, &cached.stderr);
                    return Ok(ExitCode::SUCCESS);
                }
            }
            Ok(None) => {
                prediction_missing = !action_lookup_attempted;
            }
            // A prediction learned on another branch can name a file this
            // checkout lacks. Compiling normally is the whole consequence.
            Err(error) if is_missing_compiler_input(&error) => {
                prediction_error = true;
                session::report_shim_debug(&format!("prediction was not restored: {error:#}"));
            }
            Err(error) => {
                prediction_error = true;
                session::report_restore_failure("prediction was not restored", &error);
            }
        }
    }
    // Neither lookup restored the crate: take back the private plan set aside.
    if let Some(hot) = hot_after_lookup {
        learned = hot;
    }

    // Everything past this point would run the real compiler, so this is
    // where machine-wide coordination starts. The flight comes before the
    // permit: if another build is compiling this exact invocation right now,
    // waiting for its result costs less than any amount of capacity -- and
    // waking from that wait, or finding the prediction a finished flight left
    // behind, is one more chance to restore instead of compile. Never in
    // verify mode, whose whole point is running the compiler.
    let mut flight = if verify || private_inputs || learned.engaged() {
        None
    } else {
        join_flight(&compilation)
    };
    if let Some(flight) = &mut flight
        // Only when the payload can say something a lookup this session has
        // not already said: either we waited and it is freshly published, or
        // nothing was ever looked up and it is the first prediction we have.
        && (flight.flight.waited() || !action_lookup_attempted)
        && let Some(payload) = flight.flight.inherited()
    {
        match restore_flight_prediction(
            &compilation,
            &outputs,
            &flight.invocation,
            payload,
            &mut action_lookup_attempted,
            learned_enabled,
            &mut learned,
            Some(&mut current_diagnostic),
        ) {
            Ok(Some(cached)) => {
                flight.flight.finish_restore(true);
                mark_host_outputs(&invocation, &arguments, &outputs, &cached.action);
                let _ = replay_bytes(&cached.stdout, &cached.stderr);
                return Ok(ExitCode::SUCCESS);
            }
            Ok(None) => {}
            Err(error) if is_missing_compiler_input(&error) => {
                session::report_shim_debug(&format!(
                    "a flight prediction was not restored: {error:#}"
                ));
            }
            Err(error) => {
                session::report_restore_failure("a flight prediction was not restored", &error);
            }
        }
    }
    if let Some(flight) = &mut flight {
        flight.flight.finish_restore(false);
    }
    // An active unit whose environment changed was left to the lookups above.
    // When none of them got far enough to plan its churn, as when no
    // prediction survives to key it, the change still keeps private state.
    if !verify && !private_inputs && !learned.engaged() && learned.record.is_none() {
        learned = reuse_hot_workspace_plan(
            &compilation,
            &outputs,
            learned_enabled,
            private_inputs,
            ChangedEnvironment::Edit,
        );
    }
    // A workspace crate that now compiles with private state publishes nothing
    // another checkout could restore, so it must not keep one waiting.
    if learned.engaged() && flight.as_ref().is_some_and(|flight| flight.workspace) {
        flight = None;
    }
    let mut remote_claim = None;
    if let Some(flight) = &flight
        // A fleet promise is claimed by invocation, before any input is
        // hashed, so edited checkouts would wait on each other's edits.
        && !flight.workspace
        // Incremental artifacts are deliberately never published, so they
        // must not acquire a fleet lease whose promise they cannot fulfill.
        && !learned.engaged()
        // A released flight just learned that builds with this key differ in
        // their inputs. Waiting on a fleet promise could queue behind another
        // compile it cannot use, so it compiles now.
        && !flight.flight.released()
    {
        match session::request_agent(&[AgentRequest::JoinActionPromise {
            adapter: "rustc".into(),
            invocation: flight.invocation.clone(),
        }]) {
            Ok(responses) => match responses.into_iter().next() {
                Some(AgentResponse::ActionPromise {
                    claim: Some(claim),
                    prediction: None,
                }) => remote_claim = Some(claim),
                Some(AgentResponse::ActionPromise {
                    claim: None,
                    prediction: Some(prediction),
                }) if prediction.adapter == "rustc"
                    && prediction.invocation == flight.invocation =>
                {
                    let context = base_action_context(
                        compilation.rustc,
                        compilation.working_dir,
                        compilation.portable,
                        compilation.invocation,
                    );
                    let restored = context.and_then(|context| {
                        restore_prediction_payload(
                            &compilation,
                            &outputs,
                            context,
                            &flight.invocation,
                            &prediction.payload,
                            Some(&prediction.action),
                            None,
                            true,
                            &mut action_lookup_attempted,
                            learned_enabled,
                            &mut learned,
                            Some(&mut current_diagnostic),
                        )
                    });
                    match restored {
                        Ok(Some(cached)) => {
                            // Mirror the successful fleet handoff locally:
                            // the remote promise is ephemeral, while this
                            // record survives for the next local flight.
                            flight.flight.leave(&prediction.payload);
                            mark_host_outputs(&invocation, &arguments, &outputs, &cached.action);
                            let _ = replay_bytes(&cached.stdout, &cached.stderr);
                            return Ok(ExitCode::SUCCESS);
                        }
                        Ok(None) => {}
                        Err(error) if is_missing_compiler_input(&error) => {
                            session::report_shim_debug(&format!(
                                "a remote flight prediction was not restored: {error:#}"
                            ));
                        }
                        Err(error) => session::report_restore_failure(
                            "a remote flight prediction was not restored",
                            &error,
                        ),
                    }
                }
                Some(AgentResponse::ActionPromise { .. }) => {}
                Some(AgentResponse::Error { message }) => {
                    session::report_shim_warning(&format!(
                        "remote flight coordination failed: {message}"
                    ));
                }
                _ => {}
            },
            Err(error) => {
                session::report_shim_warning(&format!(
                    "remote flight coordination failed: {error:#}"
                ));
            }
        }
    }
    // No usable action key, and now no flight prediction either: this
    // compilation runs without an action-result lookup ever being made, which
    // is not a miss and has to be counted as its own thing or the summary
    // reads as though a lookup happened and found nothing. Recorded here
    // rather than where the prediction came up empty, because a flight can
    // still turn such a compilation into a real lookup.
    if prediction_missing && !action_lookup_attempted {
        // With what kind of compilation this was and which compiler ran it,
        // so the summary can say when a compiler change is why.
        let mut requests: Vec<_> = compilation_record(COMPILATION_UNCONSULTED, &compilation)
            .into_iter()
            .collect();
        requests.push(AgentRequest::RecordUnconsulted);
        let _ = session::request_agent(&requests);
    }
    // Shared incremental state: a unit with no state of its own starts from
    // the state its previous result carried, when that fits this checkout. A
    // learned build takes it from the result this checkout restored and from
    // no other: the store's previous result may be another checkout's edit,
    // which carries none, or a commit too far away for its state to help.
    let mut fetched_state = None;
    let mut state_record_only = false;
    if (carry_state || carry_baseline)
        && learned.engaged()
        && let Some(unit) = learned.directory.clone()
        && !incremental::holds_finished_session(&unit)
    {
        let source = if carry_state {
            previous_action(&compilation)
        } else {
            Ok(restored_action(&compilation))
        };
        match source.and_then(|action| match action {
            Some(action) => fetch_shared_state(&compilation, action, &unit, cwd_remapped),
            None => Ok(PreviousState::Absent),
        }) {
            Ok(PreviousState::Absent) => {}
            Ok(PreviousState::Restored(metrics)) => {
                // The event row says where this compilation's state came
                // from; it was read before the fetch put state in place.
                learned.incremental_state = Some(IncrementalState {
                    source: "fetched".into(),
                    reason: None,
                });
                fetched_state = Some(metrics);
            }
            // State from another checkout path is no use here, and state
            // compiled here would be none to it: compile without any and
            // say so in the record, so the two paths do not take turns
            // replacing each other's state.
            Ok(PreviousState::OtherRoot) => {
                session::report_shim_warning(STATE_FROM_OTHER_ROOT_WARNING);
                learned = LearnedPlan::default();
                state_record_only = true;
            }
            Err(error) => {
                session::report_shim_warning(STATE_NOT_FETCHED_WARNING);
                session::report_shim_debug(&format!(
                    "incremental state was not fetched: {error:#}"
                ));
            }
        }
    }
    // Before anything is derived from the directory, such as the compiler's flag.
    learned.directory = learned
        .directory
        .take()
        .filter(|unit| state_is_usable(unit));
    // Fetched state that was given up is not what this compilation starts from.
    if let Some(fetched) = &mut fetched_state
        && !learned
            .directory
            .as_deref()
            .is_some_and(incremental::holds_finished_session)
    {
        fetched.restored = false;
    }
    // The machine-wide permit is taken after every chance to hit the cache,
    // and before anything expensive starts. The timer starts afterwards: time
    // spent waiting for the machine is not time this compilation cost.
    let (demand, incremental_flag) = compiler_demand(
        invocation.crate_name(),
        invocation.links_natively(),
        rustc,
        &arguments,
        learned.directory.as_deref(),
        wrapper_argument,
    );
    // With build servers configured, a library compilation that would have to
    // wait here, or would leave too little of this machine for work that only
    // runs here, is offered to them first. Everything else, and everything on
    // a machine with room, is admitted as it always was.
    let candidate = (crate::build_server::configured()
        && !verify
        && !private_inputs
        && !learned.engaged()
        && incremental_flag.is_none()
        && cwd_remap.is_none()
        && wrapper_argument.is_none()
        // A wrapper the project runs this inside has controls (a lock, a
        // memory limit) that a build server would not honor.
        && !session::inside_project_wrapper()
        && unit_kind.as_deref() == Some("lib"))
    .then(|| build_server_candidate(rustc, &arguments, invocation.crate_name()))
    .flatten();
    let mut spilled = candidate
        .as_ref()
        .filter(|_| crate::build_server::offers_first())
        .and_then(crate::build_server::client::Candidate::offer_first);
    let mut permit = match (crate::scheduler::pool(), &candidate) {
        (_, Some(_)) if spilled.is_some() => None,
        (Some(pool), Some(candidate)) => {
            match pool.admit_or_offload(&demand, &mut |waited| candidate.offer(waited)) {
                crate::scheduler::Admission::Local(permit) => permit,
                crate::scheduler::Admission::Spilled(accepted) => {
                    spilled = Some(accepted);
                    None
                }
            }
        }
        (pool, _) => pool.and_then(|pool| pool.admit(&demand)),
    };
    // Capture these after admission: an edit while this compile waits for
    // capacity happened before rustc ran and belongs to the valid compilation
    // it is about to perform, not to the overlap this snapshot detects.
    let required_inputs = invocation.required_inputs_in(&working_dir);
    let source = working_dir.join(invocation.source());
    let mut input_snapshots = crate::util::snapshot_compiler_inputs(
        required_inputs.iter().map(PathBuf::as_path),
        Some(&source),
    );
    let mut compilation_started = SystemTime::now();
    let compiler_timer = Instant::now();
    let compiled_arguments = remapped
        .as_ref()
        .map_or(&arguments, |(_, out_dir, _)| &out_dir.arguments);
    // Carried state is otherwise of no use to a program in another checkout.
    let stable_externs = learned
        .directory
        .as_deref()
        .filter(|_| {
            remapped.is_some()
                && invocation.links_natively()
                && crate::stable_externs::needed(
                    &profile_arguments(&arguments),
                    invocation.target(),
                )
        })
        .and_then(|unit| link_stable_externs(compiled_arguments, &working_dir, unit));
    let stable_arguments = stable_externs
        .as_ref()
        .map_or(compiled_arguments, |externs| &externs.arguments);
    // `remap` is false for a crate that has to compile without it.
    let compile_command = |remap: bool| {
        let mut command = compiler_command(rustc, wrapper_argument);
        command
            .args(if remap { stable_arguments } else { &arguments })
            .current_dir(&working_dir);
        if let Some(flag) = &incremental_flag {
            command.arg(flag);
        }
        if let Some((cwd, _, prefix)) = remapped.as_ref().filter(|_| remap) {
            cwd.apply(&mut command, prefix);
        }
        command
    };
    let mut command = compile_command(true);
    if let Some(permit) = &permit {
        permit.mark_held(&mut command);
    }
    let private_outputs = private_inputs || (learned.engaged() && !publish_eager);
    if private_outputs {
        // Before the compiler starts, so that a dependent Cargo pipelines
        // behind this unit's metadata already finds the marker in place.
        let root = incremental_root();
        let marked = root
            .as_deref()
            .ok_or_else(|| jdx_err::err!("no private artifact directory is available"))
            .and_then(|root| record_private_artifacts(root, &outputs, invocation.crate_name()));
        if let Err(error) = marked {
            if let Some(root) = root.as_deref() {
                forget_private_artifacts(root, &outputs);
            }
            session::report_shim_error(&format!(
                "private artifacts could not be marked: {error:#}"
            ));
            // An Err asks the outer shim to compile transparently. A private
            // consumer must not take that fallback: its own dependents need
            // these markers before Cargo sees any compiler notifications.
            return Ok(ExitCode::FAILURE);
        }
    }
    // Keep speculative notifications and diagnostics away from Cargo until
    // we know whether it needs a retry. A proc macro may need a writable
    // OUT_DIR, but the shared snapshot must stay read-only. Artifact
    // notifications still go out live so dependents can start against the
    // .rmeta: rustc prints one only after expansion, which is where a macro's
    // write fails, so a unit that may need a retry never announces metadata
    // it is about to replace.
    let forwarded = session::forward_compiler_notifications_requested();
    let mut deferred = forwarded && retry_out_dir.is_some();
    // A crate can read the bootstrap variable and then has to compile again
    // without it, so Cargo must not give dependents this attempt's metadata.
    let bootstrapped = cwd_remap.is_some_and(|remap| remap.bootstrap);
    // Whether Cargo has heard of the metadata of an attempt that another one
    // replaced, so that crates may have been compiled against it.
    let mut replaces_announced = false;
    // What Cargo has heard of the output being held back, which releasing it
    // leaves out.
    let mut heard = Heard::Notifications;
    // An earlier hit may have linked these very paths to the store's objects,
    // which are read-only so that nothing rewrites them in place. rustc would
    // refuse them rather than overwrite them.
    crate::materialize::clear_linked_outputs(
        outputs
            .files
            .iter()
            .chain(std::iter::once(&outputs.dep_info))
            .map(PathBuf::as_path),
    );
    // Clear pre-existing split DWARF sidecars belonging to this unit before
    // compiling so subsequent edits in the same unit directory do not leave
    // stale or read-only `.rcgu.dwo` files behind.
    if invocation.has_split_dwarf()
        && let Ok(existing) = split_dwarf_objects(&outputs)
    {
        for path in existing {
            let _ = std::fs::remove_file(path);
        }
    }
    // The unit's objects from earlier compilations, recorded last so that
    // everything older than this compilation is in it.
    let old_dwarf = invocation.has_split_dwarf()
        && !split_dwarf_objects(&outputs).is_ok_and(|objects| objects.is_empty());
    let mut objects = crate::object_cleanup::ObjectSnapshot::before_compiling(
        &profile_arguments(&arguments),
        &working_dir,
    );
    // A compiler under the project's own wrapper stays where that wrapper put
    // it: supervision would move it into another cgroup, out of any limit the
    // wrapper set.
    let eligible = wrapper_argument.is_none()
        && !session::inside_project_wrapper()
        && !invocation.crate_name().starts_with("build_script_");
    // A build server that accepted this compilation runs it now. Whatever
    // goes wrong there, the compilation runs here instead and the build never
    // learns of it.
    let mut remote = None;
    let mut announced = false;
    if let Some(accepted) = spilled.take() {
        let request = crate::build_server::client::Request {
            working_dir: &working_dir,
            required_inputs: &required_inputs,
            outputs: outputs
                .files
                .iter()
                .chain(std::iter::once(&outputs.dep_info))
                .map(|path| working_dir.join(path))
                .collect(),
            dep_info: &outputs.dep_info,
            forward: forwarded,
        };
        match crate::phase_timing::measure("compiler", || {
            run_compiler_remotely(accepted, &request, &portable.mappings)
        }) {
            Ok(ran) => {
                // Its diagnostics were held back like a deferred local run's,
                // and are released below in the same way.
                deferred = forwarded;
                remote = Some(ran);
            }
            Err(failure) => {
                session::report_shim_debug(&format!(
                    "{} is compiled here after a build server did not finish it: {:#}",
                    invocation.crate_name(),
                    failure.error
                ));
                announced = failure.announced;
                // It takes its turn here, now that this is where it runs.
                permit = crate::scheduler::pool().and_then(|pool| pool.admit(&demand));
                if let Some(permit) = &permit {
                    permit.mark_held(&mut command);
                }
            }
        }
    }
    let ran_remotely = remote.is_some();
    // A compiler that starts from state can fail because of the state, and
    // then has to run again without it. What it prints from the first sign of
    // that on is held back, so Cargo never sees a failure that went away.
    let started_from_state = learned
        .directory
        .as_deref()
        .filter(|unit| incremental::holds_finished_session(unit));
    learned.incremental_state = state_at_launch(
        learned.directory.as_deref(),
        learned.incremental_state.take(),
    );
    let local_run = crate::scheduler::CompilerRun::start();
    let cpu_before = crate::scheduler::child_cpu_time();
    let (output, remote_cpu_ns) = match remote {
        Some((output, cpu_ns)) => (output, Some(cpu_ns)),
        None => {
            // Cargo may already have heard of this unit's metadata from the
            // server's attempt, and treats hearing it twice as an error. Then
            // nothing is forwarded live, and everything but the announcements
            // is released below like a deferred run's.
            let live = forwarded && !announced && !bootstrapped;
            if announced {
                deferred = true;
            } else if forwarded && bootstrapped {
                deferred = true;
                heard = Heard::Nothing;
            }
            let defer = match started_from_state {
                _ if deferred => Defer::Diagnostics,
                Some(_) => Defer::Failure,
                None => Defer::Nothing,
            };
            let mut output = crate::phase_timing::measure("compiler", || {
                run_compiler_with(&mut command, live, defer, eligible, &portable.mappings)
            })
            .wrap_err("failed to execute rustc")?;
            // A crate that fails only while the variable is set may stop
            // before rustc writes its dep-info; its diagnostic names it.
            let recompiled_unmapped = bootstrapped
                && (reads_bootstrap(&working_dir.join(&outputs.dep_info))
                    || (!output.status.success() && names_bootstrap(&output.stderr)));
            if recompiled_unmapped {
                session::report_shim_debug(&format!(
                    "{} reads RUSTC_BOOTSTRAP; compiling it again without the remap",
                    invocation.crate_name()
                ));
                cwd_remapped = false;
                // The first attempt's snapshot would blame this one for an
                // edit made while that attempt ran.
                input_snapshots = crate::util::snapshot_compiler_inputs(
                    required_inputs.iter().map(PathBuf::as_path),
                    Some(&source),
                );
                compilation_started = SystemTime::now();
                let mut command = compile_command(false);
                if let Some(permit) = &permit {
                    permit.mark_held(&mut command);
                }
                output = crate::phase_timing::measure("compiler", || {
                    run_compiler_with(
                        &mut command,
                        false,
                        Defer::Nothing,
                        eligible,
                        &portable.mappings,
                    )
                })
                .wrap_err("failed to execute rustc")?;
                deferred = forwarded;
                if forwarded && !announced {
                    heard = Heard::Nothing;
                }
            }
            // Compiling from the same state would only fail again, now and in
            // every later build here.
            if let Some(unit) = started_from_state
                && state_failed_compiler(&output, unit)
                && discard_failing_state(unit, invocation.crate_name(), &output.status)
            {
                learned.incremental_state = state_at_launch(Some(unit), None);
                if live {
                    deferred = true;
                    heard = Heard::Lines(forwarded_lines(&output.stderr, defer));
                }
                if let Some(fetched) = &mut fetched_state {
                    fetched.restored = false;
                }
                // Once Cargo has heard of the first attempt's metadata, crates
                // may be compiling against it. The second attempt then has to
                // compile the same inputs, which is checked below against what
                // they were before the first.
                replaces_announced = live && announces_artifact(&output.stderr);
                if !replaces_announced {
                    input_snapshots = crate::util::snapshot_compiler_inputs(
                        required_inputs.iter().map(PathBuf::as_path),
                        Some(&source),
                    );
                    compilation_started = SystemTime::now();
                }
                let mut command = compile_command(!recompiled_unmapped);
                if let Some(permit) = &permit {
                    permit.mark_held(&mut command);
                }
                output = crate::phase_timing::measure("compiler", || {
                    run_compiler_with(
                        &mut command,
                        false,
                        Defer::Nothing,
                        eligible,
                        &portable.mappings,
                    )
                })
                .wrap_err("failed to execute rustc")?;
            } else if live && defer == Defer::Failure {
                // Whatever was held is this compilation's own output.
                deferred = true;
                heard = Heard::Lines(forwarded_lines(&output.stderr, defer));
            }
            (output, None)
        }
    };
    let local_run = local_run.finish();
    // Done here because every exit below can end the process without running
    // destructors, which would leave the dependency links and the rewritten
    // response files behind.
    drop(stable_externs);
    if let Some((_, out_dir, _)) = remapped
        && let Err(error) = out_dir.finish(&working_dir.join(&outputs.dep_info))
    {
        session::report_shim_debug(&format!(
            "dep-info still names its outputs relatively: {error}"
        ));
    }
    // Before anything builds a key from the dep-info. Without the record the
    // key would let another checkout restore an output that names this one.
    let mut embedded_paths_failure = None;
    if output.status.success() {
        let files = outputs
            .files
            .iter()
            .map(|path| working_dir.join(path))
            .filter(|path| path.is_file());
        embedded_paths_failure = crate::embedded_paths::record_embedded(
            &invocation,
            crate::embedded_paths::moves_with_checkout(),
            std::env::vars_os(),
            files,
            &working_dir.join(&outputs.dep_info),
        )
        .err();
    }
    // The linker was given the output directory through `target`, which the
    // debug map's prefix does not cover. Name those objects as it would have,
    // before anything reads or stores the program. A program that could not be
    // rewritten is still the one rustc linked: the compilation stands, and only
    // storing it is skipped.
    let mut debug_map_failure = None;
    if out_dir_as_given
        && cwd_remapped
        && output.status.success()
        && let Some(prefix) = appended_oso_prefix(&arguments)
    {
        for path in &outputs.files {
            let path = working_dir.join(path);
            if outputs.is_executable(&path)
                && path.is_file()
                && let Err(error) = crate::debug_map::make_relative(&path, Path::new(prefix))
            {
                debug_map_failure = Some(error);
            }
        }
    }
    // Only now is it known which files the crate is compiled from. State that
    // could hide a change to an assembled file goes before anything uses it or
    // stores it for another runner; the next compilation finds the same files
    // listed and keeps its state only for this tree. A failed compilation is
    // looked at too, since rustc finishes its state before it links.
    if let Some(directory) = &learned.directory
        && compiled_from_any(
            &working_dir.join(&outputs.dep_info),
            &working_dir,
            output.status.success(),
            |files| {
                crate::out_dir::assembles_an_untracked_file(files)
                    || state_outlives_out_dir
                        .as_ref()
                        .is_some_and(|assembly| assembly.in_files(files))
            },
        )
    {
        let removed = incremental::remove_finished_sessions(directory)
            .wrap_err("incremental state that may hide a changed file was kept");
        if let Err(error) = removed {
            // An error has the crate compiled again without mbx. Once Cargo has
            // heard of the metadata, crates may be compiling against it, and
            // Cargo takes hearing of it twice for an error.
            if !(announced
                || replaces_announced
                || (forwarded && heard.an_artifact(&output.stderr)))
            {
                return Err(error);
            }
            if deferred {
                // An error here must not have it compiled again either.
                let _ = release_held(&output, &heard);
            }
            discard_compiler_result(&outputs, &error);
            return Ok(ExitCode::FAILURE);
        }
    }
    // This process reaped rustc, and rustc reaped its linker, so the growth of
    // the children's total is the compiler process tree's. A build server
    // reports the same for the compiler it ran.
    let compiler_cpu_ns = remote_cpu_ns.unwrap_or_else(|| {
        cpu_before
            .zip(crate::scheduler::child_cpu_time())
            .map_or(0, |(before, after)| {
                u64::try_from(after.saturating_sub(before).as_nanos()).unwrap_or(u64::MAX)
            })
    });
    // A third attempt could not be held to the inputs of an announced first
    // one: it writes some of its own. The next build has no state to fail over.
    let retry_out_dir =
        retry_out_dir.filter(|_| !replaces_announced && shared_out_dir_write_failed(&output));
    if deferred && retry_out_dir.is_none() {
        // No retry: release the diagnostics held back, so that from here on
        // the output counts as forwarded like any other.
        let _ = release_held(&output, &heard);
    }
    if let Some(original) = retry_out_dir {
        // The first attempt's snapshot would blame the retry for an edit made
        // while that attempt ran, which the retry already compiled.
        let retry_snapshots = crate::util::snapshot_compiler_inputs(
            required_inputs.iter().map(PathBuf::as_path),
            Some(&source),
        );
        let mut retry = compiler_command(rustc, wrapper_argument);
        // None of the portable arguments, incremental state, or cache
        // bookkeeping for the shared tree may be used for the retry. Keep
        // rustc's generated files in Cargo's tree and never publish them.
        retry
            .args(cargo_arguments)
            .current_dir(&working_dir)
            .env("OUT_DIR", original);
        if let Some(permit) = &permit {
            permit.mark_held(&mut retry);
        }
        let retry_run = crate::scheduler::CompilerRun::start();
        let retried = crate::phase_timing::measure("compiler", || {
            run_compiler(&mut retry, false, eligible, &[])
        });
        let retry_run = retry_run.finish();
        let final_output = match &retried {
            Ok(result) if result.status.success() || result.status.code().is_none() => result,
            // Preserve the primary diagnostic if writable OUT_DIR did not
            // help. Do not expose speculative artifacts from either attempt.
            _ => &output,
        };
        // Before the release, as below.
        crate::scheduler::record_compiler_memory(&demand, &final_output.status);
        let own_permit = permit.is_some();
        drop(permit);
        // Only the retry's own run is timed; the attempt it replaced failed.
        // It ran Cargo's arguments without mbx's incremental flag, so its
        // cores belong to that compile mode, not the one admitted.
        if let Ok(retried) = &retried {
            let (retry_demand, _) = compiler_demand(
                invocation.crate_name(),
                invocation.links_natively(),
                rustc,
                cargo_arguments,
                None,
                wrapper_argument,
            );
            crate::scheduler::record_compiler_cpu(
                &retry_demand,
                &retried.status,
                retry_run,
                own_permit,
            );
        }
        session::record_compiler_invocation_with_metadata(
            "bypass",
            Some(invocation.crate_name()),
            compiler_timer
                .elapsed()
                .as_nanos()
                .try_into()
                .unwrap_or(u64::MAX),
            None,
            Some(CompileMetadata {
                unit_kind,
                skip_reason: Some("shared-out-dir-write".into()),
                ..Default::default()
            }),
        );
        if let Some(objects) = objects.take() {
            objects.remove_superseded(&final_output.status);
        }
        // A source edited while the retry ran would leave an artifact that
        // mixes versions. Reject it as the primary path does; any other
        // validation error is not evidence of a change and is ignored.
        if final_output.status.success()
            && let Err(error) = validate_snapshotted_inputs(
                &invocation,
                &outputs,
                &working_dir,
                &portable,
                &retry_snapshots,
            )
            && discard_modified_compiler_result(&outputs, &retry_snapshots, &error)
        {
            return Ok(ExitCode::FAILURE);
        }
        if deferred && std::ptr::eq(final_output, &output) {
            release_held(final_output, &heard)?;
        } else {
            replay_output(final_output)?;
        }
        // The retry compiled in place, so its outputs are the unit's real
        // ones: keep the dep-info Cargo may empty before the next compile and
        // check the disk like any other compilation.
        if learned_enabled && final_output.status.success() {
            save_dep_info(&compilation, &outputs);
        }
        session::check_disk_after_compile();
        return Ok(exit_code(final_output.status));
    }
    // What ran elsewhere used no memory or cores here, and the server keeps
    // its own record; this process's children were only the connection.
    // The peak is recorded before the permit is released, so that another
    // copy of this program waiting for it reads it.
    if !ran_remotely {
        crate::scheduler::record_compiler_memory(&demand, &output.status);
    }
    // Released before the outputs are read back and published: hashing and
    // storing cost I/O, not the CPU and memory the permit stands for.
    let own_permit = permit.is_some();
    drop(permit);
    if !ran_remotely {
        crate::scheduler::record_compiler_cpu(&demand, &output.status, local_run, own_permit);
    }
    let timing = CompileTiming {
        cpu_ns: compiler_cpu_ns,
        crate_name: invocation.crate_name().to_string(),
        duration_ns: compiler_timer
            .elapsed()
            .as_nanos()
            .try_into()
            .unwrap_or(u64::MAX),
    };
    // Whether the cache was consulted and whether the result may be stored are
    // separate facts, and one outcome could only carry one of them. A unit
    // re-entering hot workspace state never looks anything up; one whose
    // incremental state arrived from a prediction did, and missed. Reporting
    // both as "incremental" left the summary unable to say which, so a build
    // was either overcounted or the whole class went missing.
    // A unit sharing its state is stored, so it is not counted as one that
    // kept its state from the store.
    let recorded_outcome = match (
        verification.is_some(),
        learned.engaged() && !publish_eager,
        action_lookup_attempted,
    ) {
        (true, _, _) => "verification",
        (_, true, true) => "incremental-miss",
        (_, true, false) => "incremental-unconsulted",
        (_, false, true) => "miss",
        (_, false, false) => "unconsulted",
    };
    let skip_reason = classify_skip_reason(
        recorded_outcome.ends_with("unconsulted"),
        private_inputs,
        learned.engaged(),
        eager_requested && incremental_safe,
        unshareable,
        prediction_missing,
        prediction_error,
    )
    .map(str::to_owned);
    let mut metadata = Some(CompileMetadata {
        unit_kind: unit_kind.clone(),
        skip_reason,
        private_dependencies,
        private_dependencies_more,
        incremental_state: if learned.engaged() {
            learned.incremental_state.clone()
        } else {
            None
        },
        shared_state: fetched_state,
    });
    // Crates may already be compiled against the attempt this one replaced, so
    // the result stands only if its inputs are known to be the same. That is
    // not left to the publication below, which not every result reaches and
    // which forgives an edited module.
    if replaces_announced
        && output.status.success()
        && let Err(error) = validate_compiler_inputs(
            &invocation,
            &outputs,
            &working_dir,
            &portable,
            compilation_started,
            &input_snapshots,
        )
    {
        discard_compiler_result(&outputs, &error);
        session::record_compiler_invocation_with_metadata(
            recorded_outcome,
            Some(&timing.crate_name),
            timing.duration_ns,
            current_diagnostic,
            metadata,
        );
        if !forwarded {
            let _ = replay_bytes(&[], &output.stderr);
        }
        return Ok(ExitCode::FAILURE);
    }
    if output.status.success()
        && let Some(inputs) = &portable.build_script_inputs
        && let Err(error) = inputs.verify()
    {
        let invalid = discard_modified_compiler_result(&outputs, &input_snapshots, &error)
            || (verification.is_none()
                && validate_compiler_inputs(
                    &invocation,
                    &outputs,
                    &working_dir,
                    &portable,
                    compilation_started,
                    &input_snapshots,
                )
                .is_err_and(|error| {
                    discard_modified_compiler_result(&outputs, &input_snapshots, &error)
                }));
        // A shadow compilation still audits the cached outputs below. That
        // path records the invocation and validates rustc's own dep-info;
        // ordinary bypasses and invalid results finish here instead.
        if invalid || verification.is_none() {
            session::record_compiler_invocation_with_metadata(
                recorded_outcome,
                Some(&timing.crate_name),
                timing.duration_ns,
                current_diagnostic.take(),
                metadata.clone(),
            );
        }
        if invalid {
            if !forwarded {
                let _ = replay_bytes(&[], &output.stderr);
            }
            return Ok(ExitCode::FAILURE);
        }
        session::report_shim_warning(&format!(
            "build-script inputs were not validated: {error:#}"
        ));
        if verification.is_none() {
            if let Some(objects) = objects.take() {
                objects.remove_superseded(&output.status);
            }
            if !forwarded {
                replay_bytes(&output.stdout, &output.stderr)?;
            }
            return Ok(exit_code(output.status));
        }
    }
    if let Some(cached) = verification {
        session::record_compiler_invocation_with_metadata(
            recorded_outcome,
            Some(&timing.crate_name),
            timing.duration_ns,
            current_diagnostic,
            metadata.clone(),
        );
        if output.status.success()
            && let Err(error) = validate_compiler_inputs(
                &invocation,
                &outputs,
                &working_dir,
                &portable,
                compilation_started,
                &input_snapshots,
            )
        {
            if discard_modified_compiler_result(&outputs, &input_snapshots, &error) {
                // The same reasoning as the discard below the publication
                // path: Cargo may already have read the notification.
                if !forwarded {
                    let _ = replay_bytes(&[], &output.stderr);
                }
                return Ok(ExitCode::FAILURE);
            }
            session::report_shim_warning(&format!(
                "verification inputs were not validated: {error:#}"
            ));
        }
        let divergence = verification_divergence(&cached, &output);
        record_verification(
            divergence.is_none(),
            cached.restore,
            Some(CompileMetadata {
                unit_kind: compiler_unit_kind(&arguments, invocation.crate_name()),
                ..Default::default()
            }),
        );
        if let Some(divergence) = divergence {
            session::report_shim_warning(&crate::materialize::verification_warning(
                "rustc",
                invocation.crate_name(),
                &cached.action,
                &divergence,
            ));
        }
        // A verified macro's dependents have to be keyed as a restored one's
        // are, or they are never looked up, let alone verified.
        // Named from what was just compiled, not from the lookup: a source
        // edited between the two would leave the new library under the old
        // action.
        if output.status.success() && compiles_a_proc_macro(&arguments, invocation.crate_name()) {
            match prefix_linkers.require_unchanged().and_then(|()| {
                verify_driver_link(&compilation, driver_link_state.as_deref())?;
                compiled_action(
                    &compilation,
                    &outputs.dep_info,
                    compilation_started,
                    &input_snapshots,
                )
            }) {
                Ok(action) => record_proc_macro(&invocation, &arguments, &outputs, &action),
                Err(error) => {
                    session::report_shim_warning(&format!("proc macro was not recorded: {error:#}"))
                }
            }
        }
        if let Some(objects) = objects.take() {
            objects.remove_superseded(&output.status);
        }
        if !forwarded {
            let _ = replay_output(&output);
        }
        return Ok(exit_code(output.status));
    }
    let mut compiler_input_invalid = false;
    let mut dep_info_saved = false;
    if output.status.success() {
        // A successful edit can replace the unit's churn and dep-info together.
        // Never attach dep-info to a different unit or a non-workspace record.
        let mut record_compiled = || {
            let dep_info = learned.record.as_ref().and_then(|(path, _)| {
                if learned_enabled && dep_info_record(&compilation, &outputs).as_ref() == Some(path)
                {
                    std::fs::read_to_string(&outputs.dep_info).ok()
                } else {
                    None
                }
            });
            dep_info_saved = learned.record_compiled(dep_info);
        };
        // A private artifact is never published, and its inputs were
        // already fingerprinted while checking whether the manifest still
        // predicts them. Reuse that discovery to validate the result without
        // rebuilding an action key nobody looks up. A build script still needs
        // that key for its execution shim, and a changed input set needs it to
        // refresh the manifest.
        let current_manifest_inputs =
            if private_outputs && cargo_build_script_executable(&outputs, &invocation).is_none() {
                current_manifest_inputs(&compilation, &outputs)
            } else {
                None
            };
        let mut packed_state = None;
        let publication: Result<Option<ActionDiagnostic>> =
            if let Some(discovered) = current_manifest_inputs {
                (|| {
                    let input_snapshots = input_snapshots
                        .as_ref()
                        .map_err(|error| jdx_err::err!(error.to_string()))?;
                    discovered.verify_not_modified_since_with_snapshots(
                        compilation_started,
                        input_snapshots,
                    )?;
                    discovered.verify()?;
                    record_compiled();
                    Ok(None)
                })()
            } else {
                (|| {
                    let input_snapshots = input_snapshots
                        .as_ref()
                        .map_err(|error| jdx_err::err!(error.to_string()))?;
                    let (candidates, discovered) =
                        match action_from_dep_info(&compilation, &outputs.dep_info) {
                            Ok(keyed) => keyed,
                            Err(error) if is_unshareable_search_path(&error) => {
                                if learned_enabled {
                                    record_compiled_without_action_key(
                                        &compilation,
                                        &outputs,
                                        &learned,
                                        compilation_started,
                                        input_snapshots,
                                    )?;
                                }
                                // Private state is withheld from the store on
                                // purpose, so only a compilation that could
                                // have been stored reports that it was not.
                                return if learned.engaged() {
                                    Ok(None)
                                } else {
                                    Err(error)
                                };
                            }
                            Err(error) => return Err(error),
                        };
                    verify_compiler_files(&compilation)?;
                    discovered.verify_not_modified_since_with_snapshots(
                        compilation_started,
                        input_snapshots,
                    )?;
                    discovered.verify()?;
                    record_compiled();
                    if learned_enabled
                        && learned.record.is_none()
                        && source_is_in_workspace(&compilation)
                    {
                        record_learned_baseline(&compilation, &discovered);
                    }
                    prefix_linkers.require_unchanged()?;
                    if let Some(error) = &embedded_paths_failure {
                        bail!("it may hold a path that its key does not: {error:#}");
                    }
                    if let Some(error) = &debug_map_failure {
                        bail!("its debug map was not made relative: {error:#}");
                    }
                    // The action names a published result, and also a build
                    // script whose runs are cached under it. Nothing is looked
                    // up under any other private one, so an edited binary does
                    // not wait for the driver to be asked again.
                    if !private_outputs
                        || cargo_build_script_executable(&outputs, &invocation).is_some()
                    {
                        verify_driver_link(&compilation, driver_link_state.as_deref())?;
                    }
                    // An incremental artifact carries state from this checkout's edit
                    // history, so it is recorded as what the unit currently contains --
                    // which is how the next build notices the churn ended -- but never
                    // published for another checkout to restore. The literal key is
                    // enough for that, and it skips reading the outputs back.
                    let action = if private_outputs {
                        &candidates.literal
                    } else {
                        let state = if state_record_only {
                            Some(StateToAttach::RecordOnly { cwd_remapped })
                        } else {
                            learned
                                .directory
                                .as_deref()
                                .filter(|_| {
                                    (carry_state || (carry_baseline && cwd_remapped))
                                        && session::incremental_state_packing_requested()
                                })
                                .map(|directory| StateToAttach::Unit {
                                    directory,
                                    environment: &discovered.environment,
                                    cwd_remapped,
                                })
                        };
                        let (mappings, kind) = (&portable.mappings, unit_kind.as_deref());
                        if old_dwarf {
                            bail!("pre-existing split DWARF objects in unit output directory");
                        }
                        let (action, packed) =
                            publish_result(&candidates, &outputs, &output, mappings, state, kind)?;
                        packed_state = packed;
                        action
                    };
                    if private_outputs {
                        install_build_script_shim(&invocation, &outputs, &action.digest);
                    } else {
                        mark_host_outputs(&invocation, &arguments, &outputs, &action.digest);
                    }
                    // The flight prediction is only left behind a *published* result:
                    // an incremental artifact was withheld from the store, so a
                    // waiter restoring through its key could only miss.
                    record_prediction(
                        &compilation,
                        &action.digest,
                        &discovered,
                        &timing,
                        flight
                            .as_ref()
                            .filter(|_| !private_outputs)
                            .map(|flight| &flight.flight),
                        remote_claim.as_deref().filter(|_| !private_outputs),
                    );
                    Ok(compilation_action_diagnostic(&compilation, action).ok())
                })()
            };
        if let Some(packed) = packed_state
            && let Some(metadata) = &mut metadata
        {
            let shared = metadata.shared_state.get_or_insert_default();
            shared.packed_bytes = packed.packed_bytes;
            shared.pack_ns = packed.duration_ns;
        }
        match publication {
            Ok(diagnostic) => current_diagnostic = diagnostic,
            Err(error) if discard_modified_compiler_result(&outputs, &input_snapshots, &error) => {
                compiler_input_invalid = true;
            }
            Err(error) => match error.downcast_ref() {
                Some(reason @ BypassReason::AssembledFile(_)) => {
                    session::report_never_stored(invocation.crate_name(), reason);
                    discard_unit_hiding_state(&compilation);
                    // Refused before the publication compared the inputs that
                    // rustc does report.
                    compiler_input_invalid = validate_compiler_inputs(
                        &invocation,
                        &outputs,
                        &working_dir,
                        &portable,
                        compilation_started,
                        &input_snapshots,
                    )
                    .is_err_and(|error| {
                        discard_modified_compiler_result(&outputs, &input_snapshots, &error)
                    });
                }
                _ => session::report_unstored("result", &error),
            },
        }
    }
    if !compiler_input_invalid && let Some(objects) = objects.take() {
        objects.remove_superseded(&output.status);
    }
    session::check_disk_after_compile();
    session::record_compiler_invocation_with_metadata(
        recorded_outcome,
        Some(&timing.crate_name),
        timing.duration_ns,
        current_diagnostic,
        metadata,
    );
    if compiler_input_invalid {
        // The result was rejected because its inputs moved while rustc read
        // them, and its files are gone. When the output was forwarded live,
        // Cargo has already seen the metadata notification rustc printed on
        // standard error and may have started dependents against the .rmeta.
        // That is wasted work, not a wrong build:
        //
        // - This shim exits non-zero, so Cargo fails the unit, never writes
        //   its fingerprint, and stops scheduling. The unit and everything
        //   above it are dirty on the next build, whether or not a dependent
        //   managed to finish first.
        // - A dependent that did finish read a complete .rmeta: rustc prints
        //   the notification only after writing it. Its mbx entry is keyed on
        //   the content digest of that exact .rmeta, so the entry answers
        //   only a lookup that presents the same bytes again, for which it is
        //   the right answer. A dependent whose .rmeta was removed before it
        //   was hashed fails to publish instead.
        // - The rejected result itself is never stored, and no prediction or
        //   flight record is left behind pointing at it.
        //
        // The dependent's own input check has to tolerate one thing this
        // overlap makes visible: rustc hardlinks a finished .rmeta into its
        // incremental session directory as it exits, so the file a pipelined
        // dependent snapshotted changes its metadata token without changing a
        // byte. `snapshot_compiler_inputs` therefore snapshots artifacts by
        // content, which still rejects a rewritten one, and a replaced one
        // unless Cargo put an identical stored copy in its place.
        //
        // Holding the output back until here never changed any of that: the
        // notification travels on standard error, which this branch always
        // replayed. Without forwarding, keep doing so for the diagnostics.
        if !forwarded {
            let _ = replay_bytes(&[], &output.stderr);
        }
        Ok(ExitCode::FAILURE)
    } else {
        if learned_enabled && output.status.success() && !dep_info_saved {
            save_dep_info(&compilation, &outputs);
        }
        // Forwarded output already reached Cargo while rustc ran, so a
        // dependent could start against this crate's metadata before its code
        // generation and this publication finished. Otherwise it goes out now.
        if !forwarded {
            let _ = replay_output(&output);
        }
        Ok(exit_code(output.status))
    }
}

/// The errors rustc reports when it cannot put the objects of a crate together.
const OBJECT_FAILURES: [&str; 2] = ["linking with ", "failed to build archive"];

/// Whether a line of rustc's standard error may be about its incremental state:
/// what a crash or a panic prints, which is not JSON, or an error about the
/// objects, some of which come from the state.
fn may_report_state_failure(line: &[u8]) -> bool {
    let Ok(message) = serde_json::from_slice::<serde_json::Value>(line) else {
        return true;
    };
    match message["level"].as_str() {
        Some("error") => reports_object_failure(&message),
        Some(level) => level.starts_with("error:"),
        None => false,
    }
}

fn reports_object_failure(message: &serde_json::Value) -> bool {
    message["level"] == "error"
        && message["message"].as_str().is_some_and(|message| {
            OBJECT_FAILURES
                .iter()
                .any(|failure| message.starts_with(failure))
        })
}

/// Whether a compiler that started from `unit`'s state may have failed because
/// of that state, so that compiling again without it can succeed.
///
/// rustc trusts its state. When a file of it is damaged, or was written by a
/// compilation that rustc's own incremental support got wrong, it crashes or
/// hands the linker an object that cannot be read. An error in the crate is
/// neither, and compiling it twice would only delay the report.
fn state_failed_compiler(output: &Output, unit: &Path) -> bool {
    match output.status.code() {
        // rustc's exit code for a panic of its own.
        Some(101) => true,
        Some(1) => {
            output
                .stderr
                .split(|byte| *byte == b'\n')
                .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
                .any(|message| reports_object_failure(&message))
                && incremental::holds_damaged_object(unit)
        }
        _ => crashed(&output.status),
    }
}

/// Whether a process ended by its own fault, rather than being stopped.
#[cfg(unix)]
fn crashed(status: &std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt as _;

    matches!(
        status.signal(),
        Some(libc::SIGSEGV | libc::SIGBUS | libc::SIGILL | libc::SIGABRT)
    )
}

/// Whether a process ended by its own fault, rather than being stopped. Such an
/// exit code is an NTSTATUS error, as is the one for Ctrl+C.
#[cfg(windows)]
fn crashed(status: &std::process::ExitStatus) -> bool {
    const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;
    status
        .code()
        .map(i32::cast_unsigned)
        .is_some_and(|code| code >= 0xC000_0000 && code != STATUS_CONTROL_C_EXIT)
}

/// Remove the state that rustc failed with. Returns false when some of it is
/// still there, where another attempt would find it.
fn discard_failing_state(unit: &Path, crate_name: &str, status: &std::process::ExitStatus) -> bool {
    match incremental::remove_failing_sessions(unit) {
        Ok(()) => {
            session::report_shim_warning(STATE_FAILED_COMPILER_WARNING);
            session::report_shim_debug(&format!(
                "{crate_name} failed with incremental state ({status}); compiling it again without"
            ));
            true
        }
        Err(error) => {
            session::report_shim_debug(&format!(
                "incremental state that rustc failed with was kept: {error:#}"
            ));
            false
        }
    }
}

/// Do not rerun ordinary compiler errors or cancelled compilations. Most
/// macros preserve the underlying filesystem error in their diagnostic; Tauri
/// calls the same error a missing OUT_DIR, which we know was supplied.
fn shared_out_dir_write_failed(output: &Output) -> bool {
    if output.status.code() != Some(1) {
        return false;
    }
    for line in output.stderr.split(|byte| *byte == b'\n') {
        let Ok(diagnostic) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        if diagnostic["level"] != "error" {
            continue;
        }
        let message = diagnostic["message"].as_str().unwrap_or_default();
        if !diagnostic["code"].is_null() {
            continue;
        }
        let from_macro = diagnostic["spans"]
            .as_array()
            .is_some_and(|spans| spans.iter().any(|span| !span["expansion"].is_null()));
        let mentions_write_denial = [
            "Permission denied",
            "Access is denied",
            "Read-only file system",
        ]
        .iter()
        .any(|error| message.contains(error));
        let macro_panicked = matches!(
            message,
            "proc macro panicked" | "proc-macro derive panicked" | "custom attribute panicked"
        );
        if message == "OUT_DIR env var is not set, do you have a build script?"
            || (from_macro && mentions_write_denial)
            || (macro_panicked
                && diagnostic["children"].as_array().is_some_and(|children| {
                    children.iter().any(|child| {
                        child["level"] == "help"
                            && child["message"]
                                .as_str()
                                .and_then(|message| message.strip_prefix("message: "))
                                .is_some_and(panic_reports_write_denial)
                    })
                }))
        {
            // Other errors may be consequences of the macro not expanding.
            // If the single retry still fails, Cargo sees the original output.
            return true;
        }
    }
    false
}

/// A panic may format a filesystem error with Display or with Debug (as
/// Result::unwrap/expect do). Match the complete OS error at the end of the
/// payload, not a permission-related phrase in an otherwise arbitrary panic.
fn panic_reports_write_denial(payload: &str) -> bool {
    [
        "Permission denied (os error 13)",
        "Read-only file system (os error 30)",
        "Access is denied. (os error 5)",
        r#"Os { code: 13, kind: PermissionDenied, message: "Permission denied" }"#,
        r#"Os { code: 30, kind: ReadOnlyFilesystem, message: "Read-only file system" }"#,
        r#"Os { code: 5, kind: PermissionDenied, message: "Access is denied." }"#,
    ]
    .iter()
    .any(|error| {
        payload
            .strip_suffix(error)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(": "))
    })
}

/// Run the compiler and capture both of its streams, forwarding each line to
/// the shim's own stream the moment it arrives when `forward` is set.
///
/// Cargo learns that a crate's metadata is ready from an artifact notification
/// rustc prints on standard error, and starts the crate's dependents against
/// the `.rmeta` while code generation continues. Holding the output until the
/// process exits, as `Command::output` does, serializes that: no dependent can
/// start before this compilation ends and its result is published. The bytes
/// are still captured whole, because a cache entry stores them for replay on a
/// hit and a verification run compares them.
///
/// The remapping flags mbx appends make rustc spell some paths as placeholders
/// (`${out_dir}/gen.rs`). Cargo, and tools that read its diagnostics such as
/// trybuild, need the real path, so `mappings` translate the compiler's output
/// back before it is forwarded or returned. The cache normalizes it again when
/// it stores a result.
fn run_compiler(
    command: &mut Command,
    forward: bool,
    eligible: bool,
    mappings: &[PathMapping],
) -> std::io::Result<Output> {
    run_compiler_with(command, forward, Defer::Nothing, eligible, mappings)
}

/// Which lines of a forwarded compiler's output are held back for the caller,
/// which releases them with [`release_held`] once it knows whether another
/// attempt replaces this one. Artifact notifications always go out live, and
/// standard output is held whenever anything is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Defer {
    Nothing,
    /// Everything from the first line that may report a compiler failing over
    /// its incremental state. Diagnostics of the crate itself come before it.
    Failure,
    /// Every line.
    Diagnostics,
}

impl Defer {
    /// Whether holding back starts at `line`.
    fn starts_at(self, line: &[u8]) -> bool {
        match self {
            Self::Nothing => false,
            Self::Failure => may_report_state_failure(line),
            Self::Diagnostics => true,
        }
    }
}

/// What Cargo has already heard of an output that was held back.
enum Heard {
    Nothing,
    Notifications,
    /// These lines, which another attempt may have printed.
    Lines(Vec<u8>),
}

impl Heard {
    /// Whether an artifact was among it, when the output is `stderr`.
    fn an_artifact(&self, stderr: &[u8]) -> bool {
        match self {
            Self::Nothing => false,
            Self::Notifications => announces_artifact(stderr),
            Self::Lines(lines) => announces_artifact(lines),
        }
    }
}

/// A compilation that may be offered to a build server, when this process
/// can describe its compiler to one.
fn build_server_candidate(
    rustc: &OsStr,
    arguments: &[OsString],
    crate_name: &str,
) -> Option<crate::build_server::client::Candidate> {
    let cache_dir = crate::scheduler::pool()?.dir.parent()?;
    crate::build_server::client::Candidate::new(
        rustc,
        || {
            let identity = compiler_identity(rustc).ok()?;
            // A codegen backend or driver of this machine's own is not
            // something a server's toolchain can be checked for.
            if identity.driver.is_some() || identity.rustc_version.contains("mbx-codegen-backend:")
            {
                return None;
            }
            Some((identity.rustc_version.clone(), identity.host.clone()))
        },
        crate_name,
        arguments,
        cache_dir,
    )
}

/// Run a compilation on the build server that accepted it.
///
/// Its output is treated like a local compiler's whose diagnostics are held
/// back: artifact notifications reach Cargo as they arrive, when notifications
/// are forwarded at all, and the rest is returned for the caller to release.
fn run_compiler_remotely(
    accepted: crate::build_server::client::Accepted,
    request: &crate::build_server::client::Request<'_>,
    mappings: &[PathMapping],
) -> std::result::Result<(Output, u64), crate::build_server::client::Failure> {
    let forward = request.forward;
    let completed = accepted.run(request, &mut |source| {
        if forward {
            forward_stream_deferring(source, std::io::stderr(), mappings, Defer::Diagnostics)
        } else {
            let mut raw = Vec::new();
            source.read_to_end(&mut raw)?;
            Ok(OutputPaths::new(mappings).denormalize(&raw))
        }
    })?;
    #[cfg(unix)]
    let status = std::os::unix::process::ExitStatusExt::from_raw(0);
    #[cfg(windows)]
    let status = std::os::windows::process::ExitStatusExt::from_raw(0);
    Ok((
        Output {
            status,
            stdout: OutputPaths::new(mappings).denormalize(&completed.stdout),
            stderr: completed.stderr,
        },
        completed.cpu_ns,
    ))
}

fn run_compiler_with(
    command: &mut Command,
    forward: bool,
    defer: Defer,
    eligible: bool,
    mappings: &[PathMapping],
) -> std::io::Result<Output> {
    if !forward {
        let mut output = crate::supervision::output(command, eligible)?;
        if !mappings.is_empty() {
            let paths = OutputPaths::new(mappings);
            output.stdout = paths.denormalize(&output.stdout);
            output.stderr = paths.denormalize(&output.stderr);
        }
        return Ok(output);
    }
    let action = crate::supervision::prepare(command, eligible);
    run_compiler_deferring(
        command,
        std::io::stdout(),
        std::io::stderr(),
        action,
        mappings,
        defer,
    )
}

/// [`run_compiler`] with the forwarding destinations spelled out, so a test can
/// see what would have reached Cargo.
#[cfg(all(test, unix))]
fn run_compiler_forwarding(
    command: &mut Command,
    stdout_sink: impl Write + Send + 'static,
    stderr_sink: impl Write,
    action: Option<crate::supervision::Action>,
    mappings: &[PathMapping],
) -> std::io::Result<Output> {
    run_compiler_deferring(
        command,
        stdout_sink,
        stderr_sink,
        action,
        mappings,
        Defer::Nothing,
    )
}

fn run_compiler_deferring(
    command: &mut Command,
    stdout_sink: impl Write + Send + 'static,
    stderr_sink: impl Write,
    mut action: Option<crate::supervision::Action>,
    mappings: &[PathMapping],
    defer: Defer,
) -> std::io::Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    crate::scheduler::note_compiler_spawned(&child);
    if let Some(action) = &mut action {
        action.started();
    }
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    // Standard error carries the diagnostics and the notifications, so it is
    // read here; standard output is drained alongside so that neither pipe
    // can fill up and stall the compiler.
    let stdout_mappings = mappings.to_vec();
    // The caller releases or drops held standard output as a whole.
    let stdout_defer = match defer {
        Defer::Nothing => Defer::Nothing,
        Defer::Failure | Defer::Diagnostics => Defer::Diagnostics,
    };
    let stdout = std::thread::spawn(move || {
        forward_stream_deferring(stdout, stdout_sink, &stdout_mappings, stdout_defer)
    });
    let stderr = forward_stream_deferring(stderr, stderr_sink, mappings, defer);
    let status = child.wait()?;
    crate::scheduler::note_compiler_exited();
    let stdout = stdout
        .join()
        .map_err(|_| std::io::Error::other("the compiler's stdout reader panicked"))??;
    Ok(Output {
        status,
        stdout,
        stderr: stderr?,
    })
}

/// Copy a stream into a buffer, handing each line to `sink` as soon as it is
/// complete. A final line without a newline is forwarded when the stream ends.
///
/// Forwarding is best effort: once the sink fails, the rest of the stream is
/// still captured, because the compiler must be drained for it to finish and
/// its exit status is what decides the build.
#[cfg(test)]
fn forward_stream(source: impl Read, sink: impl Write) -> std::io::Result<Vec<u8>> {
    forward_stream_mapped(source, sink, &[])
}

/// Placeholders in compiler output, translated back into this checkout's paths.
///
/// A line of JSON carries the path inside a string, so a root such as
/// `C:\work\target` or one containing a quote has to be escaped the way the
/// string is, or the line stops parsing. Other lines are plain text.
struct OutputPaths<'a> {
    mappings: &'a [PathMapping],
}

impl<'a> OutputPaths<'a> {
    fn new(mappings: &'a [PathMapping]) -> Self {
        Self { mappings }
    }

    fn denormalize(&self, bytes: &[u8]) -> Vec<u8> {
        if self.mappings.is_empty() {
            return bytes.to_vec();
        }
        let mut text = Vec::with_capacity(bytes.len());
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            if line.trim_ascii_start().first() == Some(&b'{') {
                text.extend(denormalize_output_json(line, self.mappings));
            } else {
                text.extend(denormalize_output_text(line, self.mappings));
            }
        }
        text
    }
}

/// [`forward_stream`] that rewrites placeholders in each line into real paths
/// first, so what is forwarded and what is captured agree.
#[cfg(test)]
fn forward_stream_mapped(
    source: impl Read,
    sink: impl Write,
    mappings: &[PathMapping],
) -> std::io::Result<Vec<u8>> {
    forward_stream_deferring(source, sink, mappings, Defer::Nothing)
}

/// [`forward_stream_mapped`] that leaves the lines `defer` holds back captured
/// but unforwarded.
fn forward_stream_deferring(
    source: impl Read,
    mut sink: impl Write,
    mappings: &[PathMapping],
    defer: Defer,
) -> std::io::Result<Vec<u8>> {
    let mut reader = BufReader::new(source);
    let mut captured = Vec::new();
    let mut forwarding = true;
    let mut holding = false;
    let mut line = Vec::new();
    let paths = OutputPaths::new(mappings);
    loop {
        let start = captured.len();
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        captured.extend_from_slice(&paths.denormalize(&line));
        holding = holding || defer.starts_at(&captured[start..]);
        if forwarding && (!holding || is_artifact_notification(&captured[start..])) {
            forwarding = sink
                .write_all(&crate::out_dir::for_display(&captured[start..]))
                .and_then(|()| sink.flush())
                .is_ok();
        }
    }
    Ok(captured)
}

/// Whether publication failed because the compiler's inputs moved underneath it.
///
/// Other publication failures only prevent caching: rustc's local result is
/// still valid and Cargo can use it. A content change or an overlap proved by
/// a pre-compilation file snapshot instead means the artifact cannot be
/// trusted. A timestamp-only overlap remains a conservative cache bypass: it
/// is not reliable enough across skewed filesystem clocks to fail the build.
fn compiler_input_was_modified(
    error: &jdx_err::Report,
    input_snapshots: &std::io::Result<BTreeMap<PathBuf, FileSnapshot>>,
) -> bool {
    match error.downcast_ref::<BypassReason>() {
        Some(BypassReason::InputChanged(_) | BypassReason::BuildScriptInputsChanged(_)) => true,
        Some(BypassReason::InputModifiedDuringCompilation(path)) => input_snapshots
            .as_ref()
            .ok()
            .and_then(|snapshots| snapshots.get(path))
            .is_some_and(FileSnapshot::proves_content_change),
        _ => false,
    }
}

/// Reject and remove a successful compiler result whose inputs changed while it ran.
fn discard_modified_compiler_result(
    outputs: &RustcOutputs,
    input_snapshots: &std::io::Result<BTreeMap<PathBuf, FileSnapshot>>,
    error: &jdx_err::Report,
) -> bool {
    if !compiler_input_was_modified(error, input_snapshots) {
        return false;
    }
    discard_compiler_result(outputs, error);
    true
}

/// Remove a successful compiler result and say why.
fn discard_compiler_result(outputs: &RustcOutputs, error: &jdx_err::Report) {
    if let Err(discard_error) = discard_compiler_outputs(outputs) {
        session::report_shim_warning(&format!(
            "some invalid compiler outputs could not be removed: {discard_error:#}"
        ));
    }
    session::report_shim_error(&format!("compilation result was discarded: {error:#}"));
}

fn validate_compiler_inputs(
    invocation: &RustcInvocation,
    outputs: &RustcOutputs,
    working_dir: &Path,
    portable: &Portable,
    compilation_started: SystemTime,
    input_snapshots: &std::io::Result<BTreeMap<PathBuf, FileSnapshot>>,
) -> Result<()> {
    validate_inputs(
        invocation,
        outputs,
        working_dir,
        portable,
        Some(compilation_started),
        input_snapshots,
    )
}

/// [`validate_compiler_inputs`] for a compilation that may write inputs of
/// its own: only inputs with a pre-compile snapshot are judged.
fn validate_snapshotted_inputs(
    invocation: &RustcInvocation,
    outputs: &RustcOutputs,
    working_dir: &Path,
    portable: &Portable,
    input_snapshots: &std::io::Result<BTreeMap<PathBuf, FileSnapshot>>,
) -> Result<()> {
    validate_inputs(
        invocation,
        outputs,
        working_dir,
        portable,
        None,
        input_snapshots,
    )
}

fn validate_inputs(
    invocation: &RustcInvocation,
    outputs: &RustcOutputs,
    working_dir: &Path,
    portable: &Portable,
    compilation_started: Option<SystemTime>,
    input_snapshots: &std::io::Result<BTreeMap<PathBuf, FileSnapshot>>,
) -> Result<()> {
    let input_snapshots = input_snapshots
        .as_ref()
        .map_err(|error| jdx_err::err!(error.to_string()))?;
    let dep_info = RustcDepInfo::read(&outputs.dep_info)?;
    let discovered = invocation.discover_inputs_with_mappings(
        &dep_info,
        working_dir,
        &portable.mappings,
        session::file_digest_cache(),
    )?;
    match compilation_started {
        Some(started) => {
            discovered.verify_not_modified_since_with_snapshots(started, input_snapshots)?;
        }
        None => discovered.verify_snapshots_unchanged(input_snapshots)?,
    }
    discovered.verify()?;
    Ok(())
}

/// Remove an invalid compiler result before Cargo can consume or fingerprint it.
fn discard_compiler_outputs(outputs: &RustcOutputs) -> Result<()> {
    let mut failures = Vec::new();
    for path in outputs
        .files
        .iter()
        .chain(std::iter::once(&outputs.dep_info))
    {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => failures.push(format!("{}: {error}", path.display())),
        }
    }
    if !failures.is_empty() {
        bail!("{}", failures.join("; "));
    }
    Ok(())
}

/// The arguments rustc effectively sees, with `@argfile` contents inline, for
/// reading code-generation settings out of.
fn profile_arguments(arguments: &[OsString]) -> Vec<OsString> {
    RustcInvocation::expand_arguments(arguments).unwrap_or_else(|_| arguments.to_vec())
}

/// `wrapper_argument` is set only when `rustc` is clippy-driver, which is
/// handed the real rustc and compiles in its own process.
fn compiler_demand(
    name: &str,
    links: bool,
    rustc: &OsStr,
    arguments: &[OsString],
    incremental_directory: Option<&Path>,
    wrapper_argument: Option<&OsStr>,
) -> (crate::scheduler::Demand, Option<OsString>) {
    let flag = incremental_directory.map(private_incremental_flag);
    let demand = crate::scheduler::Demand::new(name, links).with_compiler_execution(
        &profile_arguments(arguments),
        flag.as_deref(),
        session::compiler_runs_through_wrapper(rustc),
        wrapper_argument.is_some(),
    );
    (demand, flag)
}

/// Compile a build script whose native link cannot be action-cached, then
/// install the execution-cache launcher keyed by its compilation action.
fn compile_execution_only_build_script(
    rustc: &OsStr,
    wrapper_argument: Option<&OsStr>,
    arguments: &[OsString],
    working_dir: &Path,
    invocation: &RustcInvocation,
    outputs: &RustcOutputs,
    portable: &Portable,
) -> Result<ExitCode> {
    let prefix_linkers = crate::linker::PrefixWatch::start(invocation.driver_prefixes());
    let compiler_files = compiler_files(rustc, working_dir, invocation);
    // Asked before the link where the driver selects the linker, so that the
    // answer can be compared with one from after it.
    let driver_link = (!matches!(driver_link_mode(invocation, rustc), Ok(None)))
        .then(|| linker_for(invocation, rustc));
    let (demand, _) = compiler_demand(
        invocation.crate_name(),
        true,
        rustc,
        arguments,
        None,
        wrapper_argument,
    );
    let permit = crate::scheduler::pool().and_then(|pool| pool.admit(&demand));
    let required_inputs = invocation.required_inputs_in(working_dir);
    let source = working_dir.join(invocation.source());
    let input_snapshots = crate::util::snapshot_compiler_inputs(
        required_inputs.iter().map(PathBuf::as_path),
        Some(&source),
    );
    let compilation_started = SystemTime::now();
    let started = Instant::now();
    let forwarded = session::forward_compiler_notifications_requested();
    let mut command = compiler_command(rustc, wrapper_argument);
    command.args(arguments).current_dir(working_dir);
    if let Some(permit) = &permit {
        permit.mark_held(&mut command);
    }
    crate::materialize::clear_linked_outputs(
        outputs
            .files
            .iter()
            .chain(std::iter::once(&outputs.dep_info))
            .map(PathBuf::as_path),
    );
    let objects = crate::object_cleanup::ObjectSnapshot::before_compiling(
        &profile_arguments(arguments),
        working_dir,
    );
    let run = crate::scheduler::CompilerRun::start();
    let output = run_compiler(&mut command, forwarded, false, &portable.mappings)
        .wrap_err("failed to execute rustc")?;
    let run = run.finish();
    let own_permit = permit.is_some();
    crate::scheduler::record_compiler_memory(&demand, &output.status);
    drop(permit);
    crate::scheduler::record_compiler_cpu(&demand, &output.status, run, own_permit);
    session::record_compiler_invocation_with_metadata(
        "bypass",
        Some(invocation.crate_name()),
        started.elapsed().as_nanos().try_into().unwrap_or(u64::MAX),
        None,
        Some(CompileMetadata {
            unit_kind: compiler_unit_kind(arguments, invocation.crate_name()),
            ..Default::default()
        }),
    );
    if output.status.success()
        && let Err(error) = validate_compiler_inputs(
            invocation,
            outputs,
            working_dir,
            portable,
            compilation_started,
            &input_snapshots,
        )
    {
        if discard_modified_compiler_result(outputs, &input_snapshots, &error) {
            if !forwarded {
                let _ = replay_bytes(&[], &output.stderr);
            }
            session::check_disk_after_compile();
            return Ok(ExitCode::FAILURE);
        }
        session::report_shim_warning(&format!(
            "build-script inputs were not validated: {error:#}"
        ));
    }
    // A discarded result returned above, keeping the earlier objects.
    if let Some(objects) = objects {
        objects.remove_superseded(&output.status);
    }
    if output.status.success()
        && let Some(executable) = cargo_build_script_executable(outputs, invocation)
    {
        let installed = (|| -> Result<()> {
            // Prefer the modeled compilation action. Unlike linked executable
            // bytes on Windows, this is reproducible across equivalent
            // checkouts while still naming every compiler, source,
            // environment, and linker input that can affect the program. If
            // this host's native link cannot be modeled, exact bytes remain a
            // conservative local fallback.
            let modeled = (|| -> Result<CacheDigest> {
                let (linker, driver_link_state) = match driver_link {
                    Some(described) => described?,
                    None => linker_for(invocation, rustc)?,
                };
                let compilation = Compilation {
                    rustc,
                    arguments,
                    invocation,
                    working_dir,
                    portable,
                    linker,
                    incremental_state: None,
                    invocation_digest: std::cell::OnceCell::new(),
                    compiler_files: compiler_files?,
                    missed: Default::default(),
                };
                // The linker may be identified after it ran, so it has to be
                // the one that was there before.
                prefix_linkers.require_unchanged()?;
                verify_driver_link(&compilation, driver_link_state.as_deref())?;
                let action = action_from_current_dep_info(&compilation, &outputs.dep_info)?
                    .0
                    .literal
                    .digest;
                // After the key, which hashes those files itself.
                verify_compiler_files(&compilation)?;
                Ok(action)
            })();
            // Cargo's extra-filename disambiguator distinguishes package units
            // but can vary across equivalent Windows checkouts. The modeled
            // action already contains Cargo's compilation metadata; retain the
            // output name only for the conservative exact-byte fallback, where
            // portability has already been surrendered.
            let output_name = executable
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or_else(|| jdx_err::err!("build-script output name is not UTF-8"))?;
            let binary = match modeled {
                Ok(action) => action,
                Err(_) => {
                    let digest = CacheDigest::blake3_file(executable)
                        .wrap_err("failed to identify the build-script binary")?;
                    CacheDigest::blake3(&canonical_json(&BuildScriptBinaryIdentity {
                        digest: &digest,
                        kind: "build-script-binary",
                        output_name,
                        version: 1,
                    })?)
                }
            };
            crate::build_script::install(executable, &binary)
        })();
        if let Err(error) = installed {
            session::report_shim_warning(&format!(
                "build-script shim was not installed: {error:#}"
            ));
        }
    }
    session::check_disk_after_compile();
    if !forwarded {
        let _ = replay_output(&output);
    }
    Ok(exit_code(output.status))
}

/// Whether rustc could load this invocation's bare `--target` name from a
/// custom target specification instead of a built-in target.
///
/// rustc tries its built-in targets first, then `<dir>/<NAME>.json` under each
/// `RUST_TARGET_PATH` directory, then `lib/rustlib/<NAME>/target.json` in the
/// sysroot. A specification found in either place chooses its own
/// static-library file names, so the parser is told not to guess them. A
/// `--target` that is already a path is the parser's own case.
///
/// The sysroot is `--sysroot` when given. Otherwise it is the directory above
/// the compiler's `bin` when that holds a `lib/rustlib`, which is what a
/// toolchain's own rustc sits in; a compiler laid out any other way, such as
/// a rustup proxy at `~/.cargo/bin/rustc`, is asked for its sysroot.
fn custom_target_may_resolve(rustc: &OsStr, arguments: &[OsString]) -> bool {
    let target = flag_value(arguments, "--target");
    let sysroot = flag_value(arguments, "--sysroot").map(PathBuf::from);
    // A name that cannot be proven built in is reported as possibly custom and
    // `-l static` bypasses: the only job of this check is to never guess a
    // file name rustc would not use.
    named_target(
        rustc,
        target.as_deref(),
        sysroot.as_deref(),
        std::env::var_os("RUST_TARGET_PATH").as_deref(),
    ) != NamedTarget::BuiltIn
}

/// What a `--target` name stands for; see [`custom_target_may_resolve`].
#[derive(Debug, PartialEq, Eq)]
enum NamedTarget {
    /// No specification file has the name, or no bare name was given.
    BuiltIn,
    /// The file rustc reads unless the name is one of its built-in targets.
    Specification(PathBuf),
    /// There is no sysroot to look in.
    Unknown,
}

fn named_target(
    rustc: &OsStr,
    target: Option<&str>,
    sysroot: Option<&Path>,
    target_path: Option<&OsStr>,
) -> NamedTarget {
    let Some(target) =
        target.filter(|target| !target.ends_with(".json") && !target.contains(['/', '\\']))
    else {
        return NamedTarget::BuiltIn;
    };
    if let Some(path) = target_path_specification(target, target_path) {
        return NamedTarget::Specification(path);
    }
    let Some(sysroot) = sysroot
        .map(Path::to_path_buf)
        .or_else(|| compiler_sysroot(rustc))
    else {
        return NamedTarget::Unknown;
    };
    let path = sysroot.join("lib/rustlib").join(target).join("target.json");
    if path.is_file() {
        NamedTarget::Specification(path)
    } else {
        NamedTarget::BuiltIn
    }
}

/// The specification `RUST_TARGET_PATH` has for a target name. It comes before
/// one in the sysroot.
pub(crate) fn target_path_specification(
    target: &str,
    target_path: Option<&OsStr>,
) -> Option<PathBuf> {
    std::env::split_paths(target_path?)
        .map(|directory| directory.join(format!("{target}.json")))
        .find(|path| path.is_file())
}

/// The sysroot of the compiler the shim was handed. See
/// [`custom_target_may_resolve`] for the order.
///
/// A compiler whose layout does not show its sysroot is asked for it. That
/// is a rustup proxy at `~/.cargo/bin/rustc`, or any compiler installed
/// apart from its libraries; rustup's own `cargo` puts the toolchain's real
/// `rustc` first on `PATH`, so the usual build never gets here.
pub(crate) fn compiler_sysroot(rustc: &OsStr) -> Option<PathBuf> {
    if let Ok(executable) = resolve_executable(rustc)
        && let Some(root) = toolchain_root(&executable)
    {
        return Some(root.to_path_buf());
    }
    // Several steps of one compilation ask, all about one compiler.
    static ANSWER: OnceLock<(OsString, Option<PathBuf>)> = OnceLock::new();
    if let Some((known, sysroot)) = ANSWER.get()
        && known.as_os_str() == rustc
    {
        return sysroot.clone();
    }
    let sysroot = Command::new(rustc)
        .args(["--print", "sysroot"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()));
    let _ = ANSWER.set((rustc.to_os_string(), sysroot.clone()));
    sysroot
}

/// The sysroot of a tool that sits in a toolchain's own `bin`.
pub(crate) fn toolchain_root(executable: &Path) -> Option<&Path> {
    executable
        .parent()
        .and_then(Path::parent)
        .filter(|root| root.join("lib/rustlib").is_dir())
}

/// The value of `--flag=VALUE` or `--flag VALUE`, whichever comes first.
pub(crate) fn flag_value(arguments: &[OsString], flag: &str) -> Option<String> {
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if argument == flag {
            return arguments.next()?.to_str().map(str::to_string);
        }
        // A non-UTF-8 argument is skipped, not the end of the scan: the
        // parser refuses the invocation for it later, and the target must
        // still be found so that refusal is the only reason it bypasses.
        if let Some(value) = argument
            .to_str()
            .and_then(|argument| argument.strip_prefix(flag))
            .and_then(|value| value.strip_prefix('='))
        {
            return Some(value.to_string());
        }
    }
    None
}

fn compiler_command(rustc: &OsStr, wrapper_argument: Option<&OsStr>) -> Command {
    let mut command = Command::new(rustc);
    if let Some(argument) = wrapper_argument {
        command.arg(argument);
    }
    command
}

/// The executable Cargo will run as a build script, when this compilation
/// produced one; see [`session::is_cargo_build_script`].
fn cargo_build_script_executable<'a>(
    outputs: &'a RustcOutputs,
    invocation: &RustcInvocation,
) -> Option<&'a Path> {
    outputs
        .build_script_executable(invocation.crate_name())
        .filter(|_| session::is_cargo_build_script(invocation.crate_name()))
}

/// Cargo moves a long command line into a response file, the crate type with it.
fn compiles_a_proc_macro(arguments: &[OsString], crate_name: &str) -> bool {
    compiler_unit_kind(&profile_arguments(arguments), crate_name).as_deref() == Some("proc-macro")
}

/// Leave what later keys need beside a host unit's outputs, once they are in
/// place: a build script gets its execution shim, and a proc macro the record
/// its dependents are keyed by.
fn mark_host_outputs(
    invocation: &RustcInvocation,
    arguments: &[OsString],
    outputs: &RustcOutputs,
    action: &CacheDigest,
) {
    install_build_script_shim(invocation, outputs, action);
    record_proc_macro(invocation, arguments, outputs, action);
}

/// Leave a proc macro the record its dependents are keyed by.
fn record_proc_macro(
    invocation: &RustcInvocation,
    arguments: &[OsString],
    outputs: &RustcOutputs,
    action: &CacheDigest,
) {
    if compiles_a_proc_macro(arguments, invocation.crate_name())
        && let Err(error) = crate::proc_macro_identity::record(outputs, action)
    {
        session::report_shim_warning(&format!("proc macro was not recorded: {error:#}"));
    }
}

fn install_build_script_shim(
    invocation: &RustcInvocation,
    outputs: &RustcOutputs,
    binary_action: &CacheDigest,
) {
    if !session::build_script_execution_requested() {
        return;
    }
    let Some(executable) = cargo_build_script_executable(outputs, invocation) else {
        return;
    };
    if let Err(error) = crate::build_script::install(executable, binary_action) {
        session::report_shim_warning(&format!("build-script shim was not installed: {error:#}"));
    }
}

/// Decide whether a missed compilation should carry its own incremental state.
///
/// The comparison is against this crate's own sources, not against its action
/// key: a key also hashes the artifacts the crate links against, so a rebuilt
/// dependency changes it without anybody having touched this crate. Watching
/// the key would send the whole cone above any rebuilt crate hot, including
/// the cone above a dependency that was rebuilt normally and published, whose
/// dependents can publish results other checkouts will restore.
///
/// Unchanged sources are therefore never churn, however the compilation got
/// here. A miss on them means something else lost the result -- a wiped target
/// directory, a first build in this checkout -- and recompiling normally
/// republishes it for everyone. The one exception is decided by the caller:
/// a crate linking an artifact that was itself kept private, see
/// [`links_private_artifact`].
fn learned_plan(
    recorded: Option<&ChurnState>,
    sources: &CacheDigest,
    enabled: bool,
    threshold: u32,
) -> LearnedPlan {
    let streak = match recorded {
        Some(recorded) if recorded.sources == sources.key() => 0,
        // Capped at the threshold: the streak is a state, not a tally, and
        // letting it climb would only delay noticing that the churn stopped.
        Some(recorded) => recorded.streak.saturating_add(1).min(threshold),
        None => 0,
    };
    LearnedPlan {
        hot: enabled && streak >= threshold,
        state_refused: false,
        streak,
        directory: None,
        incremental_state: None,
        record: None,
    }
}

fn incremental_unit_path(unit: &CacheDigest) -> Option<PathBuf> {
    Some(incremental_root()?.join(unit.key().get(..16)?))
}

fn incremental_unit_identity(compilation: &Compilation<'_>) -> Result<CacheDigest> {
    Ok(current_incremental_generation(
        &compilation.invocation_digest()?,
    ))
}

/// The generation private incremental state is named under.
///
/// State an older mbx left may hold a session seeded from another checkout
/// while that checkout's rustc was rewriting it, which links rlibs with
/// undefined symbols. A build that passed `-Zremap-cwd-prefix` itself kept the
/// same invocation digest, so naming state under a new generation is what
/// keeps every checkout from reusing it. Collection removes the old units.
fn current_incremental_generation(invocation: &CacheDigest) -> CacheDigest {
    CacheDigest::blake3(
        format!("{}\0{}", invocation.key(), incremental::STATE_GENERATION).as_bytes(),
    )
}

/// Whether a unit planned for private incremental state is looked up first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LookupFirst {
    /// Keep the plan: compile with private state without a lookup.
    No,
    /// A learned unit whose sources may have returned to content the cache
    /// holds. A miss keeps its outputs private, as before.
    Learned,
    /// Shared incremental state, the `shared_incremental` setting. The unit
    /// is looked up under a key naming the state generation; a miss compiles
    /// with private state, starting from the state the previous result
    /// carried if the unit has none, and is then stored under that key with
    /// its state attached.
    EagerPublish,
    /// A workspace unit's baseline in a learned build: looked up under the
    /// same key, compiled with private state on a miss and stored under that
    /// key. Its state stays in this checkout, and none is fetched or attached,
    /// unless `shared_incremental_any_path` makes it fit every checkout.
    Baseline,
}

/// Decide [`LookupFirst`] for a unit whose plan is already made.
///
/// A unit consuming a private artifact can never be described by a shared
/// key, and verification never carries incremental state, so neither looks up
/// here. Eager mode skips the lookup unless it shares its state.
#[allow(clippy::too_many_arguments)]
fn lookup_before_private_state(
    verify: bool,
    private_inputs: bool,
    eager_requested: bool,
    shared_incremental: bool,
    baseline: bool,
    engaged: bool,
    learned_record: bool,
    dep_info_exists: bool,
) -> LookupFirst {
    if verify || private_inputs || !engaged {
        LookupFirst::No
    } else if eager_requested {
        if shared_incremental {
            LookupFirst::EagerPublish
        } else {
            LookupFirst::No
        }
    } else if baseline {
        LookupFirst::Baseline
    } else if learned_record && dep_info_exists {
        LookupFirst::Learned
    } else {
        LookupFirst::No
    }
}

/// Why a compilation that ran without a lookup had none, for its event row.
///
/// The first decision in wrapper order wins. Private inputs and eager state are
/// settled before any lookup. A key that cannot be shared is found while
/// trying the current dep-info, which only happens when no private state was
/// engaged yet, so it outranks the private state planned for it afterwards;
/// otherwise engaged state means a hot unit skipped the lookup. A prediction
/// that failed is told apart from one that was never there.
fn classify_skip_reason(
    unconsulted: bool,
    private: bool,
    engaged: bool,
    eager: bool,
    unshareable: bool,
    prediction_missing: bool,
    prediction_error: bool,
) -> Option<&'static str> {
    if !unconsulted {
        None
    } else if private {
        Some("private-dependency")
    } else if engaged && eager {
        Some("eager")
    } else if unshareable {
        Some("unshareable-key")
    } else if engaged {
        Some("hot-reuse")
    } else if prediction_error {
        Some("prediction-error")
    } else if prediction_missing {
        Some("no-prediction")
    } else {
        Some("other")
    }
}

fn cold_state(reason: &str) -> IncrementalState {
    IncrementalState {
        source: "cold".into(),
        reason: Some(reason.into()),
    }
}

/// Whether a compiler may start from the state in `directory`, once its saved
/// metadata has been given the current time
/// (see [`incremental::freshen_saved_metadata`]).
///
/// State whose metadata keeps its old time is removed, since the compiler could
/// produce an `.rmeta` from it that is older than dependents built against
/// another one. When it cannot be removed either, the compiler must not be given
/// the directory.
pub(crate) fn state_is_usable(directory: &Path) -> bool {
    if !incremental::holds_finished_session(directory) {
        return true;
    }
    let Err(error) = incremental::freshen_saved_metadata(directory) else {
        return true;
    };
    session::report_shim_debug(&format!(
        "incremental state is discarded because its metadata kept an old time: {error:#}"
    ));
    match incremental::remove_finished_sessions(directory) {
        Ok(()) => true,
        Err(error) => {
            session::report_shim_debug(&format!(
                "compiling without incremental state, which could not be removed: {error:#}"
            ));
            false
        }
    }
}

/// The state a compiler finds in `directory` as it starts, given what `planned`
/// found before it waited for its turn: a collection may have emptied the unit
/// since, or another build filled it.
///
/// An empty start is recorded, so that the next compiler to find the directory
/// empty knows this one saved no state.
pub(crate) fn state_at_launch(
    directory: Option<&Path>,
    planned: Option<IncrementalState>,
) -> Option<IncrementalState> {
    let Some(directory) = directory else {
        return planned;
    };
    if incremental::holds_finished_session(directory) {
        return Some(
            planned
                .filter(|state| state.source != "cold")
                .unwrap_or_else(existing_state),
        );
    }
    let state = cold_state(incremental::empty_reason(directory));
    incremental::mark_started_empty(directory);
    Some(state)
}

fn existing_state() -> IncrementalState {
    IncrementalState {
        source: "existing".into(),
        reason: None,
    }
}

/// Where one unit keeps its incremental state, and where that state came from
/// for the compilation's event row.
///
/// A session gives it a persistent per-checkout root outside Cargo's target
/// directory. A standalone shim falls back to its target directory when one is
/// available, and compiles normally when it has nowhere to put state.
///
fn incremental_directory_with_state(
    invocation: &CacheDigest,
    crate_name: &str,
) -> (Option<PathBuf>, Option<IncrementalState>) {
    let Some(root) = incremental_root() else {
        return (None, None);
    };
    let key = invocation.key();
    let Some(shard) = key.get(..16) else {
        return (None, None);
    };
    let directory = root.join(shard);
    // A directory without a finished rustc session gives rustc nothing to
    // start from, so report an empty start, and why it is empty.
    let state = if incremental::holds_finished_session(&directory) {
        existing_state()
    } else {
        cold_state(incremental::empty_reason(&directory))
    };
    match std::fs::create_dir_all(&directory) {
        Ok(()) => (Some(directory), Some(state)),
        Err(error) => {
            session::report_shim_warning(&format!(
                "incremental state was not prepared for {crate_name}: {error:#}"
            ));
            (None, None)
        }
    }
}

pub(crate) fn private_incremental_flag(directory: &Path) -> OsString {
    let mut flag = OsString::from("-Cincremental=");
    flag.push(directory);
    flag
}

/// Whether mbx may add incremental state to this rustc invocation.
///
/// rustc runs local ThinLTO above opt-level 0 when LTO is unset and there are
/// multiple codegen units. Before rustc 1.100 it rewrote files of the previous,
/// finished incremental session in place, so a build interrupted partway could
/// leave state whose rlibs do not link. This includes opt-level 1.
/// `-C lto=n|no|off|false` and `codegen-units=1` avoid this mode.
/// `fresh_sessions` says the compiler builds each session directory from
/// scratch (see [`release_builds_sessions_from_scratch`]), which removes the
/// restriction at opt-level 1, the level of a development profile. Higher
/// levels keep it.
///
/// Linker-plugin LTO is refused too: rustc then writes LLVM bitcode for the
/// linker to optimize, a mode never tested with private state.
fn mbx_incremental_is_safe(arguments: &[OsString], fresh_sessions: bool) -> bool {
    mbx_incremental_unsafe_reason(arguments, fresh_sessions).is_none()
}

/// Whether rustc builds a program or test, which nothing compiles against. A
/// library's metadata names its generated sources, and with a tree's digest in
/// those names its dependents would miss whenever any generated file changed.
///
/// For a test or benchmark with `harness = false` Cargo passes `--cfg test` and
/// no crate type, which rustc takes to mean a program.
fn compiles_a_program(arguments: &[OsString]) -> bool {
    let names_crate_type = arguments.iter().any(|argument| {
        argument
            .to_str()
            .is_some_and(|argument| argument.starts_with("--crate-type"))
    });
    session::compiles_only_a_binary(arguments)
        || arguments.iter().any(|argument| argument == "--test")
        || (!names_crate_type
            && arguments
                .windows(2)
                .any(|pair| pair[0] == "--cfg" && pair[1] == "test"))
}

/// The files a compilation read, by its dep-info, or `None` without a readable
/// one.
fn compiled_files(dep_info: &Path, working_dir: &Path) -> Option<Vec<PathBuf>> {
    let dep_info = RustcDepInfo::read(&working_dir.join(dep_info)).ok()?;
    Some(
        dep_info
            .files
            .iter()
            .map(|file| working_dir.join(file))
            .collect(),
    )
}

/// Whether `matches` holds for the files a finished compilation read, or may:
/// a list that cannot be read counts. Without one, a compilation that failed
/// stopped before it generated any code, since rustc writes the list first.
fn compiled_from_any(
    dep_info: &Path,
    working_dir: &Path,
    succeeded: bool,
    matches: impl FnOnce(&[PathBuf]) -> bool,
) -> bool {
    match compiled_files(dep_info, working_dir) {
        Some(files) => matches(&files),
        None => {
            succeeded
                || !std::fs::symlink_metadata(dep_info)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        }
    }
}

/// Whether incremental state could keep what a file held that this unit
/// assembles, going by its last dep-info or, without one, by the Rust files
/// beside its source. [`compiled_from_any`] is asked again once it compiled.
fn state_would_hide_a_file(compilation: &Compilation<'_>) -> bool {
    let listed = compilation
        .invocation
        .outputs(compilation.working_dir)
        .ok()
        .and_then(|outputs| compiled_files(&outputs.dep_info, compilation.working_dir));
    let source = compilation
        .working_dir
        .join(compilation.invocation.source());
    listed_or_beside(listed, &source)
}

/// Refuse to cache a crate that may assemble a file, since its key cannot name
/// one that rustc does not report. A crate Cargo downloaded does not change
/// under its version, and neither do the files it brings, so it is cached
/// unless it has a build script, which could generate the file or point to one.
fn refuse_untracked_assembly<'a>(
    source: &Path,
    files: impl Iterator<Item = &'a Path> + Clone,
) -> Result<(), BypassReason> {
    if std::env::var_os("OUT_DIR").is_none() && crate::sqlx::is_published(source) {
        return Ok(());
    }
    match crate::out_dir::untracked_assembly(files) {
        Some(file) => Err(BypassReason::AssembledFile(file.to_path_buf())),
        None => Ok(()),
    }
}

fn listed_or_beside(listed: Option<Vec<PathBuf>>, source: &Path) -> bool {
    match listed {
        Some(files) => crate::out_dir::assembles_an_untracked_file(&files),
        None => crate::out_dir::may_assemble_an_untracked_file(source),
    }
}

/// Remove state no compilation is going to use, which an older mbx may have
/// left, so that none starts from it after the unit stops assembling a file.
/// The result of this compilation is right even when the state stays, so that
/// is only warned about.
fn discard_hiding_state(directory: &Path) {
    if let Err(error) = incremental::remove_finished_sessions(directory) {
        session::report_shim_warning(&format!(
            "incremental state that may hide a changed file was kept: {error:#}"
        ));
    }
}

/// [`discard_hiding_state`] of a unit that was refused without a
/// [`LearnedPlan`] that looked at its state.
fn discard_unit_hiding_state(compilation: &Compilation<'_>) {
    if let Some(directory) = incremental_unit_identity(compilation)
        .ok()
        .and_then(|unit| incremental_unit_path(&unit))
    {
        discard_hiding_state(&directory);
    }
}

/// Where a bypassed unit's dep-info is, by the names Cargo gives its outputs.
fn bypassed_dep_info(arguments: &[OsString], working_dir: &Path) -> Option<PathBuf> {
    let crate_name = session::crate_name_argument(arguments)?;
    let extra = crate::unit_graph::codegen_options(arguments)
        .filter_map(|option| option.split_once('='))
        .filter(|(name, _)| {
            crate::unit_graph::codegen_option_name(name).as_ref() == "extra-filename"
        })
        .last()
        .map_or("", |(_, value)| value);
    let out_dir = working_dir.join(flag_value(arguments, "--out-dir")?);
    Some(out_dir.join(format!("{crate_name}{extra}.d")))
}

/// Remove the state in `directory` if the bypassed unit that just compiled with
/// it assembles a file, which only its dep-info can tell for certain. Fails when
/// that state could not be removed: a later compilation that no dep-info is left
/// for might start from it, so this one must not pass for finished.
pub(crate) fn forget_bypassed_state_that_hides_a_file(
    directory: &Path,
    arguments: &[OsString],
    succeeded: bool,
) -> Result<()> {
    let Ok(working_dir) = std::env::current_dir() else {
        return Ok(());
    };
    if bypassed_dep_info(arguments, &working_dir).is_some_and(|dep_info| {
        compiled_from_any(
            &dep_info,
            &working_dir,
            succeeded,
            crate::out_dir::assembles_an_untracked_file,
        )
    }) {
        incremental::remove_finished_sessions(directory)
            .wrap_err("incremental state that may hide a changed file was kept")?;
    }
    Ok(())
}

/// Whether this compiler builds every incremental session directory from
/// scratch, reading the previous one and never writing to it. An unknown
/// compiler is assumed not to.
fn compiler_builds_sessions_from_scratch(rustc: &OsStr) -> bool {
    compiler_identity(rustc)
        .is_ok_and(|identity| release_builds_sessions_from_scratch(&identity.rustc_version))
}

/// Whether a `rustc X.Y.Z[-channel] (...)` version line names a compiler with
/// rust-lang/rust#159287, which shipped in 1.100.0. A nightly of the 1.100
/// cycle may predate it, so only 1.100 stable or beta and anything newer
/// than 1.100 count.
fn release_builds_sessions_from_scratch(rustc_version: &str) -> bool {
    let Some(release) = rustc_version
        .strip_prefix("rustc ")
        .and_then(|rest| rest.split_whitespace().next())
    else {
        return false;
    };
    let (numbers, channel) = release.split_once('-').unwrap_or((release, ""));
    let parts = numbers
        .split('.')
        .map(str::parse::<u64>)
        .collect::<Vec<_>>();
    let [Ok(major), Ok(minor), Ok(_patch)] = parts.as_slice() else {
        return false;
    };
    let (major, minor) = (*major, *minor);
    match (major, minor) {
        (1, 100) => channel.is_empty() || channel.starts_with("beta"),
        (1, minor) => minor > 100,
        (major, _) => major > 1,
    }
}

/// Put the `--out-dir` Cargo passed back where `with_oso_prefix` replaced it,
/// and say whether it had.
fn restore_out_dir(arguments: &mut [OsString], given: &[OsString]) -> bool {
    let value_of = |arguments: &[OsString], index: usize| {
        if index > 0 && arguments[index - 1] == "--out-dir" {
            Some((false, arguments[index].clone()))
        } else {
            let value = arguments[index].to_str()?.strip_prefix("--out-dir=")?;
            Some((true, OsString::from(value)))
        }
    };
    let Some((_, original)) = (0..given.len())
        .rev()
        .find_map(|index| value_of(given, index))
    else {
        return false;
    };
    let mut restored = false;
    for index in 0..arguments.len() {
        let Some((joined, value)) = value_of(arguments, index) else {
            continue;
        };
        if value == original {
            continue;
        }
        arguments[index] = if joined {
            let mut flag = OsString::from("--out-dir=");
            flag.push(&original);
            flag
        } else {
            original.clone()
        };
        restored = true;
    }
    restored
}

/// The arguments of a compile that remaps its working directory, naming an
/// output directory under it relative to it.
///
/// rustc hashes `--out-dir` into the incremental dependency graph, and rebuilds
/// every codegen unit, without saying so, when it differs. Cargo passes an
/// absolute one, which differs in every checkout.
struct RelativeOutDir {
    arguments: Vec<OsString>,
    /// What `--out-dir` was rewritten to, and what Cargo passed.
    rewritten: Option<(OsString, OsString)>,
    /// Rewritten response files, kept until rustc has read them.
    response_files: Vec<tempfile::TempPath>,
}

impl RelativeOutDir {
    fn new(mut arguments: Vec<OsString>, working_dir: &Path, target: Option<&str>) -> Self {
        let mut response_files = Vec::new();
        let mut rewritten = None;
        if !debug_info_names_out_dir(&profile_arguments(&arguments), target) {
            rewritten = relativize_out_dir(&mut arguments, working_dir);
            // Cargo moves a long command line into an `@argfile`.
            for argument in &mut arguments {
                let Some(path) = argument.to_str().and_then(|a| a.strip_prefix('@')) else {
                    continue;
                };
                match relativized_response_file(Path::new(path), working_dir) {
                    Ok(Some((file, out_dir))) => {
                        rewritten = Some(out_dir);
                        let mut flag = OsString::from("@");
                        flag.push(&file);
                        *argument = flag;
                        response_files.push(file);
                    }
                    Ok(None) => {}
                    Err(error) => session::report_shim_debug(&format!(
                        "carried incremental state will not fit another checkout: {error}"
                    )),
                }
            }
        }
        Self {
            arguments,
            rewritten,
            response_files,
        }
    }

    /// Call once rustc has exited: removes the rewritten response files, and
    /// puts the absolute directory back into the dep-info's output names. That
    /// file is cached and can be restored into another target layout, where
    /// only an absolute path under the target directory is moved to match.
    fn finish(self, dep_info: &Path) -> std::io::Result<()> {
        drop(self.response_files);
        let Some((relative, absolute)) = self.rewritten else {
            return Ok(());
        };
        let (Some(relative), Some(absolute)) = (relative.to_str(), absolute.to_str()) else {
            return Ok(());
        };
        let text = match std::fs::read_to_string(dep_info) {
            Ok(text) => text,
            // A compile that failed early wrote none.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let restored: String = text
            .split_inclusive('\n')
            .map(|line| match line.strip_prefix(relative) {
                // rustc writes an output's name unescaped, before its inputs.
                Some(rest) if rest.starts_with(['/', '\\']) && rest.contains(": ") => {
                    format!("{absolute}{rest}")
                }
                _ => line.to_string(),
            })
            .collect();
        if restored != text {
            // Atomically: a write cut short would leave a dep-info that names
            // too few inputs, and publication reads it next.
            crate::util::write_advisory(dep_info, restored.as_bytes())
                .map_err(std::io::Error::other)?;
        }
        Ok(())
    }
}

/// Outside Apple platforms, unpacked debug info finds each `.dwo` file by the
/// path rustc wrote it to, and a debugger cannot follow a relative one from
/// another directory. ld64 records absolute object paths either way.
fn debug_info_names_out_dir(arguments: &[OsString], target: Option<&str>) -> bool {
    let apple = target.map_or(cfg!(target_os = "macos"), |target| {
        target.contains("-apple-")
    });
    !apple
        && arguments.iter().any(|argument| {
            argument.to_str().is_some_and(|argument| {
                argument
                    .replace('_', "-")
                    .ends_with("split-debuginfo=unpacked")
            })
        })
}

/// Rewrite an `--out-dir` under `working_dir` as a path relative to it, and
/// return the new value with the one it replaced.
fn relativize_out_dir(
    arguments: &mut [OsString],
    working_dir: &Path,
) -> Option<(OsString, OsString)> {
    let relative = |value: &Path| {
        let path = value.strip_prefix(working_dir).ok()?;
        Some(if path.as_os_str().is_empty() {
            OsString::from(".")
        } else if path.as_os_str().as_encoded_bytes().starts_with(b"@") {
            // As an argument of its own this would name a response file.
            Path::new(".").join(path).into_os_string()
        } else {
            path.as_os_str().to_owned()
        })
    };
    let mut changed = None;
    let mut value_follows = false;
    for argument in arguments {
        let replacement = if std::mem::take(&mut value_follows) {
            relative(Path::new(argument)).map(|value| (value.clone(), value, argument.clone()))
        } else if argument == "--out-dir" {
            value_follows = true;
            None
        } else {
            argument
                .to_str()
                .and_then(|argument| argument.strip_prefix("--out-dir="))
                .and_then(|absolute| {
                    let value = relative(Path::new(absolute))?;
                    let mut flag = OsString::from("--out-dir=");
                    flag.push(&value);
                    Some((flag, value, OsString::from(absolute)))
                })
        };
        if let Some((replacement, value, absolute)) = replacement {
            *argument = replacement;
            changed = Some((value, absolute));
        }
    }
    changed
}

/// A response file rewritten by [`relativized_response_file`], and what
/// [`relativize_out_dir`] replaced in it.
type RewrittenResponseFile = (tempfile::TempPath, (OsString, OsString));

/// A copy of a response file with its `--out-dir` made relative, or `None` when
/// there is nothing in it to change.
fn relativized_response_file(
    path: &Path,
    working_dir: &Path,
) -> std::io::Result<Option<RewrittenResponseFile>> {
    let mut lines: Vec<OsString> = std::fs::read_to_string(path)?
        .lines()
        .map(OsString::from)
        .collect();
    let Some(out_dir) = relativize_out_dir(&mut lines, working_dir) else {
        return Ok(None);
    };
    let mut file = tempfile::NamedTempFile::new()?;
    for line in lines {
        file.write_all(line.as_encoded_bytes())?;
        file.write_all(b"\n")?;
    }
    Ok(Some((file.into_temp_path(), out_dir)))
}

/// Link a unit's dependencies where every checkout names them alike. See
/// [`crate::stable_externs`].
fn link_stable_externs(
    arguments: &[OsString],
    working_dir: &Path,
    unit: &Path,
) -> Option<crate::stable_externs::StableExterns> {
    // Beside the checkouts' own state, in the one directory there that is not
    // taken for a checkout.
    let directory = incremental_root()?
        .parent()?
        .join(incremental::LOCKS_DIR)
        .join(crate::stable_externs::DIRECTORY)
        .join(unit.file_name()?);
    crate::stable_externs::link(arguments, working_dir, &directory).unwrap_or_else(|error| {
        session::report_shim_debug(&format!(
            "a program's incremental state will not fit another checkout: {error:#}"
        ));
        None
    })
}

/// How `shared_incremental_any_path` compiles a unit that carries state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CwdRemap {
    /// The compiler needs `RUSTC_BOOTSTRAP` to accept the flag.
    bootstrap: bool,
}

impl CwdRemap {
    /// Add the flag to one rustc command, after its other arguments, mapping
    /// the working directory to `prefix`.
    fn apply(self, command: &mut Command, prefix: &str) {
        command.arg(format!("-Zremap-cwd-prefix={prefix}"));
        if self.bootstrap {
            command.env("RUSTC_BOOTSTRAP", "1");
            // Last, so no earlier list lets the crate turn on a feature.
            command.arg("-Zallow-features=");
        }
    }
}

/// Whether this compilation can be remapped, and how.
fn cwd_remap_for(rustc: &OsStr, arguments: &[OsString], crate_name: &str) -> Option<CwdRemap> {
    let identity = compiler_identity(rustc).ok()?;
    let arguments = profile_arguments(arguments);
    // A build script's binary is keyed by the action that compiled it.
    if session::is_cargo_build_script(crate_name) && session::compiles_only_a_binary(&arguments) {
        return None;
    }
    cwd_remap_policy(
        &identity.rustc_version,
        &arguments,
        std::env::var_os("RUSTC_BOOTSTRAP").is_some(),
    )
}

/// Only compilers that leave a finished session untouched qualify, the same as
/// for state at opt-level 1. A `RUSTC_BOOTSTRAP` the build already set is left
/// to mean what it says, and on stable a `-Z` flag of the build's own must keep
/// failing as it does without mbx.
fn cwd_remap_policy(
    rustc_version: &str,
    arguments: &[OsString],
    bootstrap_set: bool,
) -> Option<CwdRemap> {
    if bootstrap_set || !release_builds_sessions_from_scratch(rustc_version) {
        return None;
    }
    let release = rustc_version.split_whitespace().nth(1)?;
    let bootstrap = !release.ends_with("-nightly") && !release.ends_with("-dev");
    let unstable = arguments.iter().enumerate().any(|(index, argument)| {
        let argument = argument.to_string_lossy();
        let flag = match argument.strip_prefix("-Z") {
            Some("") => arguments
                .get(index + 1)
                .map(|flag| flag.to_string_lossy().into_owned()),
            Some(flag) => Some(flag.to_string()),
            None => None,
        };
        // A remap the build asked for itself is left as it is.
        flag.is_some_and(|flag| bootstrap || flag.starts_with("remap-cwd-prefix"))
    });
    (!unstable).then_some(CwdRemap { bootstrap })
}

/// Whether the dep-info says the crate read `RUSTC_BOOTSTRAP` through `env!`
/// or `option_env!`.
fn reads_bootstrap(dep_info: &Path) -> bool {
    std::fs::read_to_string(dep_info).is_ok_and(|text| {
        text.lines().any(|line| {
            line.strip_prefix("# env-dep:RUSTC_BOOTSTRAP")
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
        })
    })
}

/// Whether a compiler's diagnostics mention `RUSTC_BOOTSTRAP`.
fn names_bootstrap(stderr: &[u8]) -> bool {
    stderr
        .windows(b"RUSTC_BOOTSTRAP".len())
        .any(|window| window == b"RUSTC_BOOTSTRAP")
}

/// Whether a `-C` switch's value leaves it off, as rustc reads a boolean.
fn is_off_switch(value: &str) -> bool {
    matches!(value, "n" | "no" | "off" | "false")
}

fn mbx_incremental_unsafe_reason(
    arguments: &[OsString],
    fresh_sessions: bool,
) -> Option<&'static str> {
    // Cargo uses response files for long compiler commands. Read the same
    // effective code-generation options as the invocation parser and rustc.
    let arguments = profile_arguments(arguments);
    let mut opt_level: Option<String> = None;
    let mut lto: Option<String> = None;
    let mut codegen_units: Option<String> = None;
    let mut linker_plugin_lto = false;
    let mut index = 0;
    while index < arguments.len() {
        let Some(argument) = arguments[index].to_str() else {
            index += 1;
            continue;
        };
        if argument == "-O" {
            opt_level = Some("2".to_owned());
        } else {
            let option = match argument {
                "-C" | "--codegen" => {
                    index += 1;
                    arguments.get(index).and_then(|value| value.to_str())
                }
                _ => argument
                    .strip_prefix("-C")
                    .filter(|value| !value.is_empty())
                    .or_else(|| argument.strip_prefix("--codegen=")),
            };
            if let Some((name, value)) = option.map(|value| {
                value
                    .split_once('=')
                    .map_or((value, ""), |(name, value)| (name, value))
            }) {
                match crate::unit_graph::codegen_option_name(name).as_ref() {
                    "opt-level" => opt_level = Some(value.to_owned()),
                    "lto" => lto = Some(value.to_owned()),
                    "codegen-units" => codegen_units = Some(value.to_owned()),
                    // Bare, a switch value, or the path of a linker plugin.
                    "linker-plugin-lto" => linker_plugin_lto = !is_off_switch(value),
                    _ => {}
                }
            }
        }
        index += 1;
    }
    let lto_is_off = lto.as_deref().is_some_and(is_off_switch);
    if lto.is_some() && !lto_is_off {
        return Some("an explicit LTO request");
    }
    if linker_plugin_lto {
        return Some("linker-plugin LTO");
    }
    let optimized = opt_level.as_deref().is_some_and(|level| level != "0");
    let multiple_codegen_units = codegen_units.as_deref() != Some("1");
    // Only opt-level 1 is lifted: a higher level is a release-like build, which
    // keeps its results shared rather than private.
    let lifted = fresh_sessions && opt_level.as_deref() == Some("1");
    (!lifted && optimized && lto.is_none() && multiple_codegen_units)
        .then_some("optimized compile with local ThinLTO")
}

/// Whether the effective code-generation options turn on coverage
/// instrumentation. The last occurrence wins, as it does in rustc.
fn instruments_coverage(arguments: &[OsString]) -> bool {
    let arguments = profile_arguments(arguments);
    let mut enabled = false;
    let mut index = 0;
    while index < arguments.len() {
        let Some(argument) = arguments[index].to_str() else {
            index += 1;
            continue;
        };
        let option = match argument {
            "-C" | "--codegen" => {
                index += 1;
                arguments.get(index).and_then(|value| value.to_str())
            }
            _ => argument
                .strip_prefix("-C")
                .filter(|value| !value.is_empty())
                .or_else(|| argument.strip_prefix("--codegen=")),
        };
        if let Some(option) = option {
            let (name, value) = option
                .split_once('=')
                .map_or((option, None), |(name, value)| (name, Some(value)));
            if crate::unit_graph::codegen_option_name(name) == "instrument-coverage" {
                enabled = !matches!(value, Some("off" | "no" | "n" | "false" | "0"));
            }
        }
        index += 1;
    }
    enabled
}

/// Why the cache declined a compilation, as far as private incremental state
/// is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bypass {
    /// Only the native link could not be described: an unidentified linker or
    /// SDK, an unportable link option, or an unmodeled link argument or
    /// native library.
    LinkOnly,
    /// Anything else, such as a `staticlib` crate type.
    Other,
}

/// The incremental flag for a workspace unit that mbx cannot cache.
///
/// A `staticlib`, `cdylib`, or `dylib` bypasses the cache before any learned
/// plan exists, and so does any unit whose native link cannot be described,
/// such as a test binary linked against an SDK mbx cannot identify. mbx has
/// already told Cargo not to compile incrementally, so such a crate would
/// otherwise recompile from scratch on every edit. It
/// never restores from the store, so settled sources have nothing to lose by
/// keeping state, and the churn streak that gates cacheable crates has
/// nothing to decide here.
///
/// Eager reuse replaces learned reuse for the session, so it asks for this
/// state too. The exception is CI sharing incremental state, which is on by
/// default there: nothing carries a bypassed unit's state to the next runner.
///
/// Keyed on the whole argument list, which names the unit's output directory
/// and metadata, so another profile, target, or feature set gets its own
/// directory.
fn bypassed_library_incremental_is_enabled(
    fresh_sessions: bool,
    arguments: &[OsString],
    reuse_requested: bool,
    verify: bool,
) -> bool {
    reuse_requested && !verify && mbx_incremental_is_safe(arguments, fresh_sessions)
}

/// Whether this session's settings keep private state for a bypassed unit.
fn bypassed_library_reuse_requested(learned: bool, eager: bool, shared: bool, ci: bool) -> bool {
    learned || (eager && !(shared && ci))
}

#[cfg(test)]
pub(crate) fn bypassed_library_incremental_flag(
    rustc: &OsStr,
    arguments: &[OsString],
    bypass: Bypass,
) -> Option<OsString> {
    bypassed_library_incremental(rustc, arguments, bypass)
        .map(|(directory, _)| private_incremental_flag(&directory))
}

/// Whether a bypassed unit is one private incremental state is kept for:
/// an uncacheable library, or any unit but a build script whose link alone
/// kept it out of the cache.
fn bypassed_unit_keeps_incremental_state(arguments: &[OsString], bypass: Bypass) -> bool {
    session::compiles_an_uncacheable_library(arguments)
        || (bypass == Bypass::LinkOnly
            && session::crate_name_argument(arguments).is_some_and(|name| {
                !(session::is_cargo_build_script(&name)
                    && session::compiles_only_a_binary(arguments))
            }))
}

/// Where an uncacheable workspace unit keeps private incremental
/// state, and where that state came from for the compilation's event row.
/// The state either already existed in this checkout or starts empty.
pub(crate) fn bypassed_library_incremental(
    rustc: &OsStr,
    arguments: &[OsString],
    bypass: Bypass,
) -> Option<(PathBuf, Option<IncrementalState>)> {
    if !bypassed_library_incremental_is_enabled(
        compiler_builds_sessions_from_scratch(rustc),
        arguments,
        bypassed_library_reuse_requested(
            session::learned_incremental_requested(),
            session::eager_incremental_requested(),
            session::shared_incremental_requested(),
            crate::policy::is_ci(),
        ),
        session::verify_requested(),
    ) || !bypassed_unit_keeps_incremental_state(arguments, bypass)
        || arguments.iter().any(|argument| {
            argument
                .to_str()
                .is_some_and(|argument| argument.contains("incremental="))
        })
    {
        return None;
    }
    // Build scripts never reach here: an uncacheable library is never a
    // `bin`, and a link bypass rules out a Cargo build script above, by its
    // name and its `bin` crate type together, so a test, proc macro, or
    // `[[bin]]` that merely shares the name is still covered.
    let crate_name = session::crate_name_argument(arguments)?;
    let root = std::fs::canonicalize(std::env::var_os(session::WORKSPACE_ROOT_ENV)?).ok()?;
    let working_dir = std::env::current_dir().ok()?;
    let source = arguments.iter().find_map(|argument| {
        let path = Path::new(argument);
        if path.extension().is_none_or(|extension| extension != "rs")
            || argument.as_encoded_bytes().starts_with(b"-")
        {
            return None;
        }
        let source = working_dir.join(path);
        std::fs::canonicalize(&source)
            .is_ok_and(|resolved| resolved.starts_with(&root))
            .then_some(source)
    })?;
    let (directory, state) =
        incremental_directory_with_state(&bypassed_library_identity(arguments), &crate_name);
    let directory = directory?;
    let listed = bypassed_dep_info(arguments, &working_dir)
        .and_then(|dep_info| compiled_files(&dep_info, &working_dir));
    if listed_or_beside(listed, &source) {
        discard_hiding_state(&directory);
        return None;
    }
    if incremental_state_exceeds_backstop(&directory, session::incremental_budget()) {
        return None;
    }
    Some((directory, state))
}

/// The arguments a bypassed library's private incremental directory is keyed
/// on. A single numeric `--diagnostic-width` is left out, as it is from the
/// cache key, so terminal and piped builds share the directory.
fn bypassed_library_identity(arguments: &[OsString]) -> CacheDigest {
    fn width(argument: &OsString) -> Option<&str> {
        argument.to_str()?.strip_prefix("--diagnostic-width=")
    }
    let mut widths = arguments.iter().filter_map(width);
    let drop_width = matches!(
        (widths.next(), widths.next()),
        (Some(value), None) if value.parse::<usize>().is_ok()
    );
    let mut identity = Vec::new();
    for argument in arguments {
        if drop_width && width(argument).is_some() {
            continue;
        }
        identity.extend_from_slice(argument.as_encoded_bytes());
        identity.push(0);
    }
    CacheDigest::blake3(&identity)
}

/// Oversized learned state takes the shared compilation path this time.
/// Leave it intact for collection instead of rewriting it on every edit.
fn incremental_state_exceeds_backstop(directory: &Path, budget: Option<u64>) -> bool {
    incremental::exceeds_backstop(directory, budget)
}

/// Work out the plan for a compilation that is about to miss.
///
/// Reads what this checkout last compiled for the unit, decides, and records
/// what it is about to compile now. A checkout with nowhere to keep that -- a
/// shim running without a session -- compiles normally.
fn plan_learned_reuse(
    compilation: &Compilation<'_>,
    discovered: &DiscoveredInputs,
    absent: &[PathBuf],
    enabled: bool,
) -> LearnedPlan {
    let planned = (|| {
        let sources = churn_fingerprint(compilation, discovered, absent);
        let unit = incremental_unit_identity(compilation)?;
        let Some(state_path) = churn_state_path(&unit) else {
            return Result::<LearnedPlan>::Ok(LearnedPlan::default());
        };
        let threshold = if source_is_in_workspace(compilation) {
            WORKSPACE_HOT_STREAK_THRESHOLD
        } else {
            HOT_STREAK_THRESHOLD
        };
        let plan = learned_plan(
            read_churn_state(&state_path).as_ref(),
            &sources,
            enabled,
            threshold,
        );
        let hot = plan.hot || (enabled && links_private_artifact(compilation));
        Ok(LearnedPlan {
            hot,
            record: Some((state_path, sources)),
            ..plan
        }
        .resolved(compilation, &unit))
    })();
    match planned {
        Ok(plan) => plan,
        Err(error) => {
            session::report_shim_warning(&format!(
                "churn was not tracked for this crate: {error:#}"
            ));
            LearnedPlan::default()
        }
    }
}

/// Whether a native search directory kept the compilation from being described
/// to the shared cache: one the cache cannot model, or one holding an entry
/// that cannot be read, such as a dangling symlink rustc never touched. Source
/// discovery then runs without the directory, so a real read failure of a
/// source file still surfaces from it.
fn is_unshareable_search_path(error: &jdx_err::Report) -> bool {
    matches!(
        error.downcast_ref::<BypassReason>(),
        Some(BypassReason::UnsupportedSearchPath(_) | BypassReason::InputRead { .. })
    )
}

/// What a churn decision compares: the crate's own sources, and the current
/// value of every environment variable it read through `env!` or
/// `option_env!`.
///
/// A build script's `cargo:rustc-env` changes what the crate compiles as much
/// as an edit to its sources does, and rustc tracks those reads as finely as
/// file reads, so private state stays as useful across such a change as across
/// an edit. The values are read now, not taken from dep-info, which records
/// those of the last compilation.
///
/// `absent` are sources the last compilation read that no longer exist. They
/// count as such, so that removing a file never reproduces the fingerprint
/// of a set that lacked it all along.
fn churn_fingerprint(
    compilation: &Compilation<'_>,
    discovered: &DiscoveredInputs,
    absent: &[PathBuf],
) -> CacheDigest {
    let sources = compilation.invocation.source_fingerprint(discovered);
    if discovered.environment.is_empty() && absent.is_empty() {
        return sources;
    }
    let mut bytes = sources.key().into_bytes();
    for name in discovered.environment.keys() {
        bytes.push(0);
        bytes.extend_from_slice(name.as_bytes());
        match std::env::var_os(name) {
            Some(value) => {
                let value = value.as_encoded_bytes();
                bytes.push(1);
                bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
                bytes.extend_from_slice(value);
            }
            None => bytes.push(0),
        }
    }
    for path in absent {
        let path = path.as_os_str().as_encoded_bytes();
        bytes.push(2);
        bytes.extend_from_slice(&(path.len() as u64).to_le_bytes());
        bytes.extend_from_slice(path);
    }
    CacheDigest::blake3(&bytes)
}

/// Whether the error is a compiler input that no longer exists on disk.
fn is_missing_compiler_input(error: &jdx_err::Report) -> bool {
    matches!(
        error.downcast_ref::<BypassReason>(),
        Some(BypassReason::InputRead { path, .. })
            if matches!(
                std::fs::symlink_metadata(path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            )
    )
}

/// The sources the last compilation read, as they are now, and those of them
/// that no longer exist.
///
/// A source that has since been deleted or renamed is left out instead of
/// failing the decision. [`churn_fingerprint`] counts it as absent, so the
/// deletion is an edit like any other, rather than costing the crate a
/// compilation without its private state.
fn discover_churn_sources(
    compilation: &Compilation<'_>,
    dep_info: &RustcDepInfo,
) -> Result<(DiscoveredInputs, Vec<PathBuf>), BypassReason> {
    let discover = |dep_info| {
        compilation.invocation.discover_churn_inputs(
            dep_info,
            compilation.working_dir,
            session::file_digest_cache(),
        )
    };
    let discovered = discover(dep_info);
    if !matches!(discovered, Err(BypassReason::InputRead { .. })) {
        return discovered.map(|discovered| (discovered, Vec::new()));
    }
    let (present, absent): (Vec<_>, Vec<_>) =
        dep_info.files.iter().cloned().partition(|path| {
            !matches!(compilation.working_dir.join(path).try_exists(), Ok(false))
        });
    if absent.is_empty() {
        return discovered.map(|discovered| (discovered, Vec::new()));
    }
    let present = RustcDepInfo {
        files: present,
        ..dep_info.clone()
    };
    Ok((discover(&present)?, absent))
}

/// [`plan_learned_reuse`] for a workspace unit whose action key could not be
/// built, so there is no lookup to take its inputs from.
fn plan_learned_without_action_key(
    compilation: &Compilation<'_>,
    outputs: &RustcOutputs,
) -> LearnedPlan {
    if !source_is_in_workspace(compilation) {
        return LearnedPlan::default();
    }
    let discovered = RustcDepInfo::read(&outputs.dep_info)
        .map_err(jdx_err::Report::from)
        .and_then(|dep_info| {
            // A changed environment is an edit, which the churn fingerprint
            // reads for itself; it is no reason to stop watching the crate.
            Ok(discover_churn_sources(compilation, &dep_info)?)
        });
    match discovered {
        Ok((discovered, absent)) => plan_learned_reuse(compilation, &discovered, &absent, true),
        Err(error) => {
            session::report_shim_warning(&format!(
                "churn was not tracked for this crate: {error:#}"
            ));
            LearnedPlan::default()
        }
    }
}

/// Record what a workspace unit compiled when the compilation could not be
/// keyed for the cache, as [`LearnedPlan::record_compiled`] does for one that
/// could.
fn record_compiled_without_action_key(
    compilation: &Compilation<'_>,
    outputs: &RustcOutputs,
    learned: &LearnedPlan,
    started: SystemTime,
    snapshots: &BTreeMap<PathBuf, FileSnapshot>,
) -> Result<()> {
    if !source_is_in_workspace(compilation) {
        return Ok(());
    }
    let dep_info = RustcDepInfo::read(&outputs.dep_info)?;
    let discovered = compilation.invocation.discover_source_inputs(
        &dep_info,
        compilation.working_dir,
        session::file_digest_cache(),
    )?;
    discovered.verify_not_modified_since_with_snapshots(started, snapshots)?;
    discovered.verify()?;
    learned.record_compiled(None);
    if learned.record.is_none() {
        record_learned_baseline(compilation, &discovered);
    }
    Ok(())
}

/// Eager builds and consumers of private artifacts can prepare state before any source
/// edits, including when Cargo's target directory has been discarded. Units
/// linking private artifacts must stay private too, even outside the workspace.
fn eager_incremental_plan(compilation: &Compilation<'_>, private_inputs: bool) -> LearnedPlan {
    if !private_inputs && !source_is_in_workspace(compilation) {
        return LearnedPlan::default();
    }
    let planned = (|| {
        let unit = incremental_unit_identity(compilation)?;
        Ok::<_, jdx_err::Report>(
            LearnedPlan {
                hot: true,
                ..LearnedPlan::default()
            }
            .resolved(compilation, &unit),
        )
    })();
    planned.unwrap_or_else(|error| {
        session::report_shim_warning(&format!(
            "eager incremental state was not prepared: {error:#}"
        ));
        LearnedPlan::default()
    })
}

/// The plan for a workspace unit this checkout is not editing: private state
/// from this compilation on, and a result that is stored all the same.
///
/// A unit this checkout has no record of has never compiled here, and one
/// whose sources match its record lost its result some other way, such as a
/// changed dependency or a collected store. Either result describes the
/// sources and nothing else, so it is worth storing, and compiling it with
/// state is what lets the first edit reuse it. A unit whose sources moved
/// from its record is being edited: `None` leaves it to learned reuse, which
/// keeps it private. So does a record with no dep-info left to compare with.
fn baseline_incremental_plan(
    compilation: &Compilation<'_>,
    outputs: &RustcOutputs,
) -> Option<LearnedPlan> {
    let planned = (|| {
        let unit = incremental_unit_identity(compilation)?;
        let Some(state_path) = churn_state_path(&unit) else {
            return Result::<Option<LearnedPlan>>::Ok(None);
        };
        let record = match read_churn_state(&state_path) {
            None => None,
            Some(recorded) => {
                if !outputs.dep_info.is_file() {
                    return Ok(None);
                }
                let dep_info = RustcDepInfo::read(&outputs.dep_info)?;
                let (discovered, absent) = discover_churn_sources(compilation, &dep_info)?;
                let sources = churn_fingerprint(compilation, &discovered, &absent);
                if recorded.sources != sources.key() {
                    return Ok(None);
                }
                Some((state_path, sources))
            }
        };
        let plan = LearnedPlan {
            hot: true,
            record,
            ..LearnedPlan::default()
        }
        .resolved(compilation, &unit);
        // State past its budget compiles without any, as a hot unit's does.
        Ok((plan.engaged() || plan.state_refused).then_some(plan))
    })();
    planned.unwrap_or_else(|error| {
        session::report_shim_debug(&format!("baseline state was not prepared: {error:#}"));
        None
    })
}

/// What [`reuse_hot_workspace_plan`] does with a unit whose environment
/// changed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangedEnvironment {
    /// Leave it to the slower path, which looks the new value up first.
    LookUp,
    /// Count it as an edit, once no lookup is left to make.
    Edit,
}

/// Re-enter a workspace unit's established private state without rebuilding a
/// shared action key first.
///
/// An intact dep-info file supplies the churn fingerprint without constructing
/// a shared action. A missing target, settled sources, or a changed environment
/// value deliberately take the slower path so it can restore or republish.
/// A changed value can be one the cache already holds, such as a commit hash
/// another checkout published, and the slower path still counts it as an edit
/// when the lookup misses, or calls this again with
/// [`ChangedEnvironment::Edit`] when no lookup could be made. Settled sources
/// above a private artifact are the exception: no shared action can describe
/// what they link, so the lookup would only ever miss.
fn reuse_hot_workspace_plan(
    compilation: &Compilation<'_>,
    outputs: &RustcOutputs,
    enabled: bool,
    private_inputs: bool,
    environment: ChangedEnvironment,
) -> LearnedPlan {
    if !enabled || !outputs.dep_info.is_file() || !source_is_in_workspace(compilation) {
        return LearnedPlan::default();
    }
    let planned = (|| {
        let unit = incremental_unit_identity(compilation)?;
        let Some(state_path) = churn_state_path(&unit) else {
            return Result::<LearnedPlan>::Ok(LearnedPlan::default());
        };
        let Some(recorded) = read_churn_state(&state_path) else {
            return Ok(LearnedPlan::default());
        };
        let dep_info = RustcDepInfo::read(&outputs.dep_info)?;
        if environment == ChangedEnvironment::LookUp
            && verify_environment(&dep_info.environment).is_err()
        {
            return Ok(LearnedPlan::default());
        }
        let (discovered, absent) = discover_churn_sources(compilation, &dep_info)?;
        let sources = churn_fingerprint(compilation, &discovered, &absent);
        let changed = recorded.sources != sources.key();
        let edited = changed && recorded.streak >= WORKSPACE_HOT_STREAK_THRESHOLD;
        if !edited && !private_inputs {
            return Ok(LearnedPlan::default());
        }
        // The streak keeps counting this unit's own sources, as the slower
        // path would: a unit riding along on a private artifact with settled
        // sources records no churn of its own.
        let streak = if changed {
            recorded
                .streak
                .saturating_add(1)
                .min(WORKSPACE_HOT_STREAK_THRESHOLD)
        } else {
            0
        };
        Ok(LearnedPlan {
            hot: true,
            state_refused: false,
            streak,
            directory: None,
            incremental_state: None,
            record: Some((state_path, sources)),
        }
        .resolved(compilation, &unit))
    })();
    match planned {
        Ok(plan) => plan,
        Err(error) => {
            session::report_shim_warning(&format!("incremental state was not reused: {error:#}"));
            LearnedPlan::default()
        }
    }
}

/// Inputs from dep-info when they still match this unit's manifest prediction.
///
/// The payload is paths and environment names, never digests, so the common
/// edit, the one that changes a file's contents and nothing else, leaves it
/// current. Only an edit that changed which files the crate reads makes the
/// caller record a fresh one, and it pays the full read-back for that.
fn current_manifest_inputs(
    compilation: &Compilation<'_>,
    outputs: &RustcOutputs,
) -> Option<DiscoveredInputs> {
    let current = (|| -> Result<Option<DiscoveredInputs>> {
        let context = base_action_context(
            compilation.rustc,
            compilation.working_dir,
            compilation.portable,
            compilation.invocation,
        )?;
        let invocation_digest = compilation.invocation_digest_with(&context)?;
        let responses = session::request_agent(&[AgentRequest::FindActionPrediction {
            task: prediction_task(&invocation_digest),
            invocation: invocation_digest.clone(),
        }])?;
        let Some(AgentResponse::ActionPrediction {
            prediction: Some(prediction),
        }) = responses.into_iter().next()
        else {
            return Ok(None);
        };
        if prediction.adapter != "rustc" || prediction.invocation != invocation_digest {
            return Ok(None);
        }
        let recorded: RustcInputPrediction = serde_json::from_str(&prediction.payload)?;
        let dep_info = RustcDepInfo::read(&outputs.dep_info)?;
        let discovered = compilation.invocation.discover_inputs_with_mappings(
            &dep_info,
            compilation.working_dir,
            &compilation.portable.mappings,
            session::file_digest_cache(),
        )?;
        let now = compilation.invocation.prediction(&context, &discovered)?;
        Ok(
            (now.inputs == recorded.inputs && now.environment == recorded.environment)
                .then_some(discovered),
        )
    })();
    current.ok().flatten()
}

/// Whether the crate root belongs to the checkout Cargo is building.
fn source_is_in_workspace(compilation: &Compilation<'_>) -> bool {
    let Some(root) = std::env::var_os(session::WORKSPACE_ROOT_ENV).map(PathBuf::from) else {
        return false;
    };
    let source = compilation.invocation.source();
    let source = if source.is_absolute() {
        source.to_path_buf()
    } else {
        compilation.working_dir.join(source)
    };
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let source = std::fs::canonicalize(&source).unwrap_or(source);
    source.starts_with(root)
}

/// Establish the baseline after a first successful compilation, when dep-info
/// finally supplies the complete set of sources. The next edit can then be
/// recognized immediately.
///
/// Also a use of the unit's state, if this checkout has any: a hit restores
/// it from the cache without running rustc, so no new session shows it.
fn record_learned_baseline(compilation: &Compilation<'_>, discovered: &DiscoveredInputs) {
    record_learned_baseline_with_dep_info(compilation, discovered, None, None);
}

fn record_learned_baseline_with_dep_info(
    compilation: &Compilation<'_>,
    discovered: &DiscoveredInputs,
    dep_info_path: Option<&Path>,
    restored: Option<&CacheDigest>,
) {
    let restored = restored.filter(|_| session::shared_incremental_any_path_requested());
    let recorded = (|| {
        let unit = incremental_unit_identity(compilation)?;
        if let Some(directory) = incremental_unit_path(&unit) {
            incremental::stamp_use(&directory, session::incremental_budget());
        }
        let Some(path) = churn_state_path(&unit) else {
            return Result::<()>::Ok(());
        };
        let sources = churn_fingerprint(compilation, discovered, &[]);
        let dep_info = dep_info_path.and_then(|p| std::fs::read_to_string(p).ok());
        if let Some(existing) = read_churn_state(&path)
            && existing.sources == sources.key()
            && existing.streak == 0
            && (dep_info.is_none() || existing.dep_info == dep_info)
            && existing.restored.as_ref() == restored
        {
            return Ok(());
        }
        write_churn_state(&path, &sources, 0, dep_info, restored.cloned())
    })();
    if let Err(error) = recorded {
        session::report_shim_warning(&format!("initial churn state was not recorded: {error:#}"));
    }
}

/// Where this checkout records what it last compiled for one unit.
///
/// A sibling of the unit's incremental directory, so the decision and the
/// state survive or disappear together.
fn churn_state_path(unit: &CacheDigest) -> Option<PathBuf> {
    Some(incremental_unit_path(unit)?.with_extension("json"))
}

/// Persistent per-checkout storage for learned incremental state. Sessions
/// keep it outside Cargo's target directory so `cargo clean` does not erase the
/// edit history it is meant to accelerate. Standalone shims retain the older
/// target-local fallback because they have no configured cache root.
fn incremental_root() -> Option<PathBuf> {
    std::env::var_os(session::INCREMENTAL_ROOT_ENV)
        .or_else(|| {
            std::env::var_os(session::TARGET_DIR_ENV).map(|target| {
                PathBuf::from(target)
                    .join("mbx-incremental")
                    .into_os_string()
            })
        })
        .map(PathBuf::from)
}

/// Where the marker for one output path lives, beside the churn records.
fn private_artifact_path(root: &Path, artifact: &Path) -> Option<PathBuf> {
    let key = CacheDigest::blake3(artifact.as_os_str().as_encoded_bytes()).key();
    let shard = key.get(..16)?;
    Some(root.join("private").join(format!("{shard}.json")))
}

/// Mark every output of a compilation about to run with private incremental
/// state, so the crates that link them know not to publish either.
fn record_private_artifacts(root: &Path, outputs: &RustcOutputs, producer: &str) -> Result<()> {
    for artifact in &outputs.files {
        let Some(path) = private_artifact_path(root, artifact) else {
            continue;
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .wrap_err("failed to create the private artifact directory")?;
        }
        let marker = PrivateArtifact {
            version: PRIVATE_ARTIFACT_VERSION,
            path: artifact.clone(),
            producer: Some(producer.to_owned()),
        };
        crate::util::write_advisory(&path, &serde_json::to_vec(&marker)?)
            .wrap_err_with(|| format!("failed to mark {} as private", artifact.display()))?;
    }
    Ok(())
}

/// Withdraw the markers for outputs this compilation is about to replace.
///
/// Best effort: a marker that cannot be removed costs the crates above one
/// publication they could have made, never a wrong result.
fn forget_private_artifacts(root: &Path, outputs: &RustcOutputs) {
    for artifact in &outputs.files {
        if let Some(path) = private_artifact_path(root, artifact)
            && let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            session::report_shim_warning(&format!(
                "a private artifact marker was not removed for {}: {error}",
                artifact.display()
            ));
        }
    }
}

/// Whether this compilation links an artifact another unit kept private.
///
/// A private artifact describes one checkout's edit history, so an action
/// keyed on it can never be restored anywhere else: compiling normally here
/// would pay for a full compilation and a publication nobody can use. Taking
/// private state instead costs nothing that was available, and gives the edit
/// loop above an edited dependency the same reuse the dependency itself gets.
fn links_private_artifact(compilation: &Compilation<'_>) -> bool {
    private_artifact_inputs(compilation).0
}

fn private_artifact_inputs(compilation: &Compilation<'_>) -> (bool, Vec<String>, Option<u64>) {
    let Some(root) = incremental_root() else {
        return (false, Vec::new(), None);
    };
    private_artifact_inputs_in(
        &root,
        &compilation
            .invocation
            .required_inputs_in(compilation.working_dir),
    )
}

#[cfg(test)]
fn links_private_artifact_in(root: &Path, inputs: &[PathBuf]) -> bool {
    private_artifact_inputs_in(root, inputs).0
}

/// Whether any of `inputs` is another unit's private artifact, and the crates
/// that produced them: at most four names, sorted, and how many more there
/// were. A marker from before producers were recorded still makes the inputs
/// private but names nobody.
fn private_artifact_inputs_in(root: &Path, inputs: &[PathBuf]) -> (bool, Vec<String>, Option<u64>) {
    match std::fs::read_dir(root.join("private")) {
        Ok(mut entries) => {
            if entries.next().is_none() {
                return (false, Vec::new(), None);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (false, Vec::new(), None);
        }
        Err(_) => {}
    }
    let mut found = false;
    let mut names = BTreeSet::new();
    for input in inputs {
        if let Some(marker) = private_artifact_path(root, input)
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<PrivateArtifact>(&bytes).ok())
            .filter(|marker| marker.version == PRIVATE_ARTIFACT_VERSION && marker.path == *input)
        {
            found = true;
            if let Some(producer) = marker.producer {
                names.insert(producer);
            }
        }
    }
    let more = names.len().saturating_sub(4) as u64;
    (
        found,
        names.into_iter().take(4).collect(),
        (more > 0).then_some(more),
    )
}

/// What kind of Cargo unit a rustc invocation compiles, for its event row:
/// `build-script`, `test` (any `--test` harness), `proc-macro`, `bin`, or
/// `lib`. `None` when the arguments do not say, as behind a response file.
pub(crate) fn compiler_unit_kind(
    arguments: &[std::ffi::OsString],
    crate_name: &str,
) -> Option<String> {
    // A library can share a build script's crate name, but never its crate
    // type, so the name alone is not enough.
    if session::is_cargo_build_script(crate_name) && session::compiles_only_a_binary(arguments) {
        return Some("build-script".into());
    }
    if arguments.iter().any(|arg| arg == "--test") {
        return Some("test".into());
    }
    let mut types = BTreeSet::new();
    for (index, arg) in arguments.iter().enumerate() {
        let value = arg
            .to_str()
            .and_then(|arg| arg.strip_prefix("--crate-type="))
            .or_else(|| {
                (arg == "--crate-type")
                    .then(|| arguments.get(index + 1).and_then(|v| v.to_str()))
                    .flatten()
            });
        if let Some(value) = value {
            types.extend(value.split(','));
        }
    }
    if types.len() == 1 && types.contains("proc-macro") {
        Some("proc-macro".into())
    } else if types.len() == 1 && types.contains("bin") {
        Some("bin".into())
    } else if !types.is_empty()
        && types
            .iter()
            .all(|kind| matches!(*kind, "lib" | "rlib" | "dylib" | "cdylib" | "staticlib"))
    {
        Some("lib".into())
    } else {
        None
    }
}

/// A record this version cannot read is treated as no record: the cost is one
/// compilation that does not count toward a streak.
fn read_churn_state(path: &Path) -> Option<ChurnState> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<ChurnState>(&bytes)
        .ok()
        .filter(|state| state.version == CHURN_STATE_VERSION)
}

fn write_churn_state(
    path: &Path,
    sources: &CacheDigest,
    streak: u32,
    dep_info: Option<String>,
    restored: Option<CacheDigest>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .wrap_err("failed to create the incremental state directory")?;
    }
    let state = ChurnState {
        version: CHURN_STATE_VERSION,
        sources: sources.key(),
        streak,
        dep_info: dep_info
            .or_else(|| read_churn_state(path).and_then(|previous| previous.dep_info)),
        restored,
    };
    crate::util::write_advisory(path, &serde_json::to_vec(&state)?)
        .wrap_err("failed to record what this crate last compiled")
}

/// Whether `directory` is a unit's own output directory,
/// `build/<package>/<hash>/out`, which Cargo has used since 1.100.
fn is_unit_output_directory(directory: &Path) -> bool {
    directory.file_name() == Some(OsStr::new("out"))
        && directory.ancestors().nth(3).and_then(Path::file_name) == Some(OsStr::new("build"))
}

/// The churn record that keeps a workspace unit's dep-info, when the unit has
/// an output directory of its own.
fn dep_info_record(compilation: &Compilation<'_>, outputs: &RustcOutputs) -> Option<PathBuf> {
    if !outputs
        .dep_info
        .parent()
        .is_some_and(is_unit_output_directory)
        || !source_is_in_workspace(compilation)
    {
        return None;
    }
    let unit = incremental_unit_identity(compilation).ok()?;
    churn_state_path(&unit)
}

/// Keep the dep-info a workspace unit just compiled with.
///
/// Cargo empties a unit's output directory before it recompiles the unit, from
/// 1.101, so the dep-info the next build reads to recognize an edit and to key
/// a lookup is gone by the time the shim runs. The churn record outlives it.
fn save_dep_info(compilation: &Compilation<'_>, outputs: &RustcOutputs) {
    let Some(path) = dep_info_record(compilation, outputs) else {
        return;
    };
    let Ok(dep_info) = std::fs::read_to_string(&outputs.dep_info) else {
        return;
    };
    let Some(mut state) = read_churn_state(&path) else {
        return;
    };
    if state.dep_info.as_deref() == Some(dep_info.as_str()) {
        return;
    }
    state.dep_info = Some(dep_info);
    if let Err(error) = serde_json::to_vec(&state)
        .map_err(jdx_err::Report::from)
        .and_then(|bytes| crate::util::write_advisory(&path, &bytes))
    {
        session::report_shim_warning(&format!("dep-info was not kept for this crate: {error:#}"));
    }
}

/// Put back the dep-info that [`save_dep_info`] kept, when the output directory
/// Cargo handed over is empty. A dep-info file already there is the compiler's
/// and is left alone.
fn restore_dep_info(compilation: &Compilation<'_>, outputs: &RustcOutputs) {
    if outputs.dep_info.exists() {
        return;
    }
    let Some(path) = dep_info_record(compilation, outputs) else {
        return;
    };
    let Some(dep_info) = read_churn_state(&path).and_then(|state| state.dep_info) else {
        return;
    };
    if outputs.dep_info.parent().is_some_and(Path::is_dir) {
        let _ = std::fs::write(&outputs.dep_info, dep_info);
    }
}

fn restore_predicted_result(
    compilation: &Compilation<'_>,
    outputs: &RustcOutputs,
    restore_outputs: bool,
    action_lookup_attempted: &mut bool,
    learned_enabled: bool,
    learned: &mut LearnedPlan,
    diagnostic: Option<&mut Option<ActionDiagnostic>>,
) -> Result<Option<CachedCompilation>> {
    let Compilation {
        invocation,
        working_dir,
        portable,
        ..
    } = compilation;
    let context = base_action_context(compilation.rustc, working_dir, portable, invocation)?;
    let invocation_digest = compilation.invocation_digest_with(&context)?;
    let task = prediction_task(&invocation_digest);
    let responses = session::request_agent(&[AgentRequest::FindActionPrediction {
        task,
        invocation: invocation_digest.clone(),
    }])?;
    let Some(response) = responses.into_iter().next() else {
        bail!("cache agent did not return an action prediction response");
    };
    let prediction = match response {
        AgentResponse::ActionPrediction {
            prediction: Some(prediction),
        } => prediction,
        AgentResponse::ActionPrediction { prediction: None } => {
            // No usable action key: either no dep-info from an earlier build or
            // dep-info that did not yield one, and now no prediction either.
            // Whether that leaves the compilation unconsulted is decided by
            // the caller, after the flight has had its chance to look it up.
            return Ok(None);
        }
        AgentResponse::Error { message } => bail!(message),
        _ => bail!("cache agent returned an unexpected action prediction response"),
    };
    if prediction.adapter != "rustc" || prediction.invocation != invocation_digest {
        bail!("cache agent returned an incompatible rustc action prediction");
    }
    let known_miss = compilation.missed.borrow().clone();
    restore_prediction_payload(
        compilation,
        outputs,
        context,
        &invocation_digest,
        &prediction.payload,
        // A manifest prediction intentionally survives source changes: its
        // payload is rehashed to derive the action for the current inputs.
        // Only a completed remote promise must still name the exact action it
        // promised before any of that action's outputs may be materialized.
        None,
        known_miss.as_ref(),
        restore_outputs,
        action_lookup_attempted,
        learned_enabled,
        learned,
        diagnostic,
    )
}

/// Rebuild the action key from one prediction payload and restore through it.
///
/// Shared by the manifest path and the flight path: both hold a payload of
/// predicted inputs, and everything after that -- rehashing them, building
/// the candidates, the lookup itself -- has to be identical, or the two
/// paths would drift in what they accept.
///
/// `known_miss` is the key an earlier lookup from this checkout's dep-info
/// missed. An edit that leaves the crate's file list alone predicts that same
/// key, which is not looked up again.
#[allow(clippy::too_many_arguments)]
fn restore_prediction_payload(
    compilation: &Compilation<'_>,
    outputs: &RustcOutputs,
    mut context: ActionContext,
    invocation_digest: &CacheDigest,
    payload: &str,
    expected_action: Option<&CacheDigest>,
    known_miss: Option<&CacheDigest>,
    restore_outputs: bool,
    action_lookup_attempted: &mut bool,
    learned_enabled: bool,
    learned: &mut LearnedPlan,
    diagnostic: Option<&mut Option<ActionDiagnostic>>,
) -> Result<Option<CachedCompilation>> {
    let _phase = crate::phase_timing::phase("key");
    let Compilation {
        invocation,
        working_dir,
        portable,
        ..
    } = compilation;
    let input_prediction: RustcInputPrediction = serde_json::from_str(payload)?;
    if String::from_utf8(canonical_json(&input_prediction)?)? != payload {
        bail!("the rustc action prediction is not canonical");
    }
    let discovered = input_prediction.discover(
        working_dir,
        &context.path_mappings,
        session::file_digest_cache(),
    )?;
    // An older mbx stored such results, and predictions that lead to them.
    if let Err(reason) = refuse_untracked_assembly(
        &working_dir.join(invocation.source()),
        discovered.inputs.iter().map(|input| input.path.as_path()),
    ) {
        session::report_shim_debug(&format!("prediction was not restored: {reason}"));
        return Ok(None);
    }
    discovered.clone().apply_to(&mut context)?;
    crate::proc_macro_identity::apply(&mut context.inputs);
    let candidates = ActionCandidates::build(compilation, context)?;
    if known_miss.is_some_and(|missed| candidates.contains(missed)) {
        return Ok(None);
    }
    if let Some(diagnostic) = diagnostic {
        *diagnostic = candidates
            .ordered()
            .next()
            .and_then(|action| compilation_action_diagnostic(compilation, action).ok());
    }
    if expected_action.is_some_and(|expected| !candidates.contains(expected)) {
        bail!("the action prediction no longer matches its predicted inputs");
    }
    // From this point onward, every return follows at least one action-result
    // request, including error responses from a corrupt local record.
    *action_lookup_attempted = true;
    let restored = restore_candidates(
        &candidates,
        outputs,
        &discovered,
        restore_outputs,
        &portable.mappings,
        compiler_unit_kind(compilation.arguments, invocation.crate_name()).as_deref(),
    )?;
    match restored {
        Some((action, mut cached)) => {
            cached.restore.avoided_compiler_duration_ns = input_prediction.compiler_duration_ns;
            cached.restore.avoided_compiler_cpu_ns = input_prediction.compiler_cpu_ns;
            if learned_enabled && source_is_in_workspace(compilation) {
                record_learned_baseline_with_dep_info(
                    compilation,
                    &discovered,
                    restore_outputs.then_some(outputs.dep_info.as_path()),
                    Some(&action),
                );
            }
            if restore_outputs {
                let diagnostic = candidates
                    .ordered()
                    .find(|candidate| candidate.digest == action)
                    .and_then(|candidate| {
                        compilation_action_diagnostic(compilation, candidate).ok()
                    });
                record_action_hit_with_metadata(
                    &action,
                    cached.restore,
                    invocation.crate_name(),
                    diagnostic,
                    Some(CompileMetadata {
                        unit_kind: compiler_unit_kind(
                            compilation.arguments,
                            invocation.crate_name(),
                        ),
                        ..Default::default()
                    }),
                );
            }
            // Re-record even an identical manifest prediction: the cumulative
            // manifest already inherits it, but this run's build receipt must
            // say that the restored action was actually used.
            record_prediction_value(
                compilation,
                invocation_digest.clone(),
                action,
                grouped_prediction_payload(&input_prediction, invocation)
                    .unwrap_or_else(|| payload.to_string()),
            );
            Ok(Some(cached))
        }
        None => {
            compilation
                .missed
                .replace(Some(candidates.publishable().digest.clone()));
            // A plan an earlier lookup already made carries this checkout's
            // churn record; replacing it would only repeat the work. After a
            // dep-info miss the caller has planned, from this checkout's files.
            if known_miss.is_none() && learned.record.is_none() {
                *learned = plan_learned_reuse(compilation, &discovered, &[], learned_enabled);
            }
            Ok(None)
        }
    }
}

/// The keys one compilation may be published under, most portable first.
///
/// A compilation whose environment holds nothing portable has exactly one key,
/// the literal one, which is what every action looked like before
/// [`Portable`] existed.
struct ActionCandidates {
    split_dwarf: bool,
    /// The key this compilation is published under and looked up by.
    literal: RustcAction,
}

impl ActionCandidates {
    fn build(compilation: &Compilation<'_>, context: ActionContext) -> Result<Self> {
        Ok(Self {
            split_dwarf: compilation.invocation.has_split_dwarf(),
            literal: compilation.invocation.action_with_incremental_state(
                context,
                compilation.linker.clone(),
                compilation.incremental_state.clone(),
            )?,
        })
    }

    fn contains(&self, digest: &CacheDigest) -> bool {
        &self.literal.digest == digest
    }

    /// The key this compilation is published under.
    fn publishable(&self) -> &RustcAction {
        &self.literal
    }

    /// Every key to look up.
    ///
    /// One, since a compilation that reads a remapped value is keyed for the
    /// checkout it ran in. It was two while a second, checkout-independent key
    /// was offered as well, and the pair is what let one checkout's artifact be
    /// restored into another.
    fn ordered(&self) -> impl Iterator<Item = &RustcAction> {
        std::iter::once(&self.literal)
    }
}

/// Split a canonical rustc action into named hashes suitable for session
/// history. The hashes preserve comparison fidelity without retaining source
/// contents or environment values.
fn compilation_action_diagnostic(
    compilation: &Compilation<'_>,
    action: &RustcAction,
) -> Result<ActionDiagnostic> {
    let source = normalize_input_path(
        compilation.invocation.source(),
        compilation.working_dir,
        &PathMapping::ordered(&compilation.portable.mappings),
    )?;
    action_diagnostic(action, &source)
}

fn action_diagnostic(action: &RustcAction, source: &str) -> Result<ActionDiagnostic> {
    let mut descriptor: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&action.bytes)?;
    let mut components = BTreeMap::new();

    if let Some(serde_json::Value::Object(compiler)) = descriptor.remove("compiler") {
        for (name, value) in compiler {
            components.insert(
                format!("compiler {}", name.replace('_', " ")),
                CacheDigest::blake3(&canonical_json(&value)?),
            );
        }
    }
    if let Some(serde_json::Value::Array(arguments)) = descriptor.remove("arguments") {
        let unit_arguments = arguments
            .iter()
            .filter(|value| {
                value.as_str().is_some_and(|argument| {
                    argument == "--test"
                        || ["--crate-name=", "--crate-type=", "--target="]
                            .iter()
                            .any(|prefix| argument.starts_with(prefix))
                })
            })
            .collect::<Vec<_>>();
        components.insert(
            "compilation unit".into(),
            CacheDigest::blake3(&canonical_json(&(source, unit_arguments))?),
        );
        let mut occurrences = BTreeMap::<String, usize>::new();
        for (index, value) in arguments.into_iter().enumerate() {
            let base = value
                .as_str()
                .filter(|argument| argument.starts_with('-'))
                .map(|argument| {
                    let argument = argument.trim_start_matches('-');
                    let (flag, value) = argument.split_once('=').unwrap_or((argument, ""));
                    let nested = matches!(flag, "C" | "Z" | "codegen")
                        .then(|| value.split_once('=').map_or(value, |(name, _)| name))
                        .filter(|name| !name.is_empty());
                    nested.map_or_else(
                        || format!("argument --{flag}"),
                        |name| format!("argument --{flag} {name}"),
                    )
                })
                .unwrap_or_else(|| format!("argument #{}", index + 1));
            let occurrence = occurrences.entry(base.clone()).or_default();
            *occurrence += 1;
            let name = if *occurrence == 1 {
                base
            } else {
                format!("{base} #{}", *occurrence)
            };
            components.insert(name, CacheDigest::blake3(&canonical_json(&value)?));
        }
    }
    if let Some(serde_json::Value::Object(linker)) = descriptor.remove("linker") {
        for (name, value) in linker {
            components.insert(
                format!("linker {}", name.replace('_', " ")),
                CacheDigest::blake3(&canonical_json(&value)?),
            );
        }
    }
    // Says how values are written, so it follows from them and is not a change
    // of its own to report.
    descriptor.remove("environment_encoding");
    if let Some(serde_json::Value::Object(environment)) = descriptor.remove("environment") {
        for (name, value) in environment {
            components.insert(
                format!("environment {name}"),
                CacheDigest::blake3(&canonical_json(&value)?),
            );
        }
    }

    let mut inputs = BTreeMap::new();
    if let Some(serde_json::Value::Array(entries)) = descriptor.remove("inputs") {
        for entry in entries {
            let Some(entry) = entry.as_object() else {
                continue;
            };
            let Some(path) = entry.get("path").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(digest) = entry.get("digest") else {
                continue;
            };
            inputs.insert(path.to_string(), serde_json::from_value(digest.clone())?);
        }
    }

    // Version, kind, and adapter version rarely move, but when they do they
    // are the reason every otherwise-identical key changed.
    components.insert(
        "action model".into(),
        CacheDigest::blake3(&canonical_json(&descriptor)?),
    );
    Ok(ActionDiagnostic {
        action: action.digest.clone(),
        components,
        inputs,
    })
}

/// Try each candidate key, returning the digest that hit alongside its result.
///
/// Both keys are tried because either shape may be on the other side of the
/// lookup: a crate that keeps `OUT_DIR` in a string was published literally,
/// and without the second lookup it would never hit, not even in the checkout
/// that compiled it.
fn restore_candidates(
    candidates: &ActionCandidates,
    outputs: &RustcOutputs,
    discovered: &DiscoveredInputs,
    restore_outputs: bool,
    mappings: &[PathMapping],
    unit_kind: Option<&str>,
) -> Result<Option<(CacheDigest, CachedCompilation)>> {
    for action in candidates.ordered() {
        if let Some(cached) = restore_result(
            action,
            outputs,
            discovered,
            restore_outputs,
            mappings,
            unit_kind,
            candidates.split_dwarf,
        )? {
            return Ok(Some((action.digest.clone(), cached)));
        }
    }
    Ok(None)
}

fn action_from_dep_info(
    compilation: &Compilation<'_>,
    dep_info: &Path,
) -> Result<(ActionCandidates, DiscoveredInputs)> {
    let dep_info = RustcDepInfo::read(dep_info)?;
    action_from_parsed_dep_info(compilation, &dep_info)
}

fn action_from_current_dep_info(
    compilation: &Compilation<'_>,
    dep_info: &Path,
) -> Result<(ActionCandidates, DiscoveredInputs)> {
    let dep_info = RustcDepInfo::read(dep_info)?;
    // Discovered first: a crate that cannot be keyed has to say so even when
    // its environment changed too, or it would miss the churn fallback for
    // uncacheable crates. A changed environment still refuses the lookup.
    let action = action_from_parsed_dep_info(compilation, &dep_info)?;
    verify_environment(&dep_info.environment)?;
    Ok(action)
}

fn action_from_parsed_dep_info(
    compilation: &Compilation<'_>,
    dep_info: &RustcDepInfo,
) -> Result<(ActionCandidates, DiscoveredInputs)> {
    let _phase = crate::phase_timing::phase("key");
    let Compilation {
        invocation,
        working_dir,
        portable,
        ..
    } = compilation;
    let discovered = invocation.discover_inputs_with_mappings(
        dep_info,
        working_dir,
        &portable.mappings,
        session::file_digest_cache(),
    )?;
    let mut context = base_action_context(compilation.rustc, working_dir, portable, invocation)?;
    // Only now, since the context notices saved SQLx queries that changed while
    // the crate compiled, and then the result must not be used at all.
    refuse_untracked_assembly(
        &working_dir.join(invocation.source()),
        dep_info
            .files
            .iter()
            .map(|file| working_dir.join(file))
            .collect::<Vec<_>>()
            .iter()
            .map(PathBuf::as_path),
    )?;
    discovered.clone().apply_to(&mut context)?;
    crate::proc_macro_identity::apply(&mut context.inputs);
    let candidates = ActionCandidates::build(compilation, context)?;
    Ok((candidates, discovered))
}

/// The key of the compilation that just ran, refusing one whose inputs no
/// longer match what the compiler read.
fn compiled_action(
    compilation: &Compilation<'_>,
    dep_info: &Path,
    started: SystemTime,
    snapshots: &std::io::Result<BTreeMap<PathBuf, FileSnapshot>>,
) -> Result<CacheDigest> {
    let snapshots = snapshots
        .as_ref()
        .map_err(|error| jdx_err::err!(error.to_string()))?;
    let (candidates, discovered) = action_from_dep_info(compilation, dep_info)?;
    verify_compiler_files(compilation)?;
    discovered.verify_not_modified_since_with_snapshots(started, snapshots)?;
    discovered.verify()?;
    Ok(candidates.literal.digest)
}

/// Key entries for what a compilation reads that neither its arguments nor
/// rustc's dep-info names.
#[derive(Default)]
struct UnrecordedInputs {
    environment: BTreeMap<String, Option<String>>,
    inputs: Vec<ActionInput>,
}

/// Find the unrecorded inputs of a compilation, or the reason it cannot be
/// cached. A compilation that has none keeps the key it always had.
fn unrecorded_inputs(
    rustc: &OsStr,
    working_dir: &Path,
    invocation: &RustcInvocation,
) -> Result<UnrecordedInputs> {
    let mut unrecorded = UnrecordedInputs::default();
    if invocation.targets_host_cpu() {
        let fingerprint = crate::host_cpu::fingerprint(rustc)
            .map_err(|error| BypassReason::HostCpuUnknown(format!("{error:#}")))?;
        unrecorded
            .environment
            .insert(crate::host_cpu::KEY.into(), Some(fingerprint));
    }
    if let Some(data) = crate::sqlx::query_inputs(invocation, working_dir)? {
        unrecorded
            .environment
            .insert(crate::sqlx::KEY.into(), Some(data.selection));
        unrecorded.inputs = data.inputs;
    }
    unrecorded
        .inputs
        .extend(crate::macro_files::package_input(invocation, working_dir)?);
    unrecorded
        .environment
        .extend(crate::embedded_paths::key_entries(
            invocation,
            crate::embedded_paths::moves_with_checkout(),
            std::env::vars_os(),
        ));
    unrecorded
        .environment
        .extend(compiler_files(rustc, working_dir, invocation)?);
    if cfg!(target_os = "linux")
        && invocation.links_natively()
        && let Some(value) = std::env::var_os("LD_RUN_PATH")
    {
        // GNU ld takes the program's run path from it when given no `-rpath`.
        // The debug form keeps values that are not UTF-8 apart. A source can
        // read the variable too, and dep-info then has it as written.
        unrecorded
            .environment
            .insert("mbx=LD_RUN_PATH".into(), Some(format!("{value:?}")));
    }
    Ok(unrecorded)
}

/// Key entries for the files rustc itself loads: a custom target specification,
/// and the libraries of an explicit `--sysroot`.
fn compiler_files(
    rustc: &OsStr,
    working_dir: &Path,
    invocation: &RustcInvocation,
) -> Result<BTreeMap<String, Option<String>>> {
    loaded_files(
        rustc,
        working_dir,
        invocation.target(),
        invocation.sysroot(),
        std::env::var_os("RUST_TARGET_PATH").as_deref(),
        || Ok(compiler_identity(rustc)?.host),
    )
}

/// [`compiler_files`] for a `--target` and `--sysroot` given to rustc or to a
/// rustdoc that runs on `host`. `program` is the one whose sysroot is searched
/// when there is no `--sysroot`.
pub(crate) fn loaded_files(
    program: &OsStr,
    working_dir: &Path,
    target: Option<&str>,
    sysroot: Option<&Path>,
    target_path: Option<&OsStr>,
    host: impl FnOnce() -> Result<String>,
) -> Result<BTreeMap<String, Option<String>>> {
    let mut files = BTreeMap::new();
    // Keyed by content alone: rustc records the target's name in what it
    // writes, never where it found the specification.
    if let NamedTarget::Specification(path) = named_target(program, target, sysroot, target_path) {
        let digest = CacheDigest::blake3_file(&path).map_err(|error| BypassReason::InputRead {
            path,
            message: error.to_string(),
        })?;
        files.insert("mbx=target-specification".into(), Some(digest.hash));
    }
    // A store path names one immutable directory, so its text is enough.
    if let Some(sysroot) = sysroot
        .map(|sysroot| working_dir.join(sysroot))
        .filter(|sysroot| !named_in_store(sysroot, Path::new(crate::linker::NIX_STORE)))
    {
        files.insert(
            "mbx=sysroot-libraries".into(),
            Some(sysroot_libraries(&sysroot, target, &host()?)?),
        );
    }
    Ok(files)
}

/// Whether the text of `path` names one directory in the immutable `store`.
///
/// Not if there is a `..` or a link on the way: one that leaves the store can
/// be pointed elsewhere without changing the text.
fn named_in_store(path: &Path, store: &Path) -> bool {
    path.strip_prefix(store).is_ok_and(|inside| {
        std::fs::canonicalize(store)
            .and_then(|store| Ok(std::fs::canonicalize(path)? == store.join(inside)))
            .unwrap_or(false)
    })
}

/// Refuse a compilation during which those files or the compiler changed. The
/// key is built from what the files hold now, and from the compiler as it was.
fn verify_compiler_files(compilation: &Compilation<'_>) -> Result<()> {
    if !identified_compiler(compilation.rustc)?
        .pins
        .iter()
        .all(PinnedFile::holds)
    {
        bail!("the compiler changed during the compilation");
    }
    let after = compiler_files(
        compilation.rustc,
        compilation.working_dir,
        compilation.invocation,
    )?;
    if after != compilation.compiler_files {
        bail!("the target specification or a sysroot library changed during the compilation");
    }
    Ok(())
}

/// Digest the libraries an explicit `--sysroot` supplies.
///
/// rustc loads them without naming them in dep-info, and the compiler's
/// identity covers only those of its own sysroot. Procedural macros load the
/// host's, everything else the target's.
fn sysroot_libraries(sysroot: &Path, target: Option<&str>, host: &str) -> Result<String> {
    let unreadable = |path: &Path, error: &dyn std::fmt::Display| BypassReason::InputRead {
        path: path.to_path_buf(),
        message: error.to_string(),
    };
    // A specification file's stem names its directory.
    let target = target.map(|target| match target.strip_suffix(".json") {
        Some(_) => Path::new(target).file_stem().unwrap_or_default(),
        None => OsStr::new(target),
    });
    let mut pending = BTreeSet::from([OsStr::new(host), target.unwrap_or(OsStr::new(host))])
        .into_iter()
        .map(|target| sysroot.join("lib/rustlib").join(target).join("lib"))
        .collect::<Vec<_>>();
    let mut files = BTreeSet::new();
    let mut visited = BTreeSet::new();
    while let Some(directory) = pending.pop() {
        let resolved = match std::fs::canonicalize(&directory) {
            Ok(resolved) => resolved,
            // A sysroot need not hold libraries for both.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(unreadable(&directory, &error).into()),
        };
        if !visited.insert(resolved) {
            continue;
        }
        let entries =
            std::fs::read_dir(&directory).map_err(|error| unreadable(&directory, &error))?;
        for entry in entries {
            let path = entry
                .map_err(|error| unreadable(&directory, &error))?
                .path();
            let metadata = std::fs::metadata(&path).map_err(|error| unreadable(&path, &error))?;
            if metadata.is_dir() {
                pending.push(path);
            } else {
                files.insert(path);
            }
        }
    }
    let digests =
        crate::build_script::compilation_file_digests(files, session::file_digest_cache())
            .map_err(|error| unreadable(sysroot, &error))?
            .into_iter()
            .map(|(path, digest)| {
                let name = path.strip_prefix(sysroot).unwrap_or(&path);
                (name.to_string_lossy().replace('\\', "/"), digest)
            })
            .collect::<Vec<_>>();
    Ok(CacheDigest::blake3(&canonical_json(&digests)?).hash)
}

/// Build the shared key context for dep-info and prediction lookups, including
/// the build-script input signature captured before OUT_DIR stabilization.
fn base_action_context(
    rustc: &OsStr,
    working_dir: &Path,
    portable: &Portable,
    invocation: &RustcInvocation,
) -> Result<ActionContext> {
    let _phase = crate::phase_timing::phase("key");
    let compiler = compiler_identity(rustc)?;
    let mut environment = compiler_environment(
        invocation.deployment_target_variables(&compiler.host),
        |name| std::env::var(name).ok(),
    );
    // A macOS link stores the objects its debug map names beside the program.
    // A result stored without them must not answer for one stored with them.
    // No variable a crate reads has `=` in its name, so this cannot collide.
    if cfg!(target_os = "macos") && invocation.links_natively() {
        environment.insert("mbx=debug-map-objects".into(), Some("1".into()));
    }
    let unrecorded = unrecorded_inputs(rustc, working_dir, invocation)?;
    environment.extend(unrecorded.environment);
    let mut context = ActionContext {
        compiler,
        working_dir: working_dir.to_path_buf(),
        path_mappings: portable.mappings.clone(),
        environment,
        portable_environment: BTreeSet::new(),
        inputs: unrecorded.inputs,
    };
    if let Some(inputs) = &portable.build_script_inputs {
        context.inputs.push(inputs.input.clone());
    }
    if Path::new(rustc).file_stem() == Some(OsStr::new("clippy-driver"))
        && let Some(path) = selected_clippy_config(working_dir)
    {
        context.inputs.push(ActionInput {
            digest: CacheDigest::blake3_file(&path)?,
            path,
        });
    }
    Ok(context)
}

/// Variables rustc reads itself rather than through `env!`, so dep-info never
/// records them, yet they change what every compilation produces.
///
/// `RUSTC_BOOTSTRAP` decides whether unstable features and `-Z` flags are
/// accepted, and how diagnostics describe them. Cargo sets it for every
/// standard library unit under `-Zbuild-std`, alongside
/// `-Zforce-unstable-if-unmarked`.
const COMPILER_ENVIRONMENT: [&str; 1] = ["RUSTC_BOOTSTRAP"];

/// The values this compilation runs with for [`COMPILER_ENVIRONMENT`] and for
/// `deployment_targets`, the Apple deployment-target variables its target
/// reads ([`RustcInvocation::deployment_target_variables`]).
///
/// A [`COMPILER_ENVIRONMENT`] variable enters the key only when set, so a
/// compilation that sets none keeps the key it always had. A value that is
/// not UTF-8 is left out, matching rustc, which reads these with
/// `std::env::var` and treats that as unset.
///
/// A deployment-target variable is recorded even when unset. Results stored
/// before these variables were keyed carry no trace of the value they were
/// built with, so a compilation that reads one must not share a key with
/// them, whatever its own value: left unset, it would otherwise restore an
/// object built for some explicit target in place of the compiler's default.
fn compiler_environment(
    deployment_targets: &[&str],
    lookup: impl Fn(&str) -> Option<String>,
) -> BTreeMap<String, Option<String>> {
    let compiler = COMPILER_ENVIRONMENT
        .into_iter()
        .filter_map(|name| lookup(name).map(|value| (name.into(), Some(value))));
    let deployment = deployment_targets
        .iter()
        .map(|name| ((*name).into(), lookup(name)));
    compiler.chain(deployment).collect()
}

/// Find the config Clippy would load before consulting stale dep-info.
///
/// Clippy records a loaded config in dep-info, but absence cannot be recorded.
/// Looking it up while constructing the base context makes a newly added or
/// newly higher-priority config change the action before an old result can be
/// restored.
fn selected_clippy_config(working_dir: &Path) -> Option<PathBuf> {
    let start = std::env::var_os("CLIPPY_CONF_DIR")
        .or_else(|| std::env::var_os("CARGO_MANIFEST_DIR"))
        .map_or_else(|| working_dir.to_path_buf(), PathBuf::from);
    let mut directory = std::fs::canonicalize(start).ok()?;
    loop {
        for name in [".clippy.toml", "clippy.toml"] {
            let path = directory.join(name);
            if path.is_file() {
                return Some(path);
            }
        }
        if !directory.pop() {
            return None;
        }
    }
}

/// Identify the linker, for the invocations whose key has to describe it.
///
/// Only a native link needs one, and probing costs several processes on the
/// first one, so nothing else pays for it.
///
/// A host that cannot be described is reported as a bypass rather than as a
/// failure: not knowing the linker is a reason this compilation cannot be
/// cached, which is what a bypass is, and reporting it as anything else leaves
/// it out of the summary and out of `mbx explain`.
/// Ask ld64 to strip this build's output directory from the debug map.
///
/// On macOS a linked binary records the absolute path and timestamp of every
/// object behind it, which is what makes a debug-info link unportable across
/// checkouts. The target root covers both the executable's output directory
/// and its dependencies, including sibling directories for examples. When
/// native links are being cached on this platform, the shim appends the
/// prefix itself rather than asking anyone to discover it. An invocation that
/// already carries one keeps what its caller chose, and an invocation without
/// an output directory has no linker to hand this to.
///
/// Read straight off the argument list, because this runs before anything
/// parses: the parser's own debug-map rule is exactly what the flag
/// satisfies, so it has to be present going in.
fn with_oso_prefix(arguments: &[OsString], cache_links: bool) -> Cow<'_, [OsString]> {
    if !cfg!(target_os = "macos") || !cache_links {
        return Cow::Borrowed(arguments);
    }
    let mut out_dir = None;
    for (index, argument) in arguments.iter().enumerate() {
        let Some(argument) = argument.to_str() else {
            continue;
        };
        if argument.contains("-oso_prefix,") {
            return Cow::Borrowed(arguments);
        }
        // Only a host link is ld64's to read. An explicit `--target` never
        // classifies as one -- wasm links in particular stay cacheable -- and
        // handing those invocations this flag would turn it into the
        // unmodeled link argument that bypasses them.
        if argument == "--target" || argument.starts_with("--target=") {
            return Cow::Borrowed(arguments);
        }
        if argument == "--out-dir" {
            out_dir = arguments.get(index + 1).map(PathBuf::from);
        } else if let Some(value) = argument.strip_prefix("--out-dir=") {
            out_dir = Some(PathBuf::from(value));
        }
    }
    let Some(out_dir) = out_dir.filter(|out_dir| out_dir.is_absolute()) else {
        return Cow::Borrowed(arguments);
    };
    // Examples link rlibs from the sibling deps directory, and build scripts
    // can live further below build/. Strip the shared target root rather than
    // only the directory receiving this particular executable.
    // The profile directory, not the target root: the debug map then names
    // `deps/x.o` in every profile that shares the link.
    let prefix = crate::cargo_layout::profile_dir(&out_dir)
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os(session::TARGET_DIR_ENV)
                .map(PathBuf::from)
                .filter(|root| root.is_absolute() && out_dir.starts_with(root))
        })
        .unwrap_or_else(|| out_dir.clone());
    // ld64 resolves archive paths through Cargo's target symlink before
    // recording them, so the prefix must use the same physical spelling.
    let prefix = std::fs::canonicalize(&prefix).unwrap_or(prefix);
    let mut extended = arguments.to_vec();
    // Direct object paths use rustc's output spelling while archive paths are
    // canonicalized by ld64. Give both the same spelling so one prefix covers
    // them. This still writes through Cargo's target symlink to the same files.
    // No crate type at all is rustc's default `bin`, as for `harness = false`.
    let names_crate_type = arguments.iter().any(|argument| {
        argument == "--crate-type"
            || argument
                .to_str()
                .is_some_and(|argument| argument.starts_with("--crate-type="))
    });
    // A metadata-only check of such a unit links nothing, so it keeps its spelling.
    // rustc combines repeated `--emit` flags; with none it emits `link`.
    let mut emit_kinds = Vec::new();
    for (index, argument) in arguments.iter().enumerate() {
        let kinds = if argument == "--emit" {
            arguments.get(index + 1).and_then(|kinds| kinds.to_str())
        } else {
            argument.to_str().and_then(|a| a.strip_prefix("--emit="))
        };
        emit_kinds.extend(kinds.into_iter().flat_map(|kinds| kinds.split(',')));
    }
    let emits_link = emit_kinds.is_empty()
        || emit_kinds
            .iter()
            .any(|emit| emit.split('=').next() == Some("link"));
    let native_output = (!names_crate_type && emits_link)
        || arguments.iter().enumerate().any(|(index, argument)| {
            argument == "--test"
                || matches!(
                    argument.to_str(),
                    Some("--crate-type=bin" | "--crate-type=proc-macro")
                )
                || (argument == "--crate-type"
                    && arguments
                        .get(index + 1)
                        .is_some_and(|value| matches!(value.to_str(), Some("bin" | "proc-macro"))))
        });
    if native_output && let Ok(output) = std::fs::canonicalize(&out_dir) {
        for index in 0..extended.len() {
            if extended[index] == "--out-dir" {
                if let Some(value) = extended.get_mut(index + 1) {
                    *value = output.as_os_str().to_owned();
                }
            } else if extended[index]
                .to_str()
                .is_some_and(|arg| arg.starts_with("--out-dir="))
            {
                let mut value = OsString::from("--out-dir=");
                value.push(&output);
                extended[index] = value;
            }
        }
    }
    extended.push(format!("-Clink-arg=-Wl,-oso_prefix,{}/", prefix.display()).into());
    Cow::Owned(extended)
}

/// The linker of a native link, and the state [`verify_driver_link`] compares.
fn linker_for(
    invocation: &RustcInvocation,
    rustc: &OsStr,
) -> Result<(Option<LinkerIdentity>, Option<String>)> {
    if !invocation.links_natively() {
        return Ok((None, None));
    }
    if cfg!(windows)
        && let Some(name) = linker_option_variable(|name| std::env::var_os(name))
    {
        return Err(BypassReason::UnportableNativeLink(format!(
            "`{name}` adds options to the linker's command line"
        ))
        .into());
    }
    let identity = driver_link_mode(invocation, rustc).and_then(|mode| {
        crate::linker::identity_for(
            invocation.linker_override(),
            invocation.fuse_ld(),
            mode.as_ref()
                .map(|mode| mode.iter().map(String::as_str).collect::<Vec<_>>())
                .as_deref(),
            &invocation.driver_prefixes(),
            rustc,
            invocation.sysroot(),
        )
    });
    match identity {
        Ok((identity, state)) => Ok((Some(identity), state)),
        Err(error) => Err(BypassReason::UnportableNativeLink(format!(
            "the linker could not be identified: {error:#}"
        ))
        .into()),
    }
}

/// The variable that adds options to every `link.exe` and `lld-link` command
/// line, if one is set. An option can name files, so the text would not be
/// enough to key.
fn linker_option_variable(lookup: impl Fn(&str) -> Option<OsString>) -> Option<&'static str> {
    ["LINK", "_LINK_"]
        .into_iter()
        .find(|name| lookup(name).is_some_and(|value| !value.is_empty()))
}

/// The options that say which kind of link this is, where the linker for it is
/// the one the driver runs by itself.
///
/// A rustc that does not say how it links is an error, which refuses the link:
/// a guess would describe the wrong one on some hosts.
fn driver_link_mode(invocation: &RustcInvocation, rustc: &OsStr) -> Result<Option<Vec<String>>> {
    if !cfg!(target_os = "linux") || !invocation.links_natively() || invocation.fuse_ld().is_some()
    {
        return Ok(None);
    }
    if let Some(mode) = invocation.driver_link_mode() {
        return Ok(Some(mode.into_iter().map(str::to_owned).collect()));
    }
    let host = host_link(rustc)?;
    // rustc reads a flavor without LLD from the name `gcc` or `clang`, and
    // none from `cc`. No other override gets an identity.
    let default_driver = invocation.linker_override().is_none_or(|linker| {
        crate::linker::unix_driver(linker) == Some(crate::linker::UnixDriver::Default)
    });
    if host.bundled_lld && default_driver {
        return Ok(None);
    }
    if invocation.uses_linker_plugin_lto() {
        bail!("the linker the driver runs looks for an LTO plugin by itself");
    }
    let kind = invocation.native_link_mode(host.static_libc, host.static_pie);
    let mut mode = host.machine;
    mode.extend(kind.into_iter().map(str::to_owned));
    Ok(Some(mode))
}

/// How rustc links for its host unless told otherwise.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct HostLink {
    /// It tells `cc` to run the LLD in the toolchain, which the compiler's own
    /// identity then covers.
    bundled_lld: bool,
    /// Programs link libc statically, as on musl.
    static_libc: bool,
    /// A static program can be position-independent.
    static_pie: bool,
    /// Options that tell the driver which machine to link for, like `-m64`.
    machine: Vec<String>,
}

/// Ask rustc how it links for its host, once per toolchain.
///
/// Neither the host nor the files in the sysroot say whether it selects LLD:
/// the default changed in 1.90 on `x86_64-unknown-linux-gnu` alone, a
/// distribution can build rustc without it, and other toolchains ship an LLD
/// they do not select. The target specification does say.
fn host_link(rustc: &OsStr) -> Result<HostLink> {
    let executable = resolve_executable(rustc)?;
    let toolchain = ["RUSTUP_HOME", "RUSTUP_TOOLCHAIN"]
        .into_iter()
        .map(|name| (name.to_owned(), std::env::var(name).ok()))
        .collect::<BTreeMap<_, _>>();
    let mut environment = toolchain.clone();
    // Keeps the answer apart from the version recorded for the same binary.
    environment.insert("MBX_RUSTC_HOST_LINK".into(), Some("1".into()));
    let responses = session::request_agent(&[AgentRequest::FindExecutableIdentity {
        executable: executable.clone(),
        environment: environment.clone(),
    }])?;
    if let Some(AgentResponse::ExecutableIdentity {
        stdout: Some(recorded),
    }) = responses.into_iter().next()
    {
        return serde_json::from_slice(&recorded).wrap_err("invalid recorded host link");
    }
    // Described before rustc runs, as for its version.
    let pins = compiler_identity_pins(&executable);
    let mut command = Command::new(&executable);
    // Printing the specification is unstable, and changes nothing a build of
    // stable rustc produces.
    command
        .args(["-Zunstable-options", "--print=target-spec-json"])
        .env("RUSTC_BOOTSTRAP", "1");
    for (name, value) in &toolchain {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    let output = crate::phase_timing::measure("compiler", || command.output())
        .wrap_err("failed to query rustc's target specification")?;
    if !output.status.success() {
        bail!(
            "rustc printed no target specification: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let link = parse_host_link(&output.stdout)?;
    session::request_agent(&[AgentRequest::StoreExecutableIdentity {
        executable,
        environment,
        stdout: canonical_json(&link)?,
        pins,
    }])?;
    Ok(link)
}

fn parse_host_link(specification: &[u8]) -> Result<HostLink> {
    let specification: serde_json::Value =
        serde_json::from_slice(specification).wrap_err("invalid target specification")?;
    let flavor = specification["linker-flavor"]
        .as_str()
        .ok_or_else(|| jdx_err::err!("the target specification names no linker flavor"))?;
    // The others are the same for every link of this rustc, whose identity is
    // in the key, and do not change which linker runs.
    let machine = specification["pre-link-args"]["gnu-cc"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|option| option.as_str())
        .filter(|option| option.starts_with("-m"))
        .map(str::to_owned)
        .collect();
    // rustc leaves out an option that has its default, which is false here.
    let enabled = |option: &str| specification[option].as_bool().unwrap_or(false);
    Ok(HostLink {
        bundled_lld: flavor.contains("lld"),
        static_libc: enabled("crt-static-default"),
        static_pie: enabled("static-position-independent-executables"),
        machine,
    })
}

/// Refuse to store a link whose driver would now run another one, or whose
/// linker or configuration was touched since the driver was asked.
///
/// The driver was asked before rustc ran it, and `state` is from then. A file
/// replaced in between leaves an output that the key does not describe, even
/// if it was put back.
fn verify_driver_link(compilation: &Compilation<'_>, state: Option<&str>) -> Result<()> {
    if driver_link_mode(compilation.invocation, compilation.rustc)?.is_none() {
        return Ok(());
    }
    let (linker, now) = linker_for(compilation.invocation, compilation.rustc)?;
    if linker != compilation.linker || now.as_deref() != state {
        bail!("the linker driver's default link changed while rustc ran");
    }
    Ok(())
}

fn record_prediction(
    compilation: &Compilation<'_>,
    action: &CacheDigest,
    discovered: &DiscoveredInputs,
    timing: &CompileTiming,
    flight: Option<&crate::scheduler::Flight>,
    remote_claim: Option<&str>,
) {
    let _phase = crate::phase_timing::phase("predict");
    let result = (|| {
        let invocation = compilation.invocation;
        let context = base_action_context(
            compilation.rustc,
            compilation.working_dir,
            compilation.portable,
            compilation.invocation,
        )?;
        // Recompute after compilation so a symlink retargeted while waiting
        // for scheduler admission does not record under a stale pre-wait key.
        let invocation_digest = invocation.invocation_digest(&context)?;
        let mut prediction = invocation.prediction(&context, discovered)?;
        prediction.compiler_duration_ns = timing.duration_ns;
        prediction.compiler_cpu_ns = timing.cpu_ns;
        prediction.crate_name.clone_from(&timing.crate_name);
        let payload = String::from_utf8(canonical_json(&prediction)?)?;
        // Anyone waiting on this flight -- and any later build of the same
        // invocation -- restores through this instead of compiling.
        if let Some(flight) = flight {
            flight.leave(&payload);
        }
        record_prediction_value(
            compilation,
            invocation_digest.clone(),
            action.clone(),
            payload.clone(),
        );
        if let Some(claim) = remote_claim {
            let prediction = ActionPrediction {
                invocation: invocation_digest,
                action: action.clone(),
                adapter: "rustc".into(),
                payload,
            };
            let _ = session::request_agent(&[AgentRequest::CompleteActionPromise {
                claim: claim.to_string(),
                prediction,
            }]);
        }
        Result::<()>::Ok(())
    })();
    if let Err(error) = result {
        warn_prediction_not_recorded(compilation.invocation.crate_name(), &error);
    }
}

/// How long the compilation behind this invocation's prediction took.
fn predicted_compiler_duration(invocation: &CacheDigest) -> Option<std::time::Duration> {
    let responses = session::request_agent(&[AgentRequest::FindActionPrediction {
        task: prediction_task(invocation),
        invocation: invocation.clone(),
    }])
    .ok()?;
    let Some(AgentResponse::ActionPrediction {
        prediction: Some(prediction),
    }) = responses.into_iter().next()
    else {
        return None;
    };
    let payload: RustcInputPrediction = serde_json::from_str(&prediction.payload).ok()?;
    (payload.compiler_duration_ns > 0)
        .then(|| std::time::Duration::from_nanos(payload.compiler_duration_ns))
}

/// The machine-wide flight this compilation occupies, and the invocation
/// digest its prediction is recorded under.
struct InvocationFlight {
    flight: crate::scheduler::Flight,
    invocation: CacheDigest,
    /// Whether this is a workspace crate's flight, keyed by action.
    workspace: bool,
}

/// Join the flight for this compilation, when one can be keyed.
///
/// A dependency outside the workspace is keyed by its invocation. Edited
/// checkouts pass a workspace crate the same arguments, so its flight is keyed
/// by the action key the lookup missed: builds wait only for one whose
/// predicted inputs match theirs. A crate that compiles with incremental state
/// joins no flight, since a restored result carries none.
///
/// `None` also covers a workspace crate with nothing to predict its inputs
/// from, an invocation whose digest cannot be built, and a machine with
/// scheduling off.
fn join_flight(compilation: &Compilation<'_>) -> Option<InvocationFlight> {
    let invocation = compilation.invocation_digest().ok()?;
    let crate_name = compilation.invocation.crate_name();
    let workspace = session::workspace::compiling_member();
    let flight = if workspace {
        let missed = compilation.missed.borrow().clone()?;
        // A lookup keyed from dep-info read no prediction, so fetch the
        // duration here: it sets how long a waiter waits for a new key.
        crate::scheduler::workspace_flight(
            &missed.hash,
            crate_name,
            predicted_compiler_duration(&invocation),
        )?
    } else {
        crate::scheduler::flight("rustc", &invocation.hash, crate_name)?
    };
    Some(InvocationFlight {
        flight,
        invocation,
        workspace,
    })
}

/// Restore through the prediction a flight left behind.
///
/// The payload gets exactly the treatment a manifest prediction does --
/// canonical-form check, every input rehashed, the store consulted -- so the
/// worst a stale or foreign record can do is miss.
#[allow(clippy::too_many_arguments)]
fn restore_flight_prediction(
    compilation: &Compilation<'_>,
    outputs: &RustcOutputs,
    invocation_digest: &CacheDigest,
    payload: &str,
    action_lookup_attempted: &mut bool,
    learned_enabled: bool,
    learned: &mut LearnedPlan,
    diagnostic: Option<&mut Option<ActionDiagnostic>>,
) -> Result<Option<CachedCompilation>> {
    let context = base_action_context(
        compilation.rustc,
        compilation.working_dir,
        compilation.portable,
        compilation.invocation,
    )?;
    restore_prediction_payload(
        compilation,
        outputs,
        context,
        invocation_digest,
        payload,
        None,
        // The build this one waited for may have stored a key that missed.
        None,
        true,
        action_lookup_attempted,
        learned_enabled,
        learned,
        diagnostic,
    )
}

/// Refresh the stored prediction behind a hit and recover the timing it holds.
///
/// A hit is recorded even when its prediction is byte-for-byte unchanged. The
/// task manifest merge makes that an idempotent write, while the run's exact
/// prediction set becomes its build receipt and must include restored actions.
fn refresh_prediction(
    compilation: &Compilation<'_>,
    action: &CacheDigest,
    discovered: &DiscoveredInputs,
) -> Result<CompileTiming> {
    let context = base_action_context(
        compilation.rustc,
        compilation.working_dir,
        compilation.portable,
        compilation.invocation,
    )?;
    let invocation_digest = compilation.invocation_digest_with(&context)?;
    let task = prediction_task(&invocation_digest);
    let responses = session::request_agent(&[AgentRequest::FindActionPrediction {
        task,
        invocation: invocation_digest.clone(),
    }])?;
    let Some(response) = responses.into_iter().next() else {
        bail!("cache agent did not return an action prediction response");
    };
    let stored = match response {
        AgentResponse::ActionPrediction { prediction } => prediction,
        AgentResponse::Error { message } => bail!(message),
        _ => bail!("cache agent returned an unexpected action prediction response"),
    };
    let timing = match &stored {
        Some(stored) => decode_prediction_timing(stored, &invocation_digest)?,
        None => CompileTiming::default(),
    };
    // Recording stays best-effort and separate from the timing, which the
    // caller credits to this hit either way. A prediction that cannot be
    // rebuilt costs the next build a lookup; it does not make the time this
    // build just saved any less real.
    let recorded = (|| {
        let mut prediction = compilation.invocation.prediction(&context, discovered)?;
        prediction.compiler_duration_ns = timing.duration_ns;
        prediction.compiler_cpu_ns = timing.cpu_ns;
        prediction.crate_name.clone_from(&timing.crate_name);
        let payload = String::from_utf8(canonical_json(&prediction)?)?;
        record_prediction_value(compilation, invocation_digest, action.clone(), payload);
        Result::<()>::Ok(())
    })();
    if let Err(error) = recorded {
        warn_prediction_not_recorded(compilation.invocation.crate_name(), &error);
    }
    Ok(timing)
}

/// The current-version form of an older prediction this build just restored
/// through, so a manifest whose crates keep hitting still learns which
/// prefetch group each belongs to.
fn grouped_prediction_payload(
    restored: &RustcInputPrediction,
    invocation: &RustcInvocation,
) -> Option<String> {
    let grouped = restored.with_prefetch_group(invocation.prefetch_group())?;
    String::from_utf8(canonical_json(&grouped).ok()?).ok()
}

fn decode_prediction_timing(
    prediction: &ActionPrediction,
    invocation: &CacheDigest,
) -> Result<CompileTiming> {
    if prediction.adapter != "rustc" || prediction.invocation != *invocation {
        bail!("cache agent returned an incompatible rustc timing prediction");
    }
    let timing: RustcInputPrediction = serde_json::from_str(&prediction.payload)?;
    if !matches!(timing.version, 2..=mbx_cache_rustc::PREDICTION_VERSION)
        || timing.crate_name.len() > 256
        || timing.crate_name.contains(['\0', '\n', '\r'])
        || String::from_utf8(canonical_json(&timing)?)? != prediction.payload
    {
        bail!("cache agent returned an invalid rustc timing prediction");
    }
    Ok(CompileTiming {
        crate_name: timing.crate_name,
        duration_ns: timing.compiler_duration_ns,
        cpu_ns: timing.compiler_cpu_ns,
    })
}

fn record_prediction_value(
    compilation: &Compilation<'_>,
    invocation: CacheDigest,
    action: CacheDigest,
    payload: String,
) {
    let crate_name = compilation.invocation.crate_name();
    let result = (|| {
        let task = prediction_task(&invocation);
        let responses = session::request_agent(&[AgentRequest::RecordActionPrediction {
            task,
            prediction: ActionPrediction {
                invocation,
                action,
                adapter: "rustc".into(),
                payload,
            },
        }])?;
        match responses.into_iter().next() {
            Some(AgentResponse::ActionPredictionRecorded) => {
                // Only once the agent took the prediction: a compiler record
                // says a prediction of this kind was recorded with it.
                if let Some(record) = compilation_record(COMPILATION_RECORDED, compilation) {
                    let _ = session::request_agent(&[record]);
                }
                Ok(())
            }
            Some(AgentResponse::Error { message }) => bail!(message),
            _ => bail!("cache agent returned an unexpected prediction response"),
        }
    })();
    if let Err(error) = result {
        warn_prediction_not_recorded(crate_name, &error);
    }
}

/// Name the crate whose prediction was lost. Without it the warning says only
/// that one compilation out of thousands failed to record, which is not enough
/// to reproduce or to tell whether the same crate fails on every build.
fn warn_prediction_not_recorded(crate_name: &str, error: &jdx_err::Report) {
    session::report_shim_warning(&format!(
        "action prediction for {crate_name} was not recorded: {error:#}"
    ));
}

/// Select the session run, or a bounded persistent-manifest shard when this
/// shim was installed directly in Cargo configuration.
pub(crate) fn prediction_task(invocation: &CacheDigest) -> String {
    std::env::var(session::BUILD_ENV).unwrap_or_else(|_| {
        // A global manifest would eventually hit the prediction count limit.
        // Sharding by the invocation digest keeps related reads and writes
        // together while bounding each manifest independently.
        let shard = invocation.hash.get(..2).unwrap_or(&invocation.hash);
        CacheDigest::blake3(format!("standalone-predictions-v1\0{shard}").as_bytes()).hash
    })
}

/// Report a compilation's kind and compiler under the reserved debug `target`.
///
/// Only within a build session: that is what owns a summary, and the task its
/// predictions belong to is the session's.
fn compilation_record(target: &str, compilation: &Compilation<'_>) -> Option<AgentRequest> {
    let identity = compiler_identity(compilation.rustc).ok()?;
    let kind = compilation_kind(
        compilation.arguments,
        compilation.invocation,
        identity.driver.as_deref(),
    );
    debug_record(target, kind, &identity)
}

/// [`compilation_record`] for a build-script run, from the environment Cargo
/// runs the script in.
///
/// A run is found by the action of the binary it runs, which the compiler
/// built, so a compiler change leaves these predictions unusable too. The kind
/// is the target and profile the script is told about.
pub(crate) fn build_script_run_record(target: &str) -> Option<AgentRequest> {
    let identity = compiler_identity(&std::env::var_os("RUSTC")?).ok()?;
    let setting = |name| std::env::var(name).unwrap_or_default();
    let kind = format!(
        "build-script-run;{};{};{}",
        setting("TARGET"),
        setting("OPT_LEVEL"),
        setting("DEBUG"),
    );
    debug_record(target, kind, &identity)
}

fn debug_record(target: &str, kind: String, identity: &CompilerIdentity) -> Option<AgentRequest> {
    let record = CompilationRecord {
        task: std::env::var(session::BUILD_ENV).ok()?,
        kind,
        compiler: compiler_label(&identity.rustc_version).to_string(),
    };
    Some(AgentRequest::RecordDebug {
        target: target.into(),
        message: serde_json::to_string(&record).ok()?,
    })
}

/// What a compilation is, apart from the crate and the compiler: the driver,
/// the kind of unit, what it emits, and the profile's build settings.
///
/// This is what separates a toolchain change from a command a workspace has
/// not run before. A Clippy run after `cargo test` compiles check units that
/// were never recorded, and a release build after a dev build compiles units
/// in a profile that was never recorded; neither is a compiler change. Crate
/// names, features, and paths are left out. Every crate the workspace compiles
/// shares a few kinds, and a summary only needs to know that its kind was
/// recorded before.
fn compilation_kind(
    arguments: &[OsString],
    invocation: &RustcInvocation,
    driver: Option<&str>,
) -> String {
    let driver = driver
        .and_then(|driver| driver.split_whitespace().next())
        .unwrap_or("rustc");
    // Cargo moves a long command line into an `@argfile`, unit kind and
    // outputs with it.
    let arguments = &profile_arguments(arguments);
    let unit = compiler_unit_kind(arguments, invocation.crate_name());
    let mut emit = BTreeSet::new();
    for (index, argument) in arguments.iter().enumerate() {
        let value = argument
            .to_str()
            .and_then(|argument| argument.strip_prefix("--emit="))
            .or_else(|| {
                (argument == "--emit")
                    .then(|| arguments.get(index + 1).and_then(|value| value.to_str()))
                    .flatten()
            });
        if let Some(value) = value {
            // `--emit=link=path` names where an output goes, not what it is.
            emit.extend(
                value
                    .split(',')
                    .map(|kind| kind.split('=').next().unwrap_or(kind)),
            );
        }
    }
    format!(
        "{driver};{};{};{}",
        unit.as_deref().unwrap_or("other"),
        emit.into_iter().collect::<Vec<_>>().join(","),
        invocation.prefetch_group(),
    )
}

/// The first line of `rustc -vV`, which names the release and its commit:
/// `rustc 1.95.0 (59807616e 2026-04-28)`.
fn compiler_label(rustc_version: &str) -> &str {
    rustc_version.split("; ").next().unwrap_or(rustc_version)
}

fn verify_environment(environment: &BTreeMap<String, Option<String>>) -> Result<()> {
    for (name, expected) in environment {
        let actual = std::env::var_os(name)
            .map(|value| {
                value.into_string().map_err(|_| {
                    jdx_err::err!("compiler environment input is not valid UTF-8: {name}")
                })
            })
            .transpose()?;
        if &actual != expected {
            bail!("compiler environment input changed: {name}");
        }
    }
    Ok(())
}

fn restore_result(
    action: &RustcAction,
    outputs: &RustcOutputs,
    discovered: &DiscoveredInputs,
    restore_outputs: bool,
    mappings: &[PathMapping],
    unit_kind: Option<&str>,
    split_dwarf: bool,
) -> Result<Option<CachedCompilation>> {
    let _phase = crate::phase_timing::phase("restore");
    let responses = session::request_agent(&[AgentRequest::FindActionResult {
        action: action.digest.clone(),
    }])?;
    let Some(response) = responses.into_iter().next() else {
        bail!("cache agent did not return an action lookup response");
    };
    let result = match response {
        AgentResponse::ActionResult { result } => match result {
            Some(result) => result,
            None => return Ok(None),
        },
        AgentResponse::Error { message } => bail!(message),
        _ => bail!("cache agent returned an unexpected action lookup response"),
    };
    if result.version != 1 || result.action != action.digest {
        bail!("cached rustc action result has an invalid identity");
    }
    let metadata_digest = result
        .metadata
        .ok_or_else(|| jdx_err::err!("cached rustc action result has no metadata"))?;
    let output_root_digest = result
        .output_root
        .ok_or_else(|| jdx_err::err!("cached rustc action result has no output root"))?;
    let roots = find_blobs(&[
        action.digest.clone(),
        metadata_digest.clone(),
        output_root_digest.clone(),
    ])?;
    let cached_action = read_verified_blob(&roots[0], &action.digest, "action descriptor")?;
    if cached_action != action.bytes {
        bail!("cached rustc action descriptor does not match the invocation");
    }
    let metadata: RustcMetadata =
        read_canonical_blob(&roots[1], &metadata_digest, "rustc metadata")?;
    if metadata.version != 1 || metadata.kind != "rustc" {
        bail!("cached rustc metadata is unsupported");
    }
    let directory: CacheDirectory =
        read_canonical_blob(&roots[2], &output_root_digest, "output directory")?;
    let state_directory = directory
        .directories
        .first()
        .map(|child| child.digest.clone());
    let files = validated_outputs_with_dwarf(directory, outputs, split_dwarf)?;
    let restored_output_files = files.len().try_into().unwrap_or(u64::MAX);
    let restored_output_bytes = files.iter().fold(0_u64, |total, (node, _)| {
        total.saturating_add(node.digest.size)
    });

    let mut digests = vec![metadata.stdout.clone(), metadata.stderr.clone()];
    digests.extend(files.iter().map(|(node, _)| node.digest.clone()));
    digests.extend(state_directory.clone());
    let blobs = find_blobs(&digests)?;
    // Fetched into the store, as the rest of the tree is, so the result held
    // there is complete; never written into the target directory.
    if let (Some(digest), Some(path)) = (&state_directory, blobs.last()) {
        require_state_record(path, digest)?;
    }
    let paths = OutputPaths::new(mappings);
    let stdout = paths.denormalize(&read_verified_blob(&blobs[0], &metadata.stdout, "stdout")?);
    let stderr = paths.denormalize(&read_verified_blob(&blobs[1], &metadata.stderr, "stderr")?);

    let materialization_started = Instant::now();
    std::fs::create_dir_all(&outputs.directory)?;
    // Objects an earlier build of this program left behind go once the
    // restored ones are in place, as they do after a compilation. Only a
    // result holding objects brings new ones: a build script's stay as linked.
    let superseded =
        if restore_outputs && files.iter().any(|(node, _)| node.name.ends_with(".rcgu.o")) {
            let arguments = std::env::args_os().collect::<Vec<_>>();
            crate::object_cleanup::ObjectSnapshot::before_compiling(
                &profile_arguments(&arguments),
                &std::env::current_dir()?,
            )
        } else {
            None
        };
    let staging = tempfile::tempdir_in(&outputs.directory)?;
    let mut staged = Vec::with_capacity(files.len());
    let mut restore = RestoreStats {
        output_files: restored_output_files,
        output_bytes: restored_output_bytes,
        ..RestoreStats::default()
    };
    let mut cached_outputs = Vec::with_capacity(files.len());
    let mut restamped_sources: Vec<(PathBuf, CacheDigest)> = Vec::new();
    for (index, ((node, destination), source)) in files.into_iter().zip(&blobs[2..]).enumerate() {
        // The dep-info was stored in placeholder form, so it is written out
        // rather than cloned: what belongs on disk is this checkout's spelling
        // of it, with this compilation's environment values, and that is what
        // the verification below must compare against.
        if destination == outputs.dep_info {
            let bytes = restore_environment(
                &denormalize_output_text(
                    &read_verified_blob(source, &node.digest, "dep-info")?,
                    mappings,
                ),
                &discovered.environment,
            )?;
            let digest = CacheDigest::blake3(&bytes);
            cached_outputs.push(CachedOutput {
                path: destination.clone(),
                digest: digest.clone(),
                executable: node.executable,
                mode: node.mode,
            });
            // A dep-info already spelling exactly this stays in place for the
            // same reason a matching artifact does below.
            if restore_outputs
                && std::fs::read(&destination).is_ok_and(|existing| existing == bytes)
            {
                mark_output_restored(&destination)?;
                restore.reused_output_files = restore.reused_output_files.saturating_add(1);
                restore.reused_output_bytes = restore
                    .reused_output_bytes
                    .saturating_add(bytes.len().try_into().unwrap_or(u64::MAX));
                continue;
            }
            let temporary = staging.path().join(format!("output-{index}"));
            std::fs::write(&temporary, &bytes)?;
            let temporary = tempfile::TempPath::try_from_path(temporary)?;
            apply_file_mode(&temporary, node.mode, node.executable)?;
            restore.copied_output_files = restore.copied_output_files.saturating_add(1);
            restore.copied_output_bytes = restore
                .copied_output_bytes
                .saturating_add(bytes.len().try_into().unwrap_or(u64::MAX));
            staged.push((temporary, destination));
            continue;
        }
        cached_outputs.push(CachedOutput {
            path: destination.clone(),
            digest: node.digest.clone(),
            executable: node.executable,
            mode: node.mode,
        });
        let may_link = output_may_be_linked(unit_kind, outputs, &destination);
        let fast_replace = may_link && session::restore_hardlink_requested();
        // Avoid copying bytes that are already here, but still make the output
        // look freshly produced. Cargo only invoked rustc because this unit
        // was stale; leaving its old mtime behind lets a newer dependency keep
        // the same unit stale forever, even though this cache hit rebuilt it
        // logically. Cargo writes the unit fingerprint after rustc returns, so
        // touching it here preserves the same ordering as a real compilation.
        if restore_outputs
            // One linked into another target directory too is replaced
            // instead, so the new time stays in this one. Check this before
            // consulting the ledger or hashing the destination.
            && crate::materialize::may_restamp(&destination, source)
            && output_already_in_place_checked(
                &node,
                &destination,
                session::file_digest_cache(),
                !fast_replace,
            )
        {
            mark_output_restored(&destination)?;
            restamped_sources.push((source.clone(), node.digest.clone()));
            restore.reused_output_files = restore.reused_output_files.saturating_add(1);
            restore.reused_output_bytes =
                restore.reused_output_bytes.saturating_add(node.digest.size);
            continue;
        }
        let (temporary, materialization) =
            stage_verified_cached_output(staging.path(), index, source, &node, may_link)?;
        match materialization {
            Materialization::Reflink => {
                restore.reflinked_output_files = restore.reflinked_output_files.saturating_add(1);
                restore.reflinked_output_bytes = restore
                    .reflinked_output_bytes
                    .saturating_add(node.digest.size);
            }
            Materialization::Hardlink => {
                restamped_sources.push((source.clone(), node.digest.clone()));
                restore.hardlinked_output_files = restore.hardlinked_output_files.saturating_add(1);
                restore.hardlinked_output_bytes = restore
                    .hardlinked_output_bytes
                    .saturating_add(node.digest.size);
            }
            Materialization::Copy => {
                restore.copied_output_files = restore.copied_output_files.saturating_add(1);
                restore.copied_output_bytes =
                    restore.copied_output_bytes.saturating_add(node.digest.size);
            }
        }
        staged.push((temporary, destination));
    }
    let staged = StagedOutputs {
        directory: staging,
        files: staged,
    };

    // The inputs were hashed moments ago in this same process to build the
    // action key, and nothing is published here, so rehashing them
    // (`discovered.verify()`) guards nothing: an input changing mid-restore is
    // the same width of race a real compile has with cargo's own freshness
    // check, and the next build degrades it to a miss. On a warm build that
    // second pass re-reads every source and upstream rlib per hit, which is
    // most of the restore.
    verify_environment(&discovered.environment)?;
    finalize_restored_outputs(staged, restore_outputs)?;
    if restore_outputs {
        record_output_digests_with_sources(&cached_outputs, &restamped_sources);
    }
    if let Some(snapshot) = superseded {
        snapshot.remove_superseded(&std::process::ExitStatus::default());
    }
    restore.duration_ns = materialization_started
        .elapsed()
        .as_nanos()
        .try_into()
        .unwrap_or(u64::MAX);
    Ok(Some(CachedCompilation {
        action: action.digest.clone(),
        stdout,
        stderr,
        outputs: cached_outputs,
        restore,
    }))
}

/// Make an output already holding the cached bytes look freshly produced.
///
/// Through the same read-only open a restore uses: an output a previous hit
/// hard linked is the store's object and carries its read-only mode, and
/// demanding write access here would turn the cheapest kind of hit -- the
/// bytes are already in place -- into a dropped restore and a real compile.
fn mark_output_restored(path: &Path) -> Result<()> {
    crate::materialize::set_modified_now(path)
}

/// Whether the destination already holds exactly the bytes this hit would
/// place there.
///
/// The session ledger answers without a read when it can; otherwise the file
/// is read once and hashed, which costs what the copy it replaces would have
/// cost. A ledger entry whose digest disagrees is a content difference already
/// proven, so it refuses without reading either.
pub(crate) fn output_already_in_place(
    node: &CacheFileNode,
    destination: &Path,
    digests: &dyn mbx_cache_core::FileDigestCache,
) -> bool {
    output_already_in_place_checked(node, destination, digests, true)
}

fn output_already_in_place_checked(
    node: &CacheFileNode,
    destination: &Path,
    digests: &dyn mbx_cache_core::FileDigestCache,
    allow_hash: bool,
) -> bool {
    let Ok(metadata) = std::fs::metadata(destination) else {
        return false;
    };
    if !metadata.is_file()
        || metadata.len() != node.digest.size
        || !executable_mode_matches(&metadata, node.executable)
    {
        return false;
    }
    if let Ok(Some(identity)) = FileIdentity::for_digest_cache(destination, &metadata)
        && let Some(recorded) = digests
            .find(FileDigestScope::Content, &[identity])
            .into_iter()
            .next()
            .flatten()
    {
        return recorded == node.digest;
    }
    if !allow_hash {
        return false;
    }
    CacheDigest::blake3_file(destination).is_ok_and(|digest| digest == node.digest)
}

/// Stage a stored output for `destination` inside `staging`, choosing a
/// clone, hard link or copy the way every restore does.
fn stage_stored_output(
    staging: &Path,
    index: usize,
    source: &Path,
    node: &CacheFileNode,
    destination: &Path,
    outputs: &RustcOutputs,
    unit_kind: Option<&str>,
) -> Result<(tempfile::TempPath, Materialization)> {
    // A binary or shared library a user addresses gets a file of its own;
    // see `output_may_be_linked`.
    let may_link = output_may_be_linked(unit_kind, outputs, destination);
    stage_verified_cached_output(staging, index, source, node, may_link)
}

/// Enter restored outputs into the session file-digest ledger.
///
/// The digests were verified when the blobs entered the store, and the rename
/// that placed each file fixed the identity being recorded; a crate that links
/// one of these artifacts can then key it without reading it back. Best-effort
/// throughout: a file that cannot be described is simply not recorded.
fn record_output_digests(outputs: &[CachedOutput]) {
    record_output_digests_with_sources(outputs, &[]);
}

fn record_output_digests_with_sources(
    outputs: &[CachedOutput],
    restamped_sources: &[(PathBuf, CacheDigest)],
) {
    let mut entries = outputs
        .iter()
        .filter_map(|output| {
            let metadata = std::fs::metadata(&output.path).ok()?;
            if metadata.len() != output.digest.size {
                return None;
            }
            Some(RecordedFileDigest {
                file: FileIdentity::for_digest_cache(&output.path, &metadata).ok()??,
                digest: output.digest.clone(),
            })
        })
        .collect::<Vec<_>>();
    // Hardlinked restores move the shared CAS blob's mtime to now; record the
    // updated identity so later sessions reuse it from the ledger instead of
    // re-hashing the blob on disk.
    for (source, digest) in restamped_sources {
        let Ok(metadata) = std::fs::metadata(source) else {
            continue;
        };
        if metadata.len() != digest.size {
            continue;
        }
        if let Ok(Some(file)) = FileIdentity::for_digest_cache(source, &metadata) {
            entries.push(RecordedFileDigest {
                file,
                digest: digest.clone(),
            });
        }
    }
    session::record_file_digests(FileDigestScope::Content, entries);
}

fn finalize_restored_outputs(staged: StagedOutputs, restore_outputs: bool) -> Result<()> {
    if restore_outputs {
        persist_outputs(staged)?;
    }
    Ok(())
}

/// Diagnostics are keyed without `--diagnostic-width`, so a cached entry and a
/// shadow run may wrap or truncate the same diagnostic differently. Only the
/// `rendered` text of cargo's JSON messages depends on the width, so it is left
/// out of the comparison; every other field and any plain stderr line stays
/// byte-exact.
fn without_rendered(stderr: &[u8]) -> Vec<u8> {
    let mut text = Vec::with_capacity(stderr.len());
    for line in stderr.split_inclusive(|&byte| byte == b'\n') {
        let normalized = serde_json::from_slice::<serde_json::Value>(line.trim_ascii_end())
            .ok()
            .and_then(|mut message| {
                let mut found = false;
                if let Some(rendered) = message.get_mut("rendered") {
                    *rendered = serde_json::Value::Null;
                    found = true;
                }
                // Future-incompat reports nest rendered diagnostics.
                let reports = message
                    .get_mut("future_incompat_report")
                    .and_then(|reports| reports.as_array_mut());
                for report in reports.into_iter().flatten() {
                    if let Some(rendered) = report.pointer_mut("/diagnostic/rendered") {
                        *rendered = serde_json::Value::Null;
                        found = true;
                    }
                }
                found.then(|| serde_json::to_vec(&message).ok()).flatten()
            });
        match normalized {
            Some(message) => {
                text.extend(message);
                text.push(b'\n');
            }
            None => text.extend_from_slice(line),
        }
    }
    text
}

/// Describe how a restore differs from the compilation it was checked against.
///
/// `None` means they agree. A divergence names what disagreed, because that is
/// the whole output of a qualification run: knowing that something differed is
/// not actionable, and the answer is usually one specific file.
fn verification_divergence(cached: &CachedCompilation, output: &Output) -> Option<String> {
    if !output.status.success() {
        return Some("the shadow compilation failed".into());
    }
    if let Some(difference) =
        crate::materialize::stream_divergence("standard output", &cached.stdout, &output.stdout)
            .or_else(|| {
                crate::materialize::stream_divergence(
                    "standard error",
                    &without_rendered(&cached.stderr),
                    &without_rendered(&output.stderr),
                )
            })
    {
        return Some(difference);
    }
    for expected in &cached.outputs {
        // rustc names objects differently on every compilation.
        if expected.path.to_string_lossy().ends_with(".rcgu.o") {
            continue;
        }
        let name = expected.path.display();
        let Ok(metadata) = std::fs::metadata(&expected.path) else {
            return Some(format!("{name} is missing"));
        };
        if file_mode(&metadata) != expected.mode {
            return Some(format!("{name} has a different file mode"));
        }
        if !executable_mode_matches(&metadata, expected.executable) {
            return Some(format!("{name} has a different executable bit"));
        }
        if !expected
            .digest
            .matches_file(&expected.path)
            .unwrap_or(false)
        {
            return Some(format!("{name} has different contents"));
        }
    }
    None
}

/// Bring the state record of a result's incremental state directory, at
/// `path` and named `digest`, into the store, checking the directory holds
/// that record and nothing else.
/// `None` when the store and the remote both lack the record.
fn fetch_state_record(path: &Path, digest: &CacheDigest) -> Result<Option<PathBuf>> {
    let directory: CacheDirectory =
        read_canonical_blob(path, digest, "incremental state directory")?;
    let [record] = directory.files.as_slice() else {
        bail!("cached incremental state directory has unsupported entries");
    };
    if directory.version != 1
        || !directory.directories.is_empty()
        || !directory.symlinks.is_empty()
        || record.name != mbx_cache_core::INCREMENTAL_STATE_RECORD
    {
        bail!("cached incremental state directory has unsupported entries");
    }
    let Some(path) = optional_blob(&record.digest)? else {
        return Ok(None);
    };
    read_verified_blob(&path, &record.digest, "incremental state record")?;
    Ok(Some(path))
}

/// [`fetch_state_record`] for a result that must be complete: a record
/// neither store holds is an error.
fn require_state_record(path: &Path, digest: &CacheDigest) -> Result<PathBuf> {
    fetch_state_record(path, digest)?
        .ok_or_else(|| jdx_err::err!("cached action is missing its incremental state record"))
}

/// The files a cached output tree restores, each with its destination.
///
/// The tree lists exactly the invocation's outputs as files. The one other
/// entry it may hold is the incremental state directory, which is not an
/// output and is never restored; see
/// [`mbx_cache_core::INCREMENTAL_STATE_DIRECTORY`].
#[cfg(test)]
fn validated_outputs(
    directory: CacheDirectory,
    outputs: &RustcOutputs,
) -> Result<Vec<(CacheFileNode, PathBuf)>> {
    validated_outputs_with_dwarf(directory, outputs, false)
}

fn is_split_dwarf(outputs: &RustcOutputs, name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".rcgu.dwo") else {
        return false;
    };
    outputs
        .files
        .iter()
        .filter(|file| outputs.is_executable(file))
        .any(|file| {
            file.file_name()
                .and_then(OsStr::to_str)
                .and_then(|program| stem.strip_prefix(program))
                .and_then(|rest| rest.strip_prefix('.'))
                .is_some_and(|suffix| {
                    suffix.split('.').all(|part| {
                        !part.is_empty()
                            && part
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    })
                })
        })
}

// Cargo starts these units with an empty private output directory. Collect all
// rustc sidecars, including codegen units discarded by the linker.
fn split_dwarf_objects(outputs: &RustcOutputs) -> Result<Vec<PathBuf>> {
    let mut objects = Vec::new();
    for entry in std::fs::read_dir(&outputs.directory)? {
        let entry = entry?;
        if entry.path().extension() == Some(OsStr::new("dwo")) {
            if !entry.file_type()?.is_file()
                || !entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| is_split_dwarf(outputs, name))
            {
                bail!("unexpected split DWARF file");
            }
            objects.push(entry.path());
        }
    }
    objects.sort();
    Ok(objects)
}

fn validated_outputs_with_dwarf(
    directory: CacheDirectory,
    outputs: &RustcOutputs,
    split_dwarf: bool,
) -> Result<Vec<(CacheFileNode, PathBuf)>> {
    if directory.version != 1
        || !directory.symlinks.is_empty()
        || directory.directories.len() > 1
        || !directory
            .directories
            .iter()
            .all(|child| mbx_cache_core::is_incremental_state_entry(true, child))
    {
        bail!("cached rustc output directory has unsupported entries");
    }
    let mut expected = outputs
        .files
        .iter()
        .chain(std::iter::once(&outputs.dep_info))
        .map(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| jdx_err::err!("expected rustc output name is not UTF-8"))?;
            if path.parent() != Some(outputs.directory.as_path()) {
                bail!("expected rustc output escapes its output directory");
            }
            Ok((
                name.to_string(),
                (path.clone(), outputs.is_executable(path)),
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let mut files = Vec::with_capacity(directory.files.len());
    let mut dwarf = BTreeSet::new();
    for node in directory.files {
        let (destination, executable) = expected
            .remove(&node.name)
            .or_else(|| {
                (split_dwarf
                    && is_split_dwarf(outputs, &node.name)
                    && dwarf.insert(node.name.clone()))
                .then(|| (outputs.directory.join(&node.name), false))
            })
            .or_else(|| debug_object(outputs, &node.name).map(|path| (path, false)))
            .ok_or_else(|| jdx_err::err!("cached rustc output is unexpected: {}", node.name))?;
        validate_file_mode(&node, executable)?;
        files.push((node, destination));
    }
    if !expected.is_empty() || (split_dwarf && dwarf.is_empty()) {
        bail!("cached rustc output set is incomplete");
    }
    Ok(files)
}

/// Where the object named `name` goes, if it belongs to a program these
/// outputs link. Which objects a link leaves behind is only known once it has
/// run, so they are the one kind of output a result may hold unannounced.
fn debug_object(outputs: &RustcOutputs, name: &str) -> Option<PathBuf> {
    outputs
        .files
        .iter()
        .filter(|path| outputs.is_executable(path))
        .filter_map(|path| path.file_name()?.to_str())
        .any(|program| crate::debug_map::is_unit_object(program, name))
        .then(|| outputs.directory.join(name))
}

fn compiler_identity(rustc: &OsStr) -> Result<CompilerIdentity> {
    Ok(identified_compiler(rustc)?.identity)
}

/// What this process knows of its compiler.
#[derive(Clone)]
struct IdentifiedCompiler {
    identity: CompilerIdentity,
    /// The compiler's files from before it was identified.
    pins: Vec<PinnedFile>,
}

fn identified_compiler(rustc: &OsStr) -> Result<IdentifiedCompiler> {
    let _phase = crate::phase_timing::phase("key");
    // One shim process serves one compiler, but several steps of one
    // compilation each build an action context. Asking the agent every time
    // turns one identity into several round trips per compilation.
    static IDENTIFIED: OnceLock<(OsString, IdentifiedCompiler)> = OnceLock::new();
    if let Some((known, identified)) = IDENTIFIED.get()
        && known.as_os_str() == rustc
    {
        return Ok(identified.clone());
    }
    let executable = resolve_executable(rustc)?;
    let library = compiler_driver_library(&executable);
    let pins = std::iter::once(executable)
        .chain(library)
        .filter_map(PinnedFile::describe)
        .collect();
    let identified = IdentifiedCompiler {
        identity: query_compiler_identity(rustc)?,
        pins,
    };
    let _ = IDENTIFIED.set((rustc.to_os_string(), identified.clone()));
    Ok(identified)
}

fn query_compiler_identity(rustc: &OsStr) -> Result<CompilerIdentity> {
    let executable = resolve_executable(rustc)?;
    let clippy = Path::new(rustc).file_stem() == Some(OsStr::new("clippy-driver"));
    let environment = ["RUSTUP_HOME", "RUSTUP_TOOLCHAIN"]
        .into_iter()
        .map(|name| (name.into(), std::env::var(name).ok()))
        .collect::<BTreeMap<_, _>>();
    let responses = session::request_agent(&[AgentRequest::FindExecutableIdentity {
        executable: executable.clone(),
        environment: environment.clone(),
    }])?;
    let Some(AgentResponse::ExecutableIdentity { stdout }) = responses.into_iter().next() else {
        bail!("cache agent did not return the rustc identity");
    };
    let stdout = if let Some(stdout) = stdout {
        stdout
    } else {
        // Described before the compiler runs, so a binary replaced while it
        // prints its version is never recorded under the replacement.
        let mut pins = compiler_identity_pins(&executable);
        let mut command = Command::new(&executable);
        command.arg("-vV");
        for (name, value) in &environment {
            if let Some(value) = value {
                command.env(name, value);
            } else {
                command.env_remove(name);
            }
        }
        let output = crate::phase_timing::measure("compiler", || command.output())
            .wrap_err("failed to query the rustc identity")?;
        if !output.status.success() {
            bail!(
                "rustc identity command failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let mut stdout = output.stdout;
        let host = identity_field(&String::from_utf8_lossy(&stdout), "host")?.to_string();
        if clippy {
            let mut command = Command::new(&executable);
            command.arg("--version");
            for (name, value) in &environment {
                if let Some(value) = value {
                    command.env(name, value);
                } else {
                    command.env_remove(name);
                }
            }
            let output = crate::phase_timing::measure("compiler", || command.output())
                .wrap_err("failed to query the clippy-driver identity")?;
            if !output.status.success() {
                bail!(
                    "clippy-driver identity command failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            stdout.extend_from_slice(b"\nmbx-driver: ");
            stdout.extend_from_slice(output.stdout.trim_ascii());
            stdout.push(b'\n');
        }
        let (backend_pins, backends) = codegen_backends(rustc, &host)?;
        // An unpinned compiler is probed every session, so it stays unpinned.
        if !pins.is_empty() {
            pins.extend(backend_pins);
        }
        stdout.extend_from_slice(backends.as_bytes());
        let responses = session::request_agent(&[AgentRequest::StoreExecutableIdentity {
            executable,
            environment,
            stdout,
            pins,
        }])?;
        let Some(AgentResponse::ExecutableIdentity {
            stdout: Some(stdout),
        }) = responses.into_iter().next()
        else {
            bail!("cache agent did not store the rustc identity");
        };
        stdout
    };
    let verbose = std::str::from_utf8(&stdout).wrap_err("rustc identity is not UTF-8")?;
    let release = identity_field(verbose, "release")?;
    let host = identity_field(verbose, "host")?;
    let rustc_version = verbose
        .lines()
        .filter(|line| {
            line.starts_with("rustc ")
                || line.starts_with("commit-hash:")
                || line.starts_with("commit-date:")
                || line.starts_with("LLVM version:")
                || line.starts_with("mbx-codegen-backend:")
        })
        .collect::<Vec<_>>()
        .join("; ");
    if rustc_version.is_empty() {
        bail!("rustc identity is missing its version");
    }
    let toolchain = std::env::var("RUSTUP_TOOLCHAIN")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| release.to_string());
    Ok(CompilerIdentity {
        toolchain,
        rustc_version,
        host: host.to_string(),
        driver: verbose
            .lines()
            .find_map(|line| line.strip_prefix("mbx-driver: "))
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    })
}

/// The files that pin a compiler's identity across sessions: the binary and
/// the compiler library beside it, as they are right now.
///
/// Only a toolchain's own compiler is pinned. A rustup proxy, a version
/// manager's shim, or a wrapper script picks a compiler when it runs, so its
/// bytes say nothing about what `-vV` will print. What tells the two apart
/// is not where the file sits but what sits beside it: a compiler is linked
/// against `rustc_driver`, which its toolchain installs next to it, and a
/// dispatcher has no such thing. An executable without one is probed every
/// session.
fn compiler_identity_pins(executable: &Path) -> Vec<PinnedFile> {
    let Some(driver) = compiler_driver_library(executable) else {
        return Vec::new();
    };
    match (
        PinnedFile::describe(executable),
        PinnedFile::describe(&driver),
    ) {
        (Some(executable), Some(driver)) => vec![executable, driver],
        _ => Vec::new(),
    }
}

/// The backend libraries rustc loads by name from its host's directory in
/// its sysroot, each pinned before it is hashed into the identity.
fn codegen_backends(rustc: &OsStr, host: &str) -> Result<(Vec<PinnedFile>, String)> {
    let mut pins = Vec::new();
    let mut identity = String::new();
    let Some(sysroot) = compiler_sysroot(rustc) else {
        return Ok((pins, identity));
    };
    let directory = sysroot
        .join("lib/rustlib")
        .join(host)
        .join("codegen-backends");
    pins.extend(PinnedFile::describe(directory.clone()));
    for (path, metadata) in resolved_entries(&directory)? {
        if !metadata.is_file() {
            continue;
        }
        pins.extend(PinnedFile::describe(path.clone()));
        let digest = CacheDigest::blake3_file(&path)?;
        let name = path.file_name().unwrap_or_default();
        identity += &format!("\nmbx-codegen-backend: {:?} {}\n", name, digest.hash);
    }
    Ok((pins, identity))
}

/// The entries of `directory` sorted by path, with symlinks followed. An
/// absent directory or a dangling link contributes nothing; any other failure
/// is an error, so an incomplete listing never becomes an identity.
fn resolved_entries(directory: &Path) -> Result<Vec<(PathBuf, std::fs::Metadata)>> {
    let entries = match std::fs::read_dir(directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut resolved = Vec::new();
    for entry in entries {
        let path = entry?.path();
        match std::fs::metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            metadata => resolved.push((path, metadata?)),
        }
    }
    resolved.sort_by(|(left, _), (right, _)| left.cmp(right));
    Ok(resolved)
}

/// The `rustc_driver` library a toolchain installs beside its compiler:
/// under `lib/` next to `bin/` on Unix, in `bin/` itself on Windows.
pub(crate) fn compiler_driver_library(executable: &Path) -> Option<PathBuf> {
    let bin = executable.parent()?;
    let mut directories = vec![bin.to_path_buf()];
    if let Some(root) = bin.parent() {
        directories.push(root.join("lib"));
    }
    directories.into_iter().find_map(|directory| {
        std::fs::read_dir(directory)
            .ok()?
            .flatten()
            .find_map(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let library =
                    name.starts_with("librustc_driver") || name.starts_with("rustc_driver");
                (library && entry.file_type().is_ok_and(|kind| kind.is_file()))
                    .then(|| entry.path())
            })
    })
}

fn identity_field<'a>(verbose: &'a str, field: &str) -> Result<&'a str> {
    verbose
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{field}: ")))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| jdx_err::err!("rustc identity is missing {field}"))
}

/// Environment inputs eligible for remapping.
///
/// Deliberately just the one. `OUT_DIR` lives under the target directory, so
/// remapping it confines the change to generated sources, and it is the value
/// the plan identifies as the cross-checkout shortfall. Widening this list
/// widens which paths disappear from debug info, which is its own decision.
const PORTABLE_ENVIRONMENT: &[&str] = &["OUT_DIR"];

/// The environment values whose absolute paths this compilation was made
/// independent of.
///
/// `OUT_DIR` is the one that matters: every crate that includes build-script
/// output reads it, its value differs per checkout, and keeping it in the key
/// verbatim is what stops those compilations sharing between checkouts.
///
/// `--remap-path-prefix` makes rustc record the placeholder instead of the real
/// path, which covers debug info, spans and diagnostics -- everything rustc
/// writes itself. That is what makes the *artifact* the same in every checkout,
/// so the crates that depend on it share even though it does not.
///
/// The compilation's own key is not made to ignore the value. Deciding that it
/// could be ignored meant proving the artifact does not depend on it, and
/// nothing available here is a proof: reading the outputs back finds a path
/// that was kept verbatim, but not one a crate derived something from, and a
/// second compilation with the value spelled differently is a sample rather
/// than a proof. A key that claims more than it can show restores one
/// checkout's artifact into another.
struct Portable {
    /// Path mappings for this compilation, ordered as keys need them.
    mappings: Vec<PathMapping>,
    /// The `--remap-path-prefix` flags appended to the real rustc invocation,
    /// as the path each replaces and what replaces it.
    remaps: Vec<(PathBuf, String)>,
    /// Cargo's invalidation inputs, captured before OUT_DIR is stabilized.
    build_script_inputs: Option<crate::build_script::CompilationInputs>,
}

impl Portable {
    fn map_external_native_paths(&mut self, invocation: &RustcInvocation, working_dir: &Path) {
        for path in invocation.native_search_paths() {
            if normalize_mapped_path(path, working_dir, &self.mappings).is_ok() {
                continue;
            }
            let path = working_dir.join(path);
            let mapping = mbx_cache_core::PathMapping::new(&path, "");
            let identity = mbx_cache_core::resolve_path_mappings(&[mapping])
                .remove(0)
                .root;
            let Some(text) = identity.to_str().filter(|_| path.is_absolute()) else {
                continue;
            };
            // Keep installation locations in the key: these paths are not
            // remapped in the compiler's output. Only explicitly named search
            // directories are admitted, and discovery hashes their contents.
            let placeholder = format!("native_{}", CacheDigest::blake3(text.as_bytes()).hash);
            self.mappings.push(PathMapping::new(path, placeholder));
        }
        self.mappings = PathMapping::ordered(&self.mappings);
    }

    fn detect(working_dir: &Path, target_output: Option<&Path>, target: Option<&str>) -> Self {
        let mut portable = Self {
            mappings: PathMapping::ordered(&path_mappings(working_dir, target_output, target)),
            remaps: Vec::new(),
            build_script_inputs: None,
        };
        // Before the values below, because rustc takes the last mapping that
        // matches: `OUT_DIR` usually sits under the workspace, and its own
        // placeholder is the one its generated sources should carry.
        portable.map_workspace_root();
        if !session::share_out_dir_requested() {
            return portable;
        }
        for name in PORTABLE_ENVIRONMENT {
            let Some(value) = std::env::var(name)
                .ok()
                .filter(|value| Path::new(value).is_absolute())
            else {
                continue;
            };
            // A value under no known root is one no key could agree on anyway,
            // so there is nothing to remap and nothing to promise.
            let Ok(placeholder) =
                normalize_mapped_path(Path::new(&value), working_dir, &portable.mappings)
            else {
                continue;
            };
            portable.remaps.push((value.into(), placeholder));
        }
        portable
    }

    /// Remap the directory above every stable `OUT_DIR` instead of this
    /// compilation's own, so the flag stays the same when the build script
    /// writes something else. rustc discards its incremental state when it
    /// changes. Generated sources are then recorded as
    /// `${out_dirs}/<digest>/generated.rs`.
    fn remap_every_out_dir(&mut self) {
        let Some(out_dir) = self
            .mappings
            .iter()
            .find(|mapping| mapping.placeholder == crate::out_dir::PLACEHOLDER)
            .map(|mapping| mapping.root.clone())
        else {
            return;
        };
        let Some(root) = out_dir.parent() else {
            return;
        };
        let Some(remap) = self.remaps.iter_mut().find(|(from, _)| *from == out_dir) else {
            return;
        };
        let placeholder = crate::out_dir::ROOT_PLACEHOLDER;
        *remap = (root.to_path_buf(), format!("${{{placeholder}}}"));
        self.mappings.push(PathMapping::new(root, placeholder));
        self.mappings = PathMapping::ordered(&self.mappings);
    }

    /// The compiler arguments, with the remapping flags appended.
    /// Keep the checkout out of what rustc records about a compilation.
    ///
    /// Cargo runs rustc with the crate's own directory as the working
    /// directory and rustc stores it, so a workspace member rebuilt in a second
    /// checkout produces a different artifact from the first even when every
    /// input matched -- and every crate above it rebuilds with it, because what
    /// it consumes differs. That is the cost a compilation keyed to its
    /// checkout imposes on crates that are not.
    ///
    /// Mapping the root removes the difference: two checkouts compiling the
    /// same crate produce the same bytes. The price is that every recorded
    /// source path under the workspace names the placeholder instead, in debug
    /// information, `file!()` and panic locations, which is why this is off
    /// until asked for.
    fn map_workspace_root(&mut self) {
        if !session::share_workspace_root_requested() {
            return;
        }
        let Some(mapping) = self
            .mappings
            .iter()
            .find(|mapping| mapping.placeholder == "workspace")
        else {
            return;
        };
        self.remaps.push((
            mapping.root.clone(),
            format!("${{{}}}", mapping.placeholder),
        ));
    }

    /// Give the workspace root a placeholder that names this checkout.
    ///
    /// Coverage instrumentation writes the absolute source path into the
    /// coverage mapping, and `llvm-cov` reads that path back to find the
    /// source. An artifact restored into another checkout would name the
    /// first checkout's files, so each checkout keeps its own. With
    /// `share_workspace_root` the paths are remapped to the placeholder
    /// instead, and the shared key is correct.
    fn key_workspace_to_checkout(&mut self, workspace_root_shared: bool) {
        if workspace_root_shared {
            return;
        }
        let Some(mapping) = self
            .mappings
            .iter_mut()
            .find(|mapping| mapping.placeholder == "workspace")
        else {
            return;
        };
        let digest = CacheDigest::blake3(mapping.root.as_os_str().as_encoded_bytes());
        mapping.placeholder = format!("workspace_{}", digest.hash);
        self.mappings = PathMapping::ordered(&self.mappings);
    }

    fn applied_to(&self, arguments: &[OsString]) -> Vec<OsString> {
        let mut applied = arguments.to_vec();
        applied.extend(self.remaps.iter().map(remap_flag));
        applied
    }

    /// The arguments of a compile that also remaps its working directory, and
    /// what to remap that directory to. `applied` is what [`Self::applied_to`]
    /// returned, possibly with more arguments after it.
    ///
    /// rustc discards incremental state when a `--remap-path-prefix` differs,
    /// and one naming a path under the working directory differs in every
    /// checkout. The working directory's own remap takes precedence over those
    /// flags, so they are left out. When that directory is the shared
    /// workspace root, the remap records its placeholder, as the flag did.
    fn for_cwd_remap(
        &self,
        applied: &[OsString],
        working_dir: &Path,
    ) -> (Vec<OsString>, &'static str) {
        const WORKSPACE: &str = "${workspace}";
        let shares_working_dir = self.remaps.iter().any(|(_, to)| to == WORKSPACE)
            && normalize_mapped_path(working_dir, working_dir, &self.mappings)
                .is_ok_and(|path| path == WORKSPACE);
        // A flag spelling the directory some other way stays: the working
        // directory's remap would not cover a path written that way.
        let dropped: Vec<OsString> = self
            .remaps
            .iter()
            .filter(|(from, _)| from.starts_with(working_dir))
            .map(remap_flag)
            .collect();
        let arguments = applied
            .iter()
            .filter(|argument| !dropped.contains(argument))
            .cloned()
            .collect();
        let prefix = if shares_working_dir { WORKSPACE } else { "." };
        (arguments, prefix)
    }
}

fn remap_flag((from, to): &(PathBuf, String)) -> OsString {
    let mut flag = OsString::from("--remap-path-prefix=");
    flag.push(from);
    flag.push("=");
    flag.push(to);
    flag
}

fn path_mappings(
    working_dir: &Path,
    target_output: Option<&Path>,
    target: Option<&str>,
) -> Vec<PathMapping> {
    path_mappings_with_env(working_dir, target_output, target, |name| {
        std::env::var_os(name)
    })
}

/// Construct compiler mappings from an injectable environment lookup.
fn path_mappings_with_env(
    working_dir: &Path,
    target_output: Option<&Path>,
    target: Option<&str>,
    environment: impl Fn(&str) -> Option<OsString>,
) -> Vec<PathMapping> {
    let mut mappings = Vec::new();
    let mut roots = BTreeSet::new();
    // A stable `OUT_DIR` is its own root, named for the variable rather than
    // for the tree: a prediction that lists `${out_dir}/generated.rs` resolves
    // in every checkout against that checkout's own tree, and the key then
    // compares the trees by the digest in the path rustc was given.
    if let (Some(root), Some(out_dir)) = (
        environment(crate::out_dir::ROOT_ENV).map(PathBuf::from),
        environment("OUT_DIR").map(PathBuf::from),
    ) && out_dir.is_absolute()
        && out_dir.starts_with(&root)
        && out_dir != root
    {
        add_mapping(
            &mut mappings,
            &mut roots,
            out_dir,
            crate::out_dir::PLACEHOLDER,
        );
    }
    let home_roots = ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(|name| environment(name).map(PathBuf::from))
        .filter(|root| root.is_absolute())
        .collect::<Vec<_>>();
    // The target directory comes first, and before the workspace that usually
    // contains it: output paths are the ones that differ between checkouts, and
    // mapping them explicitly also keeps keys stable when the target directory
    // is moved out of the workspace.
    //
    // Cargo compiles a dependency with its working directory inside the
    // registry, not in the workspace, so neither root can be inferred from the
    // working directory -- the session passes both in.
    let configured_target = environment(session::TARGET_DIR_ENV)
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .map(|root| {
            // Match the spelling emitted by rustc when a macOS link uses the
            // physical target directory to share ld64's single OSO prefix.
            if let Some(output) = target_output
                && !output.starts_with(&root)
                && let Ok(physical) = std::fs::canonicalize(&root)
                && output.starts_with(&physical)
            {
                return physical;
            }
            root
        });
    if let Some(root) = configured_target.or_else(|| {
        target_output
            .filter(|root| root.is_absolute())
            .map(|output| standalone_target_root(output, target))
    }) {
        // Deeper than the target root: a profile that compiles a unit exactly
        // as another does differs from it only by this directory's name, so it
        // gets a placeholder of its own and the two share one key.
        if let Some(profile) = target_output
            .and_then(crate::cargo_layout::profile_dir)
            .filter(|profile| profile.starts_with(&root) && *profile != root)
        {
            add_mapping(&mut mappings, &mut roots, profile.to_path_buf(), "profile");
            // With `--target`, host artifacts (proc macros, build scripts)
            // sit in the plain profile directory beside the triple's.
            if let Some(name) = profile
                .file_name()
                .filter(|_| profile.parent() != Some(&root))
            {
                add_mapping(&mut mappings, &mut roots, root.join(name), "host_profile");
            }
        }
        add_mapping(&mut mappings, &mut roots, root, "target");
    }
    if let Some(root) = environment(session::WORKSPACE_ROOT_ENV)
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
    {
        add_mapping(&mut mappings, &mut roots, root, "workspace");
    }
    let cargo_home = environment("CARGO_HOME")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .or_else(|| home_roots.first().map(|home| home.join(".cargo")));
    if let Some(root) = cargo_home {
        // The registry is its own semantic root because container builds often
        // mount it elsewhere and leave a symlink below CARGO_HOME. Resolving
        // this deeper mapping follows that symlink without making arbitrary
        // paths outside Cargo's registry portable.
        add_mapping(
            &mut mappings,
            &mut roots,
            root.join("registry"),
            "cargo_registry",
        );
        add_mapping(&mut mappings, &mut roots, root, "cargo_home");
    }
    if let Some(root) = environment("RUSTUP_HOME")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
    {
        add_mapping(&mut mappings, &mut roots, root, "rustup_home");
    }
    if let Some(home) = home_roots.first()
        && !mappings
            .iter()
            .any(|mapping| mapping.placeholder == "rustup_home")
    {
        add_mapping(
            &mut mappings,
            &mut roots,
            home.join(".rustup"),
            "rustup_home",
        );
    }
    // Without a session, recover Cargo's workspace root from the outermost
    // lockfile so member crates use the same placeholder as session mode.
    if !mappings
        .iter()
        .any(|mapping| mapping.placeholder == "workspace")
        && !roots.iter().any(|root| working_dir.starts_with(root))
    {
        add_mapping(
            &mut mappings,
            &mut roots,
            workspace_root(working_dir),
            "workspace",
        );
    }
    // A path dependency outside the workspace is under none of the roots
    // above, so its own package directory is its root. Without one its sources
    // could be named only through home, and not at all when the checkout is
    // elsewhere -- `/tmp`, or a CI runner's work directory -- leaving it
    // uncached. Home is not consulted here: the package keeps the same name
    // whether or not it happens to live below home.
    if let Some(root) = environment("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .filter(|root| !roots.iter().any(|existing| root.starts_with(existing)))
    {
        add_mapping(&mut mappings, &mut roots, root, "package");
    }
    // Home is deliberately last. Most real checkouts live under it, but a
    // checkout-specific prefix must be `${workspace}` so equivalent worktrees
    // agree on their source paths. Cargo and rustup roots come first because a
    // registry compilation uses one of those as its working directory.
    for root in home_roots {
        add_mapping(&mut mappings, &mut roots, root, "home");
    }
    mappings
}

/// Infer the profile subtree shared by rustc outputs and build-script output.
///
/// Before 1.100, Cargo writes compilations to `<target>/<profile>/deps` (or
/// the same shape below a target-triple directory) and build scripts to
/// `<profile>/build/<unit>`. From 1.100 every unit writes to
/// `<profile>/build/<package>/<hash>/out`. Mapping the profile parent, rather
/// than only the output directory, also covers the other units' outputs and
/// generated inputs below `build/`.
fn standalone_target_root(output: &Path, target: Option<&str>) -> PathBuf {
    if let Some(profile_root) = crate::cargo_layout::profile_dir(output).and_then(Path::parent) {
        let target_component = target.and_then(|target| Path::new(target).file_stem());
        if target_component.is_some_and(|target| profile_root.file_name() == Some(target))
            && let Some(root) = profile_root.parent()
        {
            return root.to_path_buf();
        }
        return profile_root.to_path_buf();
    }
    output.to_path_buf()
}

fn add_mapping(
    mappings: &mut Vec<PathMapping>,
    roots: &mut BTreeSet<PathBuf>,
    root: PathBuf,
    placeholder: &str,
) {
    if roots.insert(root.clone())
        && !mappings
            .iter()
            .any(|mapping| mapping.placeholder == placeholder)
    {
        mappings.push(PathMapping::new(root, placeholder));
    }
}

fn replay_output(output: &Output) -> Result<()> {
    replay_bytes(&output.stdout, &output.stderr)
}

/// Release output that was held back, without what Cargo has already heard.
fn release_held(output: &Output, heard: &Heard) -> Result<()> {
    replay_bytes(&output.stdout, &unheard_lines(&output.stderr, heard))
}

fn unheard_lines(stderr: &[u8], heard: &Heard) -> Vec<u8> {
    let mut already: VecDeque<&[u8]> = match heard {
        Heard::Lines(lines) => lines.split_inclusive(|byte| *byte == b'\n').collect(),
        Heard::Nothing | Heard::Notifications => VecDeque::new(),
    };
    stderr
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| match heard {
            Heard::Nothing => true,
            Heard::Notifications => !is_artifact_notification(line),
            // Each line heard leaves out one, so a diagnostic that is really
            // printed twice is still released once.
            Heard::Lines(_) => match already.iter().position(|known| known == line) {
                Some(known) => {
                    already.remove(known);
                    false
                }
                None => true,
            },
        })
        .flatten()
        .copied()
        .collect()
}

/// The lines of a captured stream that [`forward_stream_deferring`] sent on.
fn forwarded_lines(stderr: &[u8], defer: Defer) -> Vec<u8> {
    let mut holding = false;
    stderr
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| {
            holding = holding || defer.starts_at(line);
            !holding || is_artifact_notification(line)
        })
        .flatten()
        .copied()
        .collect()
}

/// A line of the JSON message stream that tells Cargo a crate's metadata or
/// code is ready.
fn is_artifact_notification(line: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(line)
        .is_ok_and(|message| !message["artifact"].is_null() && !message["emit"].is_null())
}

fn announces_artifact(stderr: &[u8]) -> bool {
    stderr
        .split(|byte| *byte == b'\n')
        .any(is_artifact_notification)
}

/// Unlink what an earlier restore linked where a compilation about to run
/// outside the cache will write, as [`crate::materialize::clear_linked_outputs`]
/// does for a cached one.
///
/// A bypass may be for arguments the parser does not model, so the paths are
/// read off the command line here rather than asked of [`RustcInvocation`].
/// `described` is the command line with any `@argfile` expanded.
pub(crate) fn clear_linked_outputs_before_bypass(rustc: &OsStr, described: &[OsString]) {
    let mut arguments = described.to_vec();
    arguments.extend(declared_in_source(rustc, described));
    let outputs = bypassed_output_paths(&arguments);
    crate::materialize::clear_linked_outputs(outputs.iter().map(PathBuf::as_path));
}

/// The `--crate-name` and `--crate-type` that only the source declares, as
/// arguments. rustc is asked, since attributes can be conditional. Cargo
/// passes both, so only a compiler run by hand pays for this.
fn declared_in_source(rustc: &OsStr, described: &[OsString]) -> Vec<OsString> {
    let has = |flag: &str| {
        described.iter().any(|argument| {
            argument.to_str().is_some_and(|argument| {
                argument
                    .strip_prefix(flag)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
            })
        })
    };
    let names_crate = has("--crate-name");
    let names_type = has("--crate-type") || has("--test");
    // Without a source file there is nothing to ask about, and asking about
    // standard input would consume what the compilation is to read.
    let has_source = described.iter().any(|argument| {
        let argument = argument.to_string_lossy();
        !argument.starts_with('-') && argument.ends_with(".rs")
    });
    if names_crate && names_type || !has_source {
        return Vec::new();
    }
    let Ok(output) = std::process::Command::new(rustc)
        .args(described)
        .args(["--print=crate-name", "--print=file-names"])
        .stdin(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let output = String::from_utf8_lossy(&output.stdout);
    let mut lines = output.lines();
    let mut declared = Vec::new();
    if let Some(name) = lines.next().filter(|_| !names_crate) {
        declared.extend(["--crate-name".into(), name.into()]);
    }
    if !names_type {
        let aix = cfg!(target_os = "aix")
            || described
                .iter()
                .any(|argument| argument.to_string_lossy().contains("-aix"));
        for file in lines {
            // Kinds that write the same files need not be told apart.
            let kind = match Path::new(file).extension().and_then(OsStr::to_str) {
                Some("rlib") => "rlib",
                // AIX names its dynamic libraries `.a` too.
                Some("a") if aix => "staticlib,dylib",
                Some("a" | "lib") => "staticlib",
                Some("so" | "dylib" | "dll") => "dylib",
                _ => "bin",
            };
            declared.extend(["--crate-type".into(), kind.into()]);
        }
    }
    declared
}

/// The files a restore may have linked that rustc writes for `arguments`.
/// Some need not exist.
fn bypassed_output_paths(arguments: &[OsString]) -> Vec<PathBuf> {
    let mut out_dir = None;
    let mut explicit = None;
    let mut crate_name = None;
    let mut extra_filename = String::new();
    let mut source_stem = None;
    let mut emits = Vec::new();
    let mut crate_types = Vec::new();
    let mut test = false;
    let mut target = None;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let Some(argument) = argument.to_str() else {
            continue;
        };
        let (flag, attached) = match argument.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => match argument.strip_prefix("-o") {
                Some(path) if !path.is_empty() => ("-o", Some(path)),
                _ => (argument, None),
            },
        };
        let mut value = || {
            attached
                .map(OsString::from)
                .or_else(|| arguments.next().cloned())
        };
        match flag {
            "--out-dir" => out_dir = value().map(PathBuf::from),
            "-o" => explicit = value().map(PathBuf::from),
            "--crate-name" => crate_name = value().and_then(|name| name.into_string().ok()),
            "--emit" => {
                let kinds = value().and_then(|kinds| kinds.into_string().ok());
                emits.extend(kinds.iter().flat_map(|kinds| kinds.split(',')).map(|emit| {
                    match emit.split_once('=') {
                        Some((kind, path)) => (kind.to_owned(), Some(PathBuf::from(path))),
                        None => (emit.to_owned(), None),
                    }
                }));
            }
            "--crate-type" => {
                let kinds = value().and_then(|kinds| kinds.into_string().ok());
                crate_types.extend(
                    kinds
                        .iter()
                        .flat_map(|kinds| kinds.split(','))
                        .map(str::to_owned),
                );
            }
            "--test" => test = true,
            "--target" => target = value().and_then(|target| target.into_string().ok()),
            // Their operand is not the source file, however it is spelled.
            "--allow"
            | "--cap-lints"
            | "--cfg"
            | "--check-cfg"
            | "--color"
            | "--deny"
            | "--diagnostic-width"
            | "--edition"
            | "--env-set"
            | "--error-format"
            | "--explain"
            | "--extern"
            | "--forbid"
            | "--force-warn"
            | "--json"
            | "--print"
            | "--remap-path-prefix"
            | "--remap-path-scope"
            | "--sysroot"
            | "--warn"
            | "-A"
            | "-D"
            | "-F"
            | "-L"
            | "-W"
            | "-Z"
            | "-l" => {
                value();
            }
            _ => {
                // What names the outputs when `--crate-name` is absent.
                if !argument.starts_with('-') && argument.ends_with(".rs") {
                    source_stem = Path::new(argument)
                        .file_stem()
                        .and_then(OsStr::to_str)
                        .map(|stem| stem.replace('-', "_"));
                }
                let codegen = match argument {
                    "-C" | "--codegen" => arguments.next().and_then(|value| value.to_str()),
                    _ => argument
                        .strip_prefix("--codegen=")
                        .or_else(|| argument.strip_prefix("-C")),
                };
                if let Some(value) =
                    codegen.and_then(|codegen| codegen.strip_prefix("extra-filename="))
                {
                    extra_filename = value.to_owned();
                }
            }
        }
    }
    if emits.is_empty() {
        emits.push(("link".to_owned(), None));
    }
    // rustc builds a program when nothing says otherwise, though an attribute
    // in the source may ask for a library.
    if test {
        crate_types = vec!["bin".to_owned()];
    } else if crate_types.is_empty() {
        crate_types = vec!["bin".to_owned(), "lib".to_owned()];
    }
    // The last request for a kind is the one rustc follows.
    let mut seen = std::collections::HashSet::new();
    emits.reverse();
    emits.retain(|(kind, _)| seen.insert(kind.clone()));
    emits.reverse();
    // `-o` names the file of the one emit without a path of its own. With
    // several, rustc adapts the name for each, and with none, ignores it.
    let unnamed = emits.iter().filter(|(_, path)| path.is_none()).count();
    let mut directory = out_dir.unwrap_or_default();
    let mut stem = crate_name
        .or(source_stem)
        .map(|name| format!("{name}{extra_filename}"));
    // Libraries keep this name even where `-o` renames the other outputs.
    let library_stem = stem.clone();
    let mut paths = Vec::new();
    if let Some(explicit) = explicit.filter(|_| unnamed > 0) {
        // `-o -` is standard output.
        stem = None;
        if explicit.as_os_str() != "-" {
            if unnamed == 1 {
                paths.push(explicit);
            } else {
                directory = explicit.parent().map(PathBuf::from).unwrap_or_default();
                stem = explicit
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .map(|stem| format!("{stem}{extra_filename}"));
            }
        }
    }
    for (kind, path) in emits {
        if let Some(path) = path {
            if path.as_os_str() != "-" {
                paths.push(path);
            }
            continue;
        }
        let Some(stem) = stem.as_deref() else {
            continue;
        };
        let names = match kind.as_str() {
            "dep-info" => vec![format!("{stem}.d")],
            "metadata" => vec![format!("lib{stem}.rmeta")],
            "link" => crate_types
                .iter()
                .flat_map(|crate_type| {
                    let stem = match crate_type.as_str() {
                        "bin" => stem,
                        _ => library_stem.as_deref().unwrap_or(stem),
                    };
                    link_output_names(crate_type, stem, target.as_deref())
                })
                .collect(),
            _ => continue,
        };
        paths.extend(names.into_iter().map(|name| directory.join(name)));
    }
    paths
}

/// What linking a `crate_type` for `target`, or else the host, may write, with
/// what an MSVC link writes beside it. A target specification file, or a name
/// that shows no known system, says too little, so it gets every suffix.
fn link_output_names(crate_type: &str, stem: &str, target: Option<&str>) -> Vec<String> {
    let target = target.unwrap_or(if cfg!(target_env = "msvc") {
        "windows-msvc"
    } else if cfg!(windows) {
        "windows"
    } else if cfg!(target_vendor = "apple") {
        "apple"
    } else if cfg!(target_os = "aix") {
        "aix"
    } else {
        "unix"
    });
    // A custom target may also be named without its file, which rustc then
    // finds along `RUST_TARGET_PATH` or in the sysroot.
    let specification = format!("{target}.json");
    let custom = target.ends_with(".json")
        || std::env::var_os("RUST_TARGET_PATH").is_some_and(|paths| {
            std::env::split_paths(&paths).any(|path| path.join(&specification).is_file())
        })
        || ![
            "aix",
            "android",
            "apple",
            "bsd",
            "cygwin",
            "emscripten",
            "fuchsia",
            "illumos",
            "linux",
            "none",
            "redox",
            "solaris",
            "uefi",
            "unix",
            "wasm",
            "windows",
        ]
        .iter()
        .any(|system| target.contains(system));
    let windows = custom || target.contains("windows") || target.contains("cygwin");
    let wasm = custom || target.contains("wasm") || target.contains("emscripten");
    let uefi = custom || target.contains("uefi");
    let apple = custom || target.contains("apple");
    let aix = custom || target.contains("aix");
    let unix = custom || !(windows || wasm || uefi || apple || aix);
    let names = match crate_type {
        "lib" | "rlib" => vec![(true, format!("lib{stem}.rlib"))],
        "staticlib" => vec![
            // MSVC names a static library `.lib` alone.
            (custom || !target.contains("msvc"), format!("lib{stem}.a")),
            (windows, format!("{stem}.lib")),
        ],
        "dylib" | "cdylib" | "proc-macro" => vec![
            (unix, format!("lib{stem}.so")),
            (apple, format!("lib{stem}.dylib")),
            // AIX names its dynamic libraries `.a`.
            (aix, format!("lib{stem}.a")),
            (windows, format!("{stem}.dll")),
            (windows, format!("{stem}.dll.lib")),
            (windows, format!("{stem}.dll.exp")),
            (windows, format!("{stem}.pdb")),
            (wasm, format!("{stem}.wasm")),
        ],
        "bin" => vec![
            (unix || apple || aix, stem.to_owned()),
            (windows, format!("{stem}.exe")),
            (windows, format!("{stem}.lib")),
            (windows, format!("{stem}.exp")),
            (windows || uefi, format!("{stem}.pdb")),
            (uefi, format!("{stem}.efi")),
            (wasm, format!("{stem}.wasm")),
            (
                custom || target.contains("emscripten"),
                format!("{stem}.js"),
            ),
            (custom || target.contains("-vita-"), format!("{stem}.elf")),
        ],
        _ => Vec::new(),
    };
    names
        .into_iter()
        .filter_map(|(written, name)| written.then_some(name))
        .collect()
}

/// Whether the store and a restore may share `path` with the target directory
/// by hard link, which leaves it read-only.
///
/// Only for outputs nobody addresses by path: rlibs and rmetas, and the
/// programs and libraries Cargo runs or loads itself -- build scripts, test
/// and bench harnesses, proc macros. A binary, an example, or a `cdylib` is
/// what Cargo uplifts to `target/<profile>/`, where a job may strip, patch, or
/// sign it in place, so it is always a file of its own, writable as the
/// compiler left it. `unit_kind` is [`compiler_unit_kind`]: anything it does
/// not recognise, a response file for instance, is copied.
fn output_may_be_linked(unit_kind: Option<&str>, outputs: &RustcOutputs, path: &Path) -> bool {
    // Objects are read by path, and rustc may write one of the same name again.
    !matches!(path.extension().and_then(OsStr::to_str), Some("o" | "dwo"))
        && (!outputs.is_executable(path)
            || matches!(unit_kind, Some("build-script" | "test" | "proc-macro")))
}

/// Store a compilation's result, with the incremental state of the unit at
/// `state` attached when one is given.
fn publish_result<'a>(
    candidates: &'a ActionCandidates,
    outputs: &RustcOutputs,
    output: &Output,
    mappings: &[PathMapping],
    state: Option<StateToAttach<'_>>,
    unit_kind: Option<&str>,
) -> Result<(&'a RustcAction, Option<PackedState>)> {
    let _phase = crate::phase_timing::phase("store");
    if outputs.files.is_empty() {
        bail!("rustc produced no cacheable outputs");
    }
    let staging = staging_directory()?;
    let mut blobs = Vec::new();
    let stdout = staged_bytes(
        staging.path(),
        "stdout",
        &normalize_output_text(&output.stdout, mappings),
    )?;
    let stderr = staged_bytes(
        staging.path(),
        "stderr",
        &normalize_output_text(&output.stderr, mappings),
    )?;
    blobs.extend([stdout.clone(), stderr.clone()]);

    // The objects a program's debug map names, so that a restore can put them
    // back where a backtrace looks for them.
    let mut objects = if candidates.split_dwarf {
        let objects = split_dwarf_objects(outputs)?;
        if objects.is_empty() {
            bail!("split DWARF link produced no sidecars");
        }
        objects
    } else {
        Vec::new()
    };
    if !matches!(unit_kind, Some("build-script" | "proc-macro")) {
        for path in outputs
            .files
            .iter()
            .filter(|path| outputs.is_executable(path))
        {
            objects.extend(crate::debug_map::unit_objects(path)?);
        }
    }
    let output_paths = outputs
        .files
        .iter()
        .chain(std::iter::once(&outputs.dep_info))
        .chain(&objects);
    let mut files = Vec::with_capacity(outputs.files.len() + 1);
    let mut hashed_outputs = Vec::with_capacity(outputs.files.len());
    // rustc's own outputs that nothing writes again in place: mbx unlinks a
    // read-only output before a compiler replaces it, and none of these is a
    // file a user addresses; see `output_may_be_linked`. Everything else this
    // stores is a staging file or a packed archive, which are copied.
    let link_outputs = session::store_hardlink_requested();
    let mut linkable = BTreeSet::new();

    for path in output_paths {
        let metadata = std::fs::metadata(path)
            .wrap_err_with(|| format!("failed to inspect rustc output {}", path.display()))?;
        if !metadata.is_file() {
            bail!("rustc output is not a regular file: {}", path.display());
        }
        // The dep-info is stored in its placeholder form, so the checkout that
        // restores it gets rules naming its own target directory rather than
        // the one that published them, and so no environment value is stored.
        let digest = if path == &outputs.dep_info {
            let normalized =
                normalize_output_text(&redact_environment(&std::fs::read(path)?), mappings);
            let staged = staged_bytes(staging.path(), "dep-info", &normalized)?;
            blobs.push(staged.clone());
            staged.0
        } else {
            // When a portable key is possible, inspect the same bytes used to
            // hash the artifact. Reading first and then calling `blake3_file`
            // made cold builds read every output twice merely to decide which
            // action key could safely name it.
            let digest = CacheDigest::blake3_file(path)?;
            blobs.push((digest.clone(), path.clone()));
            if link_outputs && output_may_be_linked(unit_kind, outputs, path) {
                linkable.insert(path.clone());
            }
            // Freshly compiled artifacts enter the ledger too: on a cold
            // build these are exactly the rlibs every dependent is about to
            // key, and this hash is the read that ledger entries stand in
            // for. The dep-info stays out -- its stored digest describes the
            // placeholder form, not what is on disk.
            if metadata.len() == digest.size
                && let Ok(Some(file)) = FileIdentity::for_digest_cache(path, &metadata)
            {
                hashed_outputs.push(RecordedFileDigest {
                    file,
                    digest: digest.clone(),
                });
            }
            digest
        };
        files.push(CacheFileNode {
            digest,
            executable: outputs.is_executable(path),
            mode: file_mode(&metadata),
            name: path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| jdx_err::err!("rustc output name is not UTF-8"))?
                .to_string(),
        });
    }
    files.sort_by(|left, right| left.name.cmp(&right.name));

    let action = candidates.publishable();
    blobs.push(staged_bytes(staging.path(), "action.json", &action.bytes)?);

    let metadata = canonical_json(&RustcMetadata {
        version: 1,
        kind: "rustc".into(),
        stdout: stdout.0,
        stderr: stderr.0,
    })?;
    let metadata = staged_bytes(staging.path(), "metadata.json", &metadata)?;
    blobs.push(metadata.clone());
    // Packed only once the outputs are known to be storable. Failing to pack
    // costs the next build its head start, never this result.
    let mut directories = Vec::new();
    let mut attached = None;
    if let Some(state) = state {
        // Every file the result uploads as rustc wrote it. The dep-info is
        // left out: its values were removed.
        let shown = outputs.files.iter().chain(&objects);
        match attach_state(staging.path(), state, shown, &mut blobs) {
            Ok(Some(state)) => {
                directories.push(state.node.clone());
                attached = Some(state);
            }
            Ok(None) => {}
            Err(error) => {
                session::report_shim_warning(STATE_NOT_STORED_WARNING);
                session::report_shim_debug(&format!("incremental state was not packed: {error:#}"));
            }
        }
    }
    // Kept to compare with a stored result for the same key below.
    let fresh_files = files.clone();
    let directory = canonical_json(&CacheDirectory {
        directories,
        files,
        symlinks: Vec::new(),
        version: 1,
    })?;
    let directory = staged_bytes(staging.path(), "directory.json", &directory)?;
    blobs.push(directory.clone());

    let result = RemoteActionResult {
        action: action.digest.clone(),
        metadata: Some(metadata.0),
        output_root: Some(directory.0),
        version: 1,
    };
    // A key another checkout already published keeps that record. Outputs
    // that embed the checkout path differ byte for byte between checkouts
    // under one key, which the store refuses by design. Declining before any
    // blob is sent means the compile that lost the race neither warns nor
    // leaves its blobs in the store unreferenced, and its prediction is still
    // recorded. Only a record that can be restored is kept: otherwise the
    // normal publication below is what repairs it, and an identical result
    // still goes through it so it is uploaded when remote writes are on.
    // The outputs on disk then converge on the kept record, so dependents
    // key the bytes the store serves rather than this compile's. Nothing was
    // stored, so the fresh outputs' digests are recorded as hashed; a file
    // that is then replaced gets its own entry.
    if let Some(existing) = existing_result_superseding(&result, outputs, candidates.split_dwarf) {
        session::record_file_digests(FileDigestScope::Content, hashed_outputs);
        converge_on_existing_result(&fresh_files, &existing, outputs, unit_kind);
        return Ok((action, None));
    }

    let mut requests = Vec::new();
    let mut published = BTreeSet::new();
    for (digest, source) in blobs {
        if published.insert(digest.clone()) {
            let link = linkable.contains(&source);
            requests.push(AgentRequest::StoreBlob {
                digest,
                source,
                link,
            });
        }
    }
    requests.push(AgentRequest::StoreActionResult {
        result: result.clone(),
    });
    let responses = session::request_agent(&requests);
    // Recorded after the store, because storing an output by hard link makes
    // it read-only, which moves its change time: an identity read before
    // would never match again, and every dependent would hash the output
    // anew.
    session::record_file_digests(
        FileDigestScope::Content,
        hashed_outputs
            .into_iter()
            .filter_map(|recorded| {
                if linkable.contains(&recorded.file.path) {
                    refresh_after_store(recorded)
                } else {
                    Some(recorded)
                }
            })
            .collect(),
    );
    for response in responses? {
        match response {
            AgentResponse::Stored { .. } | AgentResponse::ActionStored { .. } => {}
            // Another checkout published this key between the check above and
            // the store. That is the same expected difference, so keep its
            // record when it is intact.
            AgentResponse::Error { message }
                if message == mbx_cache_core::ACTION_CONFLICT_MESSAGE =>
            {
                let Some(existing) =
                    existing_result_superseding(&result, outputs, candidates.split_dwarf)
                else {
                    bail!(message);
                };
                session::report_shim_debug(&format!(
                    "result was not stored: {message}; another checkout's result for this key was kept"
                ));
                converge_on_existing_result(&fresh_files, &existing, outputs, unit_kind);
                return Ok((action, None));
            }
            AgentResponse::Error { message } => bail!(message),
            _ => bail!("cache agent returned an unexpected publish response"),
        }
    }
    // Stored on its own connection, after the result, so neither the result
    // nor its upload waits on it or fails with it. The record already names
    // it; a store or remote without it serves the result all the same.
    let Some(AttachedState {
        packed: Some((digest, source)),
        report,
        ..
    }) = attached
    else {
        return Ok((action, None));
    };
    let stored = session::request_agent(&[AgentRequest::StoreBlob {
        digest,
        source,
        link: false,
    }]);
    match stored.as_deref() {
        Ok([AgentResponse::Stored { .. }]) => Ok((action, report)),
        _ => {
            // A store keeping its free-space reserve has already said so once.
            let refused = matches!(
                stored.as_deref(),
                Ok([AgentResponse::Error { message }])
                    if message == mbx_cache_core::STORE_SPACE_REFUSED_MESSAGE
            );
            if !refused {
                session::report_shim_warning(STATE_NOT_STORED_WARNING);
            }
            session::report_shim_debug(&format!(
                "packed incremental state was not stored: {stored:?}"
            ));
            Ok((action, None))
        }
    }
}

/// The ledger entry for an output the store may have linked, re-read once
/// the store is done with it.
///
/// Unchanged, it stands as it was. Otherwise only the change time may differ,
/// and only on a file that is now read-only: that is what linking does, and
/// the store checked the file's change time across its own hash, so a write
/// before it would have been refused there. An output whose length,
/// modification time, or file changed, or that is writable again because the
/// store copied it after all, is left out, to be hashed again by whoever
/// reads it next.
fn refresh_after_store(recorded: RecordedFileDigest) -> Option<RecordedFileDigest> {
    let metadata = std::fs::metadata(&recorded.file.path).ok()?;
    let file = FileIdentity::for_digest_cache(&recorded.file.path, &metadata).ok()??;
    if file == recorded.file {
        return Some(recorded);
    }
    (metadata.permissions().readonly()
        && file.len == recorded.file.len
        && file.modified == recorded.file.modified
        && file.object == recorded.file.object)
        .then_some(RecordedFileDigest {
            file,
            digest: recorded.digest,
        })
}

/// Said once per build however many units fail to store their state: each
/// costs only that unit's head start in a later build.
const STATE_NOT_STORED_WARNING: &str = "incremental state was not stored with some results; later builds compile those units from scratch";

/// The staged file holding a packed session.
const STATE_ARCHIVE_FILE: &str = "state.tar.zst";

/// What packing a unit's incremental state cost.
#[derive(Debug, Clone, Copy)]
struct PackedState {
    /// The compressed blob stored.
    packed_bytes: u64,
    duration_ns: u64,
}

/// What a result carries in its incremental state directory.
#[derive(Clone, Copy)]
enum StateToAttach<'a> {
    /// The state of the unit at this path, packed, unless it holds a value
    /// of the environment the compilation read that its outputs do not.
    Unit {
        directory: &'a Path,
        environment: &'a BTreeMap<String, Option<String>>,
        cwd_remapped: bool,
    },
    /// Only the record of this checkout, naming no packed state.
    RecordOnly { cwd_remapped: bool },
}

/// A unit's state record, and the packed state it names, ready to publish
/// with its result.
struct AttachedState {
    /// The reserved directory, holding the state record, for the output
    /// tree's root.
    node: mbx_cache_core::CacheDirectoryNode,
    /// The packed session the record names, staged, when it names one.
    packed: Option<(CacheDigest, PathBuf)>,
    report: Option<PackedState>,
}

/// The checkout incremental state is recorded against: the session's
/// workspace root, resolved, as both packing and unpacking see it.
fn state_workspace_root() -> Result<PathBuf> {
    let root = std::env::var_os(session::WORKSPACE_ROOT_ENV)
        .map(PathBuf::from)
        .ok_or_else(|| jdx_err::err!("no workspace root is known"))?;
    Ok(std::fs::canonicalize(&root).unwrap_or(root))
}

/// Pack the newest finished session of the unit at `unit`, and build the
/// reserved incremental state directory whose record names it, adding the
/// directory's blobs to `blobs`.
///
/// The packed session is returned apart: no tree names it, so it is stored
/// on its own. `None` when the unit holds no finished session to pack, or one
/// that shows an environment value none of `outputs` does.
fn attach_state<'o>(
    staging: &Path,
    state: StateToAttach<'_>,
    outputs: impl IntoIterator<Item = &'o PathBuf>,
    blobs: &mut Vec<(CacheDigest, PathBuf)>,
) -> Result<Option<AttachedState>> {
    let started = Instant::now();
    let workspace_root = state_workspace_root()?;
    let (unit, environment, cwd_remapped) = match state {
        StateToAttach::Unit {
            directory,
            environment,
            cwd_remapped,
        } => (directory, environment, cwd_remapped),
        StateToAttach::RecordOnly { cwd_remapped } => {
            let (directory, record) = state_directory(
                staging,
                &incremental::archive::describe(&workspace_root, cwd_remapped, None)?,
            )?;
            blobs.push(record);
            blobs.push(directory.clone());
            return Ok(Some(AttachedState {
                node: state_directory_node(directory.0),
                packed: None,
                report: None,
            }));
        }
    };
    let archive = staging.join(STATE_ARCHIVE_FILE);
    let mut file = std::fs::File::create(&archive)
        .wrap_err_with(|| format!("could not create {}", archive.display()))?;
    if incremental::archive::pack_unit(unit, &workspace_root, cwd_remapped, &mut file)?.is_none() {
        return Ok(None);
    }
    drop(file);
    let shown = outputs.into_iter().map(PathBuf::as_path);
    if let Some(name) = incremental::exposure::unshown_variable(&archive, shown, environment)? {
        session::report_shim_debug(&format!(
            "incremental state was not stored: it holds the value of {name}, which the outputs do not"
        ));
        return Ok(None);
    }
    let archive_digest = CacheDigest::blake3_file(&archive)?;
    let (directory, record) = state_directory(
        staging,
        &incremental::archive::describe(&workspace_root, cwd_remapped, Some(&archive_digest))?,
    )?;
    let report = PackedState {
        packed_bytes: archive_digest.size,
        duration_ns: elapsed_ns(started),
    };
    blobs.push(record);
    blobs.push(directory.clone());
    Ok(Some(AttachedState {
        node: state_directory_node(directory.0),
        packed: Some((archive_digest, archive)),
        report: Some(report),
    }))
}

fn state_directory_node(digest: CacheDigest) -> mbx_cache_core::CacheDirectoryNode {
    mbx_cache_core::CacheDirectoryNode {
        digest,
        mode: 0o755,
        name: mbx_cache_core::INCREMENTAL_STATE_DIRECTORY.into(),
    }
}

fn elapsed_ns(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Said once per build however many units cannot use the state their
/// previous result carried: each only compiles without the head start.
const STATE_NOT_FETCHED_WARNING: &str = "incremental state from earlier results could not be used for some units; they compile from scratch";

/// Said once per build however many units it happened to.
const STATE_FAILED_COMPILER_WARNING: &str = "rustc failed with the incremental state of some units; the state was discarded and they were compiled again without it";

/// Said once per build, on the first build after the checkout moved: the
/// results it stores record this path, so the next build here finds none from
/// elsewhere.
const STATE_FROM_OTHER_ROOT_WARNING: &str = "incremental state from earlier results was packed in another checkout path, so some units compile without it; the results they store record this path";

/// What the previous result of a unit offered it.
enum PreviousState {
    /// No previous result, no state with it, or state of another format: the
    /// unit compiles from scratch and attaches its own.
    Absent,
    /// The unit now holds the previous result's state.
    Restored(SharedStateMetrics),
    /// The previous result was compiled at another checkout path.
    OtherRoot,
}

/// The result the store last recorded for this unit, from any checkout.
fn previous_action(compilation: &Compilation<'_>) -> Result<Option<CacheDigest>> {
    let invocation = compilation.invocation_digest()?;
    let responses = session::request_agent(&[AgentRequest::FindActionPrediction {
        task: prediction_task(&invocation),
        invocation: invocation.clone(),
    }])?;
    match responses.into_iter().next() {
        Some(AgentResponse::ActionPrediction {
            prediction: Some(prediction),
        }) if prediction.adapter == "rustc" && prediction.invocation == invocation => {
            Ok(Some(prediction.action))
        }
        Some(AgentResponse::ActionPrediction { .. }) => Ok(None),
        Some(AgentResponse::Error { message }) => bail!(message),
        _ => bail!("cache agent returned an unexpected action prediction response"),
    }
}

/// The result this checkout last restored for this unit, if any.
fn restored_action(compilation: &Compilation<'_>) -> Option<CacheDigest> {
    let unit = incremental_unit_identity(compilation).ok()?;
    read_churn_state(&churn_state_path(&unit)?)?.restored
}

/// Bring the state the result of `action` carried into `unit`, which holds no
/// finished session.
///
/// The action is [`previous_action`] or [`restored_action`]. Its result, the
/// output tree, the state directory and record, and the packed state the
/// record names are each looked up in the local store and then the remote.
/// Anything simply not there, evicted or expired included, is
/// [`PreviousState::Absent`]; an error means something was there and could
/// not be read or unpacked, or the agent could not be asked.
fn fetch_shared_state(
    compilation: &Compilation<'_>,
    action: CacheDigest,
    unit: &Path,
    cwd_remapped: bool,
) -> Result<PreviousState> {
    let responses = session::request_agent(&[AgentRequest::FindActionResult { action }])?;
    let result = match responses.into_iter().next() {
        Some(AgentResponse::ActionResult {
            result: Some(result),
        }) => result,
        Some(AgentResponse::ActionResult { result: None }) => return Ok(PreviousState::Absent),
        Some(AgentResponse::Error { message }) => bail!(message),
        _ => bail!("cache agent returned an unexpected action lookup response"),
    };
    let Some(root) = result.output_root else {
        return Ok(PreviousState::Absent);
    };
    let Some(root_path) = optional_blob(&root)? else {
        return Ok(PreviousState::Absent);
    };
    let directory: CacheDirectory = read_canonical_blob(&root_path, &root, "output directory")?;
    // A result compiled without the mode has no state directory.
    let Some(state) = directory
        .directories
        .iter()
        .find(|child| child.name == mbx_cache_core::INCREMENTAL_STATE_DIRECTORY)
    else {
        return Ok(PreviousState::Absent);
    };
    let Some(state_path) = optional_blob(&state.digest)? else {
        return Ok(PreviousState::Absent);
    };
    let Some(record) = fetch_state_record(&state_path, &state.digest)? else {
        return Ok(PreviousState::Absent);
    };
    let workspace_root = state_workspace_root()?;
    let record =
        std::fs::read(&record).wrap_err_with(|| format!("could not read {}", record.display()))?;
    let description =
        incremental::archive::check_description(&record, &workspace_root, cwd_remapped)?;
    match description.fit {
        incremental::archive::Fit::Usable => {}
        incremental::archive::Fit::OtherWorkspace { .. } => return Ok(PreviousState::OtherRoot),
        incremental::archive::Fit::OtherStateFormat { .. }
        | incremental::archive::Fit::OtherRemap => return Ok(PreviousState::Absent),
    }
    let Some(packed) = description.packed_state else {
        return Ok(PreviousState::Absent);
    };
    let fetch_started = Instant::now();
    // Packed state is stored apart from its result and may be gone from both
    // stores while the result is not.
    let Some(path) = optional_blob(&packed)? else {
        return Ok(PreviousState::Absent);
    };
    let fetch_ns = elapsed_ns(fetch_started);
    let unpack_started = Instant::now();
    match incremental::archive::unpack_unit(
        unit,
        compilation.invocation.crate_name(),
        &workspace_root,
        cwd_remapped,
        &path,
    )? {
        incremental::archive::Unpacked::Restored { bytes } => {
            Ok(PreviousState::Restored(SharedStateMetrics {
                restored: true,
                fetched_bytes: packed.size,
                fetch_ns,
                unpacked_bytes: bytes,
                unpack_ns: elapsed_ns(unpack_started),
                ..SharedStateMetrics::default()
            }))
        }
        incremental::archive::Unpacked::Kept | incremental::archive::Unpacked::Unfit(_) => {
            Ok(PreviousState::Absent)
        }
    }
}

/// The path of one blob in the local store, fetched from the remote when the
/// store lacks it; `None` when neither holds it.
fn optional_blob(digest: &CacheDigest) -> Result<Option<PathBuf>> {
    let responses = session::request_agent(&[AgentRequest::FindBlobs {
        digests: vec![digest.clone()],
    }])?;
    match responses.into_iter().next() {
        Some(AgentResponse::Blobs { paths }) if paths.len() == 1 => {
            Ok(paths.into_iter().next().flatten())
        }
        Some(AgentResponse::Error { message }) => bail!(message),
        _ => bail!("cache agent returned an unexpected blob lookup response"),
    }
}

/// Stage the reserved incremental state directory holding `record`,
/// returning the directory's blob and the record's.
fn state_directory(
    staging: &Path,
    record: &[u8],
) -> Result<((CacheDigest, PathBuf), (CacheDigest, PathBuf))> {
    let record = staged_bytes(staging, "state.json", record)?;
    let directory = canonical_json(&CacheDirectory {
        directories: Vec::new(),
        files: vec![CacheFileNode {
            digest: record.0.clone(),
            executable: false,
            mode: 0o644,
            name: mbx_cache_core::INCREMENTAL_STATE_RECORD.into(),
        }],
        symlinks: Vec::new(),
        version: 1,
    })?;
    let directory = staged_bytes(staging, "state-directory.json", &directory)?;
    Ok((directory, record))
}

/// A restorable result the store already holds for a key, with the local
/// blob behind each of its outputs.
struct ExistingResult {
    /// Each stored output, where it belongs in this invocation, and the blob
    /// holding its bytes.
    files: Vec<(CacheFileNode, PathBuf, PathBuf)>,
}

/// The restorable result the store already holds for this key when it
/// differs from `result`, which the store would refuse to replace.
fn existing_result_superseding(
    result: &RemoteActionResult,
    outputs: &RustcOutputs,
    split_dwarf: bool,
) -> Option<ExistingResult> {
    existing_restorable_result(result, outputs, split_dwarf)
        .ok()
        .flatten()
}

fn existing_restorable_result(
    result: &RemoteActionResult,
    outputs: &RustcOutputs,
    split_dwarf: bool,
) -> Result<Option<ExistingResult>> {
    let responses = session::request_agent(&[AgentRequest::FindActionResult {
        action: result.action.clone(),
    }])?;
    let Some(AgentResponse::ActionResult {
        result: Some(existing),
    }) = responses.into_iter().next()
    else {
        return Ok(None);
    };
    if existing == *result || existing.version != 1 || existing.action != result.action {
        return Ok(None);
    }
    let (Some(metadata_digest), Some(output_root_digest)) =
        (existing.metadata, existing.output_root)
    else {
        return Ok(None);
    };
    let roots = find_blobs(&[
        result.action.clone(),
        metadata_digest.clone(),
        output_root_digest.clone(),
    ])?;
    let metadata: RustcMetadata =
        read_canonical_blob(&roots[1], &metadata_digest, "rustc metadata")?;
    let directory: CacheDirectory =
        read_canonical_blob(&roots[2], &output_root_digest, "output directory")?;
    if metadata.version != 1 || metadata.kind != "rustc" {
        return Ok(None);
    }
    let mut digests = vec![metadata.stdout, metadata.stderr];
    // The entries restore would accept, so a record it would reject is
    // replaced rather than kept.
    let state_directory = directory
        .directories
        .first()
        .map(|child| child.digest.clone());
    let files = validated_outputs_with_dwarf(directory, outputs, split_dwarf)?;
    digests.extend(files.iter().map(|(node, _)| node.digest.clone()));
    digests.extend(state_directory.clone());
    let blobs = find_blobs(&digests)?;
    if let (Some(digest), Some(path)) = (&state_directory, blobs.last()) {
        require_state_record(path, digest)?;
    }
    let sources = blobs.get(2..2 + files.len()).ok_or_else(|| {
        jdx_err::err!("cache agent returned too few blobs for the existing result")
    })?;
    let files = files
        .into_iter()
        .zip(sources)
        .map(|((node, destination), source)| (node, destination, source.clone()))
        .collect();
    Ok(Some(ExistingResult { files }))
}

/// What converging on a stored result would do to the fresh outputs.
#[derive(Debug, PartialEq, Eq)]
enum ConvergencePlan {
    /// Replace these outputs, by name, with the stored ones.
    Replace(Vec<String>),
    /// Leave every output as compiled, for this reason.
    Keep(&'static str),
}

/// Decide whether the fresh outputs of a compile should give way to the
/// result the store kept for the same key.
///
/// A compile that could not look up its result and ran incrementally writes
/// an rlib whose archive member names carry a per-session suffix, so its bytes
/// differ from the stored rlib even though the metadata and every member's
/// contents agree. Every dependent keys that rlib, so leaving the fresh one in
/// place makes them all miss. Converging is only safe when the two results
/// are the same compilation: the same set of outputs and identical metadata,
/// which is what downstream crates compile against. The dep-info is this
/// checkout's own spelling of the stored placeholder form and is left alone.
fn convergence_plan(
    fresh: &[CacheFileNode],
    stored: &[CacheFileNode],
    dep_info: &str,
) -> ConvergencePlan {
    let fresh = fresh
        .iter()
        .map(|node| (node.name.as_str(), node))
        .collect::<BTreeMap<_, _>>();
    let stored = stored
        .iter()
        .map(|node| (node.name.as_str(), node))
        .collect::<BTreeMap<_, _>>();
    if !fresh.keys().eq(stored.keys()) {
        return ConvergencePlan::Keep("the output names differ");
    }
    let rmeta_differs = fresh.iter().any(|(name, node)| {
        Path::new(name).extension() == Some(OsStr::new("rmeta"))
            && stored[name].digest != node.digest
    });
    if rmeta_differs {
        return ConvergencePlan::Keep("the metadata differs");
    }
    let replace = fresh
        .iter()
        .filter(|(name, node)| **name != dep_info && stored[*name].digest != node.digest)
        .map(|(name, _)| (*name).to_string())
        .collect::<Vec<_>>();
    if replace.is_empty() {
        return ConvergencePlan::Keep("no output differs");
    }
    ConvergencePlan::Replace(replace)
}

/// Replace fresh outputs that differ from the result the store kept for this
/// key with the stored ones, so dependents key the bytes the store serves.
///
/// Best-effort: anything that goes wrong is reported as a debug message and
/// leaves the build as it was. Each file is staged in the output directory and
/// renamed into place on its own, so a failure midway leaves every output
/// either as compiled or as stored. Identical outputs are not touched at all,
/// not even their modification time, because Cargo may already have started
/// dependents on them.
fn converge_on_existing_result(
    fresh: &[CacheFileNode],
    existing: &ExistingResult,
    outputs: &RustcOutputs,
    unit_kind: Option<&str>,
) {
    let stored = existing
        .files
        .iter()
        .map(|(node, _, _)| node.clone())
        .collect::<Vec<_>>();
    let dep_info = outputs
        .dep_info
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let names = match convergence_plan(fresh, &stored, dep_info) {
        ConvergencePlan::Replace(names) => names,
        ConvergencePlan::Keep(reason) => {
            session::report_shim_debug(&format!(
                "outputs were kept as compiled beside the stored result: {reason}"
            ));
            return;
        }
    };
    match replace_with_stored_outputs(&names, existing, outputs, unit_kind) {
        Ok(replaced) => session::report_shim_debug(&format!(
            "converged on the stored result for this key: replaced {}",
            replaced.join(", ")
        )),
        Err(error) => session::report_shim_debug(&format!(
            "outputs were not converged on the stored result: {error:#}"
        )),
    }
}

fn replace_with_stored_outputs(
    names: &[String],
    existing: &ExistingResult,
    outputs: &RustcOutputs,
    unit_kind: Option<&str>,
) -> Result<Vec<String>> {
    let staging = tempfile::tempdir_in(&outputs.directory)?;
    let mut staged = Vec::with_capacity(names.len());
    for (index, (node, destination, source)) in existing
        .files
        .iter()
        .filter(|(node, _, _)| names.contains(&node.name))
        .enumerate()
    {
        let (temporary, _) = stage_stored_output(
            staging.path(),
            index,
            source,
            node,
            destination,
            outputs,
            unit_kind,
        )?;
        staged.push((temporary, node, destination));
    }
    // Renamed one at a time with no rollback: each rename replaces a whole
    // file, so stopping at a failure leaves the rest as compiled, which is
    // what they were before.
    let mut replaced = Vec::with_capacity(staged.len());
    let mut failure = None;
    for (temporary, node, destination) in staged {
        if let Err(error) = temporary.persist(destination) {
            failure = Some(jdx_err::err!(
                "failed to place {}: {}",
                destination.display(),
                error.error
            ));
            break;
        }
        replaced.push(CachedOutput {
            path: destination.clone(),
            digest: node.digest.clone(),
            executable: node.executable,
            mode: node.mode,
        });
    }
    // The fresh digests recorded earlier describe files that are gone; these
    // describe the ones now in their place.
    record_output_digests(&replaced);
    if let Some(error) = failure {
        let done = replaced
            .iter()
            .filter_map(|output| output.path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        if done.is_empty() {
            return Err(error);
        }
        return Err(error.wrap_err(format!("after replacing {}", done.join(", "))));
    }
    Ok(names.to_vec())
}

fn staged_bytes(directory: &Path, name: &str, bytes: &[u8]) -> Result<(CacheDigest, PathBuf)> {
    let path = directory.join(name);
    std::fs::write(&path, bytes)?;
    Ok((CacheDigest::blake3(bytes), path))
}

#[cfg(test)]
#[path = "rustc_tests.rs"]
mod tests;
