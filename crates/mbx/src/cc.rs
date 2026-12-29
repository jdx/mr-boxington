//! The C and C++ shim: identity, lookup, compilation, and publication.
//!
//! This mirrors [`crate::rustc`] with one structural difference. Cargo leaves a
//! dep-info file in the target directory that the rustc shim can read *before*
//! deciding what to compile, so that adapter has two ways to build a key. A C
//! compile leaves nothing behind -- the dependency list this adapter asks for
//! is its own, and publishing it would add a file the uncached build never
//! produced. So a warm lookup here is always prediction-driven: the invocation
//! fingerprint finds the inputs the last identical compile read, and those are
//! rehashed to rebuild the full key.

use crate::embedded_text;
use crate::materialize::{
    CachedCompilation, CachedOutput, Materialization, StagedOutputs, denormalize_output_text,
    executable_mode_matches, exit_code, file_mode, find_blobs, normalize_output_text,
    persist_outputs, read_canonical_blob, read_verified_blob, record_action_hit,
    record_verification, replay_bytes, resolve_executable, stage_verified_cached_output,
    staging_directory, validate_file_mode,
};
use crate::session;
use jdx_err::{Context, Result, bail};
use mbx_cache_cc::{
    BYPASS_ENVIRONMENT, CcAction, CcActionContext, CcBypassReason, CcCompilerFamily,
    CcCompilerIdentity, CcDepfile, CcDiscoveredInputs, CcInputPrediction, CcInvocation, CcLanguage,
    CcPathBindingScope, SEARCH_PATH_ENVIRONMENT, environment_inputs_for,
    environment_search_directories, is_system_path, manifest_snapshot, msvc_search_directories,
};
use mbx_cache_core::{
    ActionPrediction, AgentRequest, AgentResponse, CacheDigest, CacheDirectory, CacheFileNode,
    CcMetadata, FileDigestScope, FileIdentity, FileSnapshot, PathMapping, PinnedFile,
    RecordedFileDigest, RemoteActionResult, RestoreStats, canonical_json, normalize_mapped_path,
};
use mbx_cache_store::CC_PREDICTION_ADAPTER_PREFIX;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};
use std::time::{Duration, Instant, SystemTime};

const ADAPTER: &str = "cc";
// Keep the extended prediction payload out of older shims' manifests and
// flights. They reject unknown fields before checking the payload version.
const PREDICTION_ADAPTER: &str = "cc-path-binding-v5";
/// The name the previous payload was recorded under. This release reads it
/// when it has no record of its own, so updating mbx does not recompile every
/// C object once. Nothing is written under it. It can go once stores no longer
/// hold records an earlier release wrote.
///
/// That release did not look for wide or packed paths, so an object it may
/// have stored is searched before it is used; see [`needs_path_search`].
const EARLIER_PREDICTION_ADAPTER: &str = "cc-path-binding-v4";

// Cleanup finds C records by this prefix. A name without it would leave the
// records of replaced packages in the store, so it does not build.
const _: () = assert!(
    has_prefix(PREDICTION_ADAPTER, CC_PREDICTION_ADAPTER_PREFIX)
        && has_prefix(EARLIER_PREDICTION_ADAPTER, CC_PREDICTION_ADAPTER_PREFIX)
);

/// `str::starts_with`, which cannot be called in a constant.
const fn has_prefix(name: &str, prefix: &str) -> bool {
    match name.as_bytes().split_at_checked(prefix.len()) {
        Some((start, _)) => {
            let mut index = 0;
            while index < start.len() {
                if start[index] != prefix.as_bytes()[index] {
                    return false;
                }
                index += 1;
            }
            true
        }
        None => false,
    }
}

/// How long the answer about a fleet promise may take before the include
/// directories are scanned again even though no claim came of it. Longer than
/// most round trips, so that only an answer that was waited for costs that.
const RESCAN_AFTER: Duration = Duration::from_millis(100);

/// Compile one C or C++ translation unit, consulting the cache around it.
///
/// An `Err` is a bypass: the caller runs the real compiler transparently. Only
/// a successful compile is ever published, so a compiler error always reaches
/// the build exactly as it would have without mbx.
pub fn compile(compiler: &OsStr, arguments: &[OsString], language: CcLanguage) -> Result<ExitCode> {
    let _timing = crate::phase_timing::start("cc", None);
    let setup = crate::phase_timing::phase("key");
    let working_dir = std::env::current_dir()?;
    let mappings = path_mappings(&working_dir);
    let identity = compiler_identity(compiler, language, arguments)?;
    // Prefix maps enter the final parse so they are keyed like caller flags.
    // Named preprocessor output retains its original path spellings instead.
    let preprocessing = CcInvocation::parse_for(arguments, identity.family)?.is_preprocessing();
    let portable = if preprocessing {
        // Preprocessor output retains literal line markers and macro values;
        // its action identity includes the working directory and path roots.
        Portable {
            msvc: false,
            arguments: Vec::new(),
            values: Vec::new(),
        }
    } else {
        Portable::detect(&mappings, identity.family, &working_dir)
    };
    let given_arguments = arguments;
    let arguments = portable.applied_to(arguments);
    let arguments = arguments.as_ref();
    let invocation = CcInvocation::parse_for(arguments, identity.family)?;
    // The driver honors one `-MF`, and the shim's own dependency list is the
    // one it needs; the caller's is written by the shim once the files this
    // compilation read are known.
    let compiler_arguments = invocation.compiler_arguments(arguments);
    if let Some(name) = undecodable_environment(|name| std::env::var_os(name)) {
        return Err(CcBypassReason::UnsupportedEnvironment(name.into()).into());
    }
    let mut environment = environment_inputs_for(
        |name| std::env::var(name).ok(),
        invocation.sysroot(),
        identity.family,
    )?;
    if preprocessing {
        // With debug working-directory markers, GCC can honor a logical PWD
        // alias. It is output text, so it must also be part of the action key.
        environment.insert("PWD".into(), std::env::var("PWD").ok());
    }
    let mut unknown_names = None;
    if identity.family.is_msvc() {
        match msvc_include_names(&environment, &working_dir) {
            Ok(None) => {}
            Ok(Some(names)) => {
                environment.insert(INCLUDE_NAMES_KEY.into(), Some(names));
            }
            // Only the cache is refused. Returning the error here would also
            // run the compiler without a permit.
            Err(error) => unknown_names = Some(error.downcast::<CcBypassReason>()?),
        }
    }
    let mut context = CcActionContext {
        compiler: identity,
        working_dir: working_dir.clone(),
        path_mappings: mappings,
        environment,
        inputs: Vec::new(),
        search_order_dependent: None,
        search_order_operands: None,
    };

    drop(setup);
    let unversioned_digest = invocation.invocation_digest(&context)?;
    let invocation_digest = prediction_invocation(&unversioned_digest);
    let earlier_digest = versioned_invocation(EARLIER_PREDICTION_ADAPTER, &unversioned_digest);
    let _verification = session::verification::select(|| Ok(invocation_digest.clone()))?;
    let verify = session::verify_requested();
    let task = prediction_task(&invocation_digest);
    let mut verification = None;
    // A prediction that no longer describes the tree -- a header it named has
    // been deleted, say -- is not an error, it is simply no longer usable. It
    // must not abort the cache path: this adapter has no second way to build a
    // key, so bypassing here would leave the compilation permanently uncached,
    // with the same stale prediction failing the same way on every later build.
    // Falling through compiles and republishes, which replaces it.
    //
    // Nor is one used, wherever it came from, when the headers a search
    // directory holds are unknown: it may predate a header that now shadows
    // one it names. Such a compilation still waits for its permit below.
    let unknown_search = invocation
        .sysroot_relative_dir(context.compiler.family, &context.environment)
        .map(CcBypassReason::SysrootRelativeDirectory)
        .or(unknown_names);
    let found = if unknown_search.is_some() {
        None
    } else {
        find_prediction(&invocation_digest, &earlier_digest)?
    };
    let usable = found.and_then(|mut prediction| {
        let _phase = crate::phase_timing::phase("key");
        let discovered = prediction
            .discover(
                &working_dir,
                &context.path_mappings,
                session::file_digest_cache(),
            )
            .ok()?;
        prediction
            .confirm_assembler_inputs(&invocation, &discovered)
            .ok()?;
        Some((prediction, discovered))
    });
    // Whether an action lookup actually ran. A cold compilation has no
    // prediction to build a key from, so nothing was ever asked of the cache --
    // which the summary and the TUI report separately from a lookup that missed.
    let mut lookup = LookupState::default();
    if let Some((prediction, discovered)) = usable {
        let mut candidate = context.clone();
        discovered.clone().apply_to(&mut candidate)?;
        carry_wide_text_mark(&prediction, &mut candidate);
        let action = crate::phase_timing::measure("key", || {
            invocation.action_bound_to(candidate, prediction.path_binding())
        })?;
        lookup.record(
            &action,
            &invocation_digest,
            &prediction,
            could_share_workspace(&invocation),
        );
        // A restore that fails is a miss, not a bypass. Bypassing would leave
        // the compilation uncached and publish nothing, so a partial or corrupt
        // entry would fail the same way on every later build; compiling and
        // republishing is what repairs it.
        let restored = match restore_result(
            &action,
            &invocation,
            &discovered,
            !verify,
            needs_path_search(&prediction),
            &context.path_mappings,
            &context.working_dir,
        ) {
            Ok(restored) => restored,
            Err(error) => {
                session::report_restore_failure("cc result was not restored", &error);
                None
            }
        };
        if let Some(cached) = restored {
            record_prediction(
                &task,
                &invocation_digest,
                &action.digest,
                &prediction,
                None,
                None,
            );
            if !verify {
                write_caller_depfile(
                    &invocation,
                    discovered.files().map(|input| input.path.as_path()),
                );
                replay_bytes(&cached.stdout, &cached.stderr)?;
                record_action_hit(
                    &action.digest,
                    cached.restore,
                    &compilation_name(&invocation),
                );
                return Ok(ExitCode::SUCCESS);
            }
            verification = Some(cached);
        }
    }

    // Everything past this point would run the real compiler, so this is
    // where machine-wide coordination starts. The flight comes before the
    // permit: another build compiling this exact invocation right now is
    // waited for rather than duplicated, and the prediction a finished
    // flight left behind is one more chance to restore. Never in verify
    // mode, whose whole point is running the compiler, nor for a result that
    // will not be published, which nobody should wait for.
    let mut flight =
        if verify || unknown_search.is_some() || unknown_include_names(&context.compiler).is_some()
        {
            None
        } else {
            crate::scheduler::flight(
                PREDICTION_ADAPTER,
                &invocation_digest.hash,
                &compilation_name(&invocation),
            )
        };
    if let Some(flight) = &mut flight
        // Only when the payload can say something this session's own lookup
        // has not already said: either we waited and it is freshly
        // published, or nothing was ever looked up and it is the first
        // prediction we have.
        && (flight.waited() || !lookup.attempted)
        && let Some(payload) = flight.inherited()
    {
        match restore_flight_prediction(
            payload,
            &invocation,
            &context,
            &task,
            &invocation_digest,
            &mut lookup,
            None,
        ) {
            Ok(Some((action, cached, discovered))) => {
                flight.finish_restore(true);
                write_caller_depfile(
                    &invocation,
                    discovered.files().map(|input| input.path.as_path()),
                );
                replay_bytes(&cached.stdout, &cached.stderr)?;
                record_action_hit(&action, cached.restore, &compilation_name(&invocation));
                return Ok(ExitCode::SUCCESS);
            }
            Ok(None) => {}
            Err(error) => {
                session::report_restore_failure("a flight prediction was not restored", &error);
            }
        }
    }
    if let Some(flight) = &mut flight {
        flight.finish_restore(false);
    }
    // Taken before the compiler runs: the manifest that lands in the key is
    // computed afterwards, and comparing the two is what stops a header that
    // appeared mid-compile from being recorded as one the compiler had seen.
    let searchable = searchable_directories(&invocation, &context);
    let scan = || crate::phase_timing::measure("include_scan", || manifest_snapshot(&searchable));
    let mut before = match unknown_search {
        Some(reason) => Err(reason),
        None => scan(),
    };
    let mut remote_claim = None;
    // A released flight compiles now rather than wait on a fleet promise; see
    // the rustc wrapper. Nor does a compilation without a snapshot ask for one:
    // it will not be published, and other machines would wait for it.
    if before.is_ok() && flight.as_ref().is_some_and(|flight| !flight.released()) {
        let asked = Instant::now();
        match session::request_agent(&[AgentRequest::JoinActionPromise {
            adapter: PREDICTION_ADAPTER.into(),
            invocation: invocation_digest.clone(),
        }]) {
            Ok(responses) => match responses.into_iter().next() {
                Some(AgentResponse::ActionPromise {
                    claim: Some(claim),
                    prediction: None,
                }) => remote_claim = Some(claim),
                Some(AgentResponse::ActionPromise {
                    claim: None,
                    prediction: Some(prediction),
                }) if prediction.adapter == PREDICTION_ADAPTER
                    && prediction.invocation == invocation_digest =>
                {
                    match restore_flight_prediction(
                        &prediction.payload,
                        &invocation,
                        &context,
                        &task,
                        &invocation_digest,
                        &mut lookup,
                        Some(&prediction.action),
                    ) {
                        Ok(Some((action, cached, discovered))) => {
                            // Mirror the successful fleet handoff locally:
                            // the remote promise is ephemeral, while this
                            // record survives for the next local flight.
                            if let Some(flight) = &flight {
                                flight.leave(&prediction.payload);
                            }
                            write_caller_depfile(
                                &invocation,
                                discovered.files().map(|input| input.path.as_path()),
                            );
                            replay_bytes(&cached.stdout, &cached.stderr)?;
                            record_action_hit(
                                &action,
                                cached.restore,
                                &compilation_name(&invocation),
                            );
                            return Ok(ExitCode::SUCCESS);
                        }
                        Ok(None) => {}
                        Err(error) => session::report_restore_failure(
                            "a remote flight prediction was not restored",
                            &error,
                        ),
                    }
                }
                Some(AgentResponse::ActionPromise { .. }) => {}
                Some(AgentResponse::Error { message }) => session::report_shim_warning(&format!(
                    "remote flight coordination failed: {message}"
                )),
                _ => {}
            },
            Err(error) => session::report_shim_warning(&format!(
                "remote flight coordination failed: {error:#}"
            )),
        }
        // A header generated in the meantime is one the compiler does see.
        // With the older scan the result would not be published, which a claim
        // has other machines wait for.
        if remote_claim.is_some() || asked.elapsed() >= RESCAN_AFTER {
            before = scan();
        }
    }
    // Recorded here rather than where the prediction came up empty, because
    // a flight can still turn such a compilation into a real lookup.
    if !lookup.attempted {
        session::record_unconsulted();
    }

    let depfile_staging = staging_directory()?;
    let depfile = depfile_staging.path().join("compile.d");
    // The machine-wide permit is taken after every chance to hit the cache,
    // and the timer starts afterwards: time spent waiting for the machine is
    // not time this compilation cost.
    let required_inputs = invocation
        .required_inputs()
        .iter()
        .map(|path| absolute(path, &working_dir))
        .collect::<Vec<_>>();
    let input_snapshots =
        crate::util::snapshot_compiler_inputs(required_inputs.iter().map(PathBuf::as_path), None);
    let demand = crate::scheduler::Demand::new(&compilation_name(&invocation), false);
    let permit = crate::scheduler::pool().and_then(|pool| pool.admit(&demand));
    let started = Instant::now();
    let compilation_started = SystemTime::now();
    let mut command = Command::new(compiler);
    command.args(&compiler_arguments);
    command.args(invocation.dependency_arguments_for(&depfile, context.compiler.family));
    // An earlier hit may have linked this object to the store's read-only
    // copy of it, which the compiler cannot write over.
    let object = invocation.output_in(&working_dir);
    crate::materialize::clear_linked_outputs(std::iter::once(object.as_path()));
    let output = crate::phase_timing::measure("compiler", || {
        crate::supervision::output(&mut command, true)
    })
    .wrap_err_with(|| format!("failed to run {}", Path::new(compiler).display()))?;
    drop(permit);
    crate::scheduler::record_compiler_memory(&demand, &output.status);
    if verification.is_none() {
        session::check_disk_after_compile();
    }
    let duration_ns = duration_ns(started.elapsed());
    session::record_compiler_invocation_with_diagnostic(
        if verification.is_some() {
            "verification"
        } else if lookup.attempted {
            "miss"
        } else {
            "unconsulted"
        },
        Some(&compilation_name(&invocation)),
        duration_ns,
        lookup.diagnostic,
    );

    let verified = verification.is_some();
    if let Some(cached) = verification {
        let divergence = verification_divergence(&cached, &output);
        record_verification(divergence.is_none(), cached.restore, None);
        if let Some(divergence) = divergence {
            session::report_shim_warning(&crate::materialize::verification_warning(
                "cc",
                &compilation_name(&invocation),
                &cached.action,
                &divergence,
            ));
        }
    }

    replay_bytes(&output.stdout, &output.stderr)?;
    if !output.status.success() {
        return Ok(exit_code(output.status));
    }
    // Shadow verification audits an existing result; it must not try to
    // replace it with the fresh result, especially when they differ.
    // A failure to publish must not fail a compilation that already succeeded.
    if !verified
        && let Err(error) =
            verify_compiler_unchanged(compiler, language, given_arguments, &context.compiler)
                .and_then(|()| {
                    publish(
                        &invocation,
                        &mut context,
                        &depfile,
                        &output,
                        compilation_started,
                        &input_snapshots,
                        &task,
                        &invocation_digest,
                        duration_ns,
                        &searchable,
                        before,
                        flight.as_ref(),
                        remote_claim.as_deref(),
                        &portable,
                    )
                })
    {
        session::report_cc_publication_failure(&compilation_name(&invocation), &error);
    }
    // Owed whether or not the object was published: the build that asked for
    // the list reads it next. Written after publication, because the list
    // may land in a directory the compilation searched for headers, and a
    // file appearing there between the two manifest snapshots would read as
    // a header that appeared mid-compile.
    if invocation.caller_depfile().is_some() {
        match mbx_cache_cc::CcDepfile::read_for(&depfile, context.compiler.family) {
            Ok(listed) => {
                write_caller_depfile(&invocation, listed.files.iter().map(PathBuf::as_path))
            }
            Err(error) => session::report_shim_warning(&format!(
                "the caller's dependency list was not written: {error}"
            )),
        }
    }
    Ok(exit_code(output.status))
}

/// The first variable the driver acts on whose value is not UTF-8.
///
/// Such a value reads as unset where the environment is keyed, and the driver
/// would still search the directories it names.
fn undecodable_environment(lookup: impl Fn(&str) -> Option<OsString>) -> Option<&'static str> {
    BYPASS_ENVIRONMENT
        .iter()
        .chain(SEARCH_PATH_ENVIRONMENT)
        .copied()
        .find(|name| lookup(name).is_some_and(|value| value.to_str().is_none()))
}

/// Digest the inputs the compiler reported, build the key, and store the
/// object under it.
#[allow(clippy::too_many_arguments)]
fn publish(
    invocation: &CcInvocation,
    context: &mut CcActionContext,
    depfile: &Path,
    output: &Output,
    compilation_started: SystemTime,
    input_snapshots: &std::io::Result<BTreeMap<PathBuf, FileSnapshot>>,
    task: &str,
    invocation_digest: &CacheDigest,
    duration_ns: u64,
    searchable: &BTreeSet<PathBuf>,
    before: Result<BTreeMap<PathBuf, CacheDigest>, CcBypassReason>,
    flight: Option<&crate::scheduler::Flight>,
    remote_claim: Option<&str>,
    portable: &Portable,
) -> Result<()> {
    let _phase = crate::phase_timing::phase("store");
    // Nothing read below could make up for a missing snapshot.
    if let Err(reason) = &before {
        return Err(reason.clone().into());
    }
    let input_snapshots = input_snapshots
        .as_ref()
        .map_err(|error| jdx_err::err!(error.to_string()))?;
    let discovered = discover(invocation, context, depfile)?;
    discovered.verify_not_modified_since_with_snapshots(compilation_started, input_snapshots)?;
    verify_search_path_unchanged(searchable, before)?;
    verify_msvc_include_names(context)?;
    discovered.verify()?;
    discovered.clone().apply_to(context)?;
    // Debug remapping does not change runtime strings such as __FILE__. If
    // an object retains a path, bind its action to the literal paths instead
    // of discarding it or restoring another checkout's runtime strings.
    // Addressed absolutely from here on: `-o` may be relative to the compiler's
    // working directory, and the cache agent that stores the object does not
    // share it. OpenSSL's makefiles compile every object that way.
    let object = invocation.output_in(&context.working_dir);
    let retained = portable.retained(&object, &context.path_mappings);
    if retained != Retained::Unknown && embedded_text::may_hold_wide_path(&std::fs::read(&object)?)
    {
        context
            .environment
            .insert(WIDE_TEXT_KEY.into(), Some("1".into()));
    }
    let mut prediction = invocation.prediction(context, duration_ns)?;
    prediction.path_specific = !retained.is_clean();
    prediction.bound_roots = retained.bound_roots();
    if retained.names_the_checkout()
        && std::env::var_os("MBX_CC_STORE_PATH_SPECIFIC")
            .is_some_and(|value| value == "0" || value.is_empty())
    {
        return Err(CcBypassReason::PathSpecificStorageDisabled.into());
    }
    // The prediction has just read every header for the search-order answer.
    // Building the key without it reads them all again, which on a C-heavy
    // build script cost about as much as everything else mbx does per object.
    prediction.lend_search_order_to(context);
    let action = invocation.action_bound_to(context.clone(), prediction.path_binding())?;
    if let Err(error) = publish_result(&action, &object, output, &context.path_mappings) {
        // GCC can name a random assembler tempfile in stderr. An immutable
        // result may already exist even though this task has no prediction.
        // Validate it without replacing this compile's output, and only reuse
        // its prediction when stdout and the object (including mode) agree.
        let existing = restore_result(
            &action,
            invocation,
            &discovered,
            false,
            // Accepted below only if it equals the object just searched.
            false,
            &context.path_mappings,
            &context.working_dir,
        );
        if !matches!(existing, Ok(Some(ref cached)) if publication_outputs_match(cached, output)) {
            return Err(error);
        }
    }
    record_prediction(
        task,
        invocation_digest,
        &action.digest,
        &prediction,
        flight,
        remote_claim,
    );
    Ok(())
}

/// The last actual lookup, including one supplied by a local or remote flight.
#[derive(Default)]
struct LookupState {
    attempted: bool,
    diagnostic: Option<mbx_cache_core::ActionDiagnostic>,
}

impl LookupState {
    fn record(
        &mut self,
        action: &CcAction,
        invocation: &CacheDigest,
        prediction: &CcInputPrediction,
        could_share_workspace: bool,
    ) {
        self.attempted = true;
        self.diagnostic = prediction.path_specific.then(|| {
            let mut components = BTreeMap::from([
                ("compilation unit".into(), invocation.clone()),
                (
                    "path-specific C object".into(),
                    CacheDigest::blake3(b"path-specific"),
                ),
            ]);
            // Which roots the object names, for `mbx explain` to say where it
            // can be reused.
            for root in prediction.bound_roots.iter().flatten() {
                components.insert(
                    format!("{}{root}", crate::explain::RETAINED_ROOT_COMPONENT),
                    CacheDigest::blake3(root.as_bytes()),
                );
            }
            if could_share_workspace {
                components.insert(
                    crate::explain::UNSHARED_WORKSPACE_COMPONENT.into(),
                    CacheDigest::blake3(b"unshared"),
                );
            }
            mbx_cache_core::ActionDiagnostic {
                action: action.digest.clone(),
                components,
                inputs: Default::default(),
            }
        });
    }
}

/// Whether turning `share_workspace_root` on would change this compilation.
/// Preprocessed output keeps its literal paths either way.
fn could_share_workspace(invocation: &CcInvocation) -> bool {
    !invocation.is_preprocessing() && !session::share_workspace_root_requested()
}

/// Restore through the prediction a flight left behind.
///
/// The payload gets exactly the treatment a manifest prediction does -- its
/// inputs rehashed, the key rebuilt, the store consulted -- so the worst a
/// stale or foreign record can do is miss. A restore that works is recorded
/// into this session's own manifest, which is how the next build finds it
/// without a flight.
fn restore_flight_prediction(
    payload: &str,
    invocation: &CcInvocation,
    context: &CcActionContext,
    task: &str,
    invocation_digest: &CacheDigest,
    lookup: &mut LookupState,
    recorded_action: Option<&CacheDigest>,
) -> Result<Option<(CacheDigest, CachedCompilation, CcDiscoveredInputs)>> {
    let _phase = crate::phase_timing::phase("key");
    let mut prediction: CcInputPrediction = serde_json::from_str(payload)?;
    let discovered = prediction.discover(
        &context.working_dir,
        &context.path_mappings,
        session::file_digest_cache(),
    )?;
    prediction.confirm_assembler_inputs(invocation, &discovered)?;
    let mut candidate = context.clone();
    discovered.clone().apply_to(&mut candidate)?;
    carry_wide_text_mark(&prediction, &mut candidate);
    let action = crate::phase_timing::measure("key", || {
        invocation.action_bound_to(candidate, prediction.path_binding())
    })?;
    if recorded_action.is_some_and(|recorded| recorded != &action.digest) {
        bail!("the action promise no longer matches its predicted inputs");
    }
    lookup.record(
        &action,
        invocation_digest,
        &prediction,
        could_share_workspace(invocation),
    );
    let restored = restore_result(
        &action,
        invocation,
        &discovered,
        true,
        needs_path_search(&prediction),
        &context.path_mappings,
        &context.working_dir,
    )?;
    let Some(cached) = restored else {
        return Ok(None);
    };
    record_prediction(
        task,
        invocation_digest,
        &action.digest,
        &prediction,
        None,
        None,
    );
    Ok(Some((action.digest, cached, discovered)))
}

/// Write the dependency list the caller asked the driver for, from the files
/// this compilation is known to have read.
///
/// Best-effort: the object is already in place, and a build whose list is
/// missing rebuilds that object at worst. For `-MMD` the system headers are
/// left out the way the driver would leave them out; a header the shim cannot
/// tell is a system one stays in, which only makes the list more cautious.
fn write_caller_depfile<'a>(invocation: &CcInvocation, files: impl Iterator<Item = &'a Path>) {
    let Some(caller) = invocation.caller_depfile() else {
        return;
    };
    let files = files
        .filter(|path| !caller.user_headers_only || !mbx_cache_cc::is_system_path(path))
        .map(Path::to_path_buf)
        .collect::<Vec<_>>();
    let rendered = mbx_cache_cc::CcDepfile::render(
        &caller.targets,
        &files,
        invocation.source(),
        caller.phony_targets,
    );
    let written = (|| {
        if let Some(parent) = caller
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&caller.path, rendered)
    })();
    if let Err(error) = written {
        session::report_shim_warning(&format!(
            "the caller's dependency list {} was not written: {error}",
            caller.path.display()
        ));
    }
}

/// The workspace root, when `share_workspace_root` asks for checkouts to share
/// objects. The working directory and `OUT_DIR` can lie inside it.
///
/// GCC and Clang can record either spelling of a root reached through a link
/// (`/var` against `/private/var` on macOS), so both are mapped. `cl.exe`
/// keeps the spelling it was given; the canonical Windows form is a verbatim
/// path it never records.
fn shared_workspace_root(family: CcCompilerFamily) -> Vec<String> {
    let Some(root) = session::share_workspace_root_requested()
        .then(|| session_path(session::WORKSPACE_ROOT_ENV))
        .flatten()
    else {
        return Vec::new();
    };
    let canonical = (!family.is_msvc())
        .then(|| std::fs::canonicalize(&root).ok())
        .flatten();
    [Some(root), canonical]
        .into_iter()
        .flatten()
        .filter_map(|path| path.to_str().map(str::to_owned))
        .collect()
}

/// Place the workspace root among the more specific directories.
///
/// The compilers disagree on which map wins when several match a path:
/// `cl.exe` applies the first `/pathmap`, GCC and Clang the last
/// `-fdebug-prefix-map`. The root contains the other directories, so it goes
/// where it loses: last for `cl.exe`, first for the others.
fn ordered_with_workspace_root(
    family: CcCompilerFamily,
    roots: Vec<String>,
    mut values: Vec<String>,
) -> Vec<String> {
    if family.is_msvc() {
        values.extend(roots);
    } else {
        values.splice(0..0, roots);
    }
    values
}

/// The environment values whose absolute paths a compilation is made
/// independent of, and the check that says it really was.
///
/// This is the C and C++ half of what [`crate::rustc::Portable`] does, and it
/// exists for the same reason. `OUT_DIR` differs per checkout and per target
/// directory, a build script that generates headers there passes it as an
/// include directory, and the compiler records that directory in the debug
/// information of every object it produces. The key already normalizes those
/// paths, so without this the cache serves an object naming a directory it
/// was not built in -- equivalent, but not the artifact this compilation
/// would have written, and every qualification run says so once per object.
///
/// Two things must hold, exactly as they must for rustc.
/// `-fdebug-prefix-map` makes the compiler record the placeholder instead of
/// the real path, covering the debug information it writes itself. It does
/// not cover a path the source keeps as a string, so the object is read
/// before publishing and a compilation whose output still carries the value
/// is not published at all.
///
/// `-fdebug-prefix-map` rather than `-ffile-prefix-map`: the latter also
/// rewrites `__FILE__`, which a C program can print or assert on, and
/// changing what a program says at runtime is not this cache's business.
///
/// With `share_workspace_root` the workspace root is mapped too, so objects
/// built from two checkouts of one commit match. `cl.exe`'s `/pathmap` also
/// rewrites `__FILE__` there; that is the cost of the setting.
struct Portable {
    /// Flags appended to the real compiler invocation, one per value.
    arguments: Vec<OsString>,
    /// The literal values, for the check before publishing.
    values: Vec<String>,
    /// Whether the compiler is `cl.exe`, which needs more than a map.
    msvc: bool,
}

impl Portable {
    /// Normalize debug paths for the working directory and shared build outputs.
    fn detect(mappings: &[PathMapping], family: CcCompilerFamily, working_dir: &Path) -> Self {
        // Debug information records the compiler's working directory even
        // when every source argument is relative. Normalize it as well as
        // OUT_DIR so equivalent checkouts produce identical debug objects.
        // Clang honors the logical PWD (e.g. /var on macOS), while Rust's
        // current_dir reports /private/var. Map both spellings only when they
        // identify the same directory.
        let physical_dir =
            std::fs::canonicalize(working_dir).unwrap_or_else(|_| working_dir.to_path_buf());
        let logical_dir = std::env::var("PWD").ok().filter(|value| {
            Path::new(value).is_absolute()
                && std::fs::canonicalize(value).is_ok_and(|path| path == physical_dir)
        });
        // This working-directory remap is for GCC/Clang debug objects. For
        // MSVC the compiler records the `-Fo` path, not its working
        // directory, so only OUT_DIR is mapped.
        let values: Vec<String> = working_dir
            .to_str()
            .map(str::to_owned)
            .into_iter()
            .chain(logical_dir)
            .filter(|_| !family.is_msvc())
            .chain(
                PORTABLE_ENVIRONMENT
                    .iter()
                    .filter(|_| session::share_out_dir_requested())
                    .filter_map(|name| std::env::var(name).ok()),
            )
            .collect();
        let values = ordered_with_workspace_root(family, shared_workspace_root(family), values);
        Self::from_values(mappings, family, values)
    }

    /// Map each spelling once, retaining distinct aliases needed by the compiler.
    fn from_values(
        mappings: &[PathMapping],
        family: CcCompilerFamily,
        values: impl IntoIterator<Item = String>,
    ) -> Self {
        let mut portable = Self {
            arguments: Vec::new(),
            values: Vec::new(),
            msvc: family.is_msvc(),
        };
        let mut seen = BTreeSet::new();
        for value in values
            .into_iter()
            .filter(|value| Path::new(value).is_absolute())
        {
            if !seen.insert(value.clone()) {
                continue;
            }
            // Resolve aliases for mapping without changing the spelling the
            // compiler's debug information needs to replace.
            let canonical = std::fs::canonicalize(&value).unwrap_or_else(|_| PathBuf::from(&value));
            let Ok(placeholder) =
                normalize_mapped_path(Path::new(&value), Path::new("/"), mappings)
                    .or_else(|_| normalize_mapped_path(&canonical, Path::new("/"), mappings))
            else {
                continue;
            };
            // `cl.exe` compares the map's source side with the spelling it
            // records, and Cargo's OUT_DIR can mix in a forward slash that
            // the recorded `-Fo` path does not match. Spell it with
            // backslashes only, and keep both spellings for the check that
            // an output no longer names the directory.
            let spelled = if family.is_msvc() {
                value.replace('/', "\\")
            } else {
                value.clone()
            };
            let mut flag = OsString::from(if family.is_msvc() {
                "/pathmap:"
            } else {
                "-fdebug-prefix-map="
            });
            flag.push(&spelled);
            flag.push("=");
            flag.push(&placeholder);
            portable.arguments.push(flag);
            if spelled != value {
                portable.values.push(spelled);
            }
            portable.values.push(value);
        }
        portable
    }

    fn applied_to<'a>(&self, arguments: &'a [OsString]) -> Cow<'a, [OsString]> {
        if self.arguments.is_empty() {
            return Cow::Borrowed(arguments);
        }
        let mut applied = arguments.to_vec();
        applied.extend(self.arguments.iter().cloned());
        if self.msvc {
            // `cl.exe` ignores `/pathmap` (warning D9007) unless the
            // compiler is also asked to be deterministic. The mode turns
            // `__DATE__`, `__TIME__` and `__TIMESTAMP__` into warning C5048,
            // which `/wd5048` keeps from failing a `/WX` build. Such a
            // compilation is still never cached: the inputs are scanned for
            // the macros, and so are the command-line definitions.
            //
            // A caller that already chose a policy for C5048 (`/we5048` to
            // fail on it, or `/w15048` to show it) keeps that choice: the
            // later `/wd5048` would silence it and let the compile succeed.
            let sets_policy = |argument: &OsString| {
                let argument = argument.to_string_lossy().to_ascii_lowercase();
                argument.strip_prefix(['/', '-']).is_some_and(|option| {
                    matches!(option, "we5048" | "wd5048") || {
                        option
                            .strip_prefix('w')
                            .is_some_and(|rest| rest.len() == 5 && rest.ends_with("5048"))
                    }
                })
            };
            let deterministic = |argument: &OsString| {
                argument
                    .to_string_lossy()
                    .eq_ignore_ascii_case("/experimental:deterministic")
            };
            if !arguments.iter().any(deterministic) {
                applied.push("/experimental:deterministic".into());
            }
            if !arguments.iter().any(sets_policy) {
                applied.push("/wd5048".into());
            }
        }
        Cow::Owned(applied)
    }

    /// Which of the values the key normalized away an output still names.
    ///
    /// The answer is per mapped root, because that is what decides who can
    /// reuse the object. One that names a registry source through `__FILE__`
    /// is the same object in every checkout with that Cargo home; one that
    /// names a file of the checkout is not.
    fn retained(&self, path: &Path, mappings: &[PathMapping]) -> Retained {
        // Keys normalize every mapped root, even when no debug-prefix flag
        // was injected for it (for example a generated source under target).
        // Check both logical and canonical spellings, as the key builder does.
        // A value is a spelling of a directory under some root, and is looked
        // up only if the output names it.
        let mut spellings = self
            .values
            .iter()
            .map(|value| (value.clone(), BTreeSet::new()))
            .collect::<BTreeMap<String, BTreeSet<&str>>>();
        for mapping in mappings {
            for spelling in [
                Some(mapping.root.clone()),
                std::fs::canonicalize(&mapping.root).ok(),
            ]
            .into_iter()
            .flatten()
            .flat_map(mapping_root_spellings)
            {
                // Two roots can share a spelling, when one is a link to the
                // other. An output that names it names both.
                spellings
                    .entry(spelling)
                    .or_default()
                    .insert(&mapping.placeholder);
            }
        }
        // A mapped value (the workspace root, say) rewrites the roots below it
        // to the value's placeholder plus the rest of the path, so an object
        // names `${workspace}/target/...` and never the literal target root.
        // Look for that spelling too, and bind it to the root it stands for.
        // The value and the root can each be spelled through a link, so try
        // the spelling given and the canonical one on both sides.
        for value in &self.values {
            let canonical_value =
                std::fs::canonicalize(value).unwrap_or_else(|_| PathBuf::from(value));
            for value in [PathBuf::from(value), canonical_value] {
                let Ok(mapped) = normalize_mapped_path(&value, Path::new("/"), mappings) else {
                    continue;
                };
                for mapping in mappings {
                    for root in [
                        Some(mapping.root.clone()),
                        std::fs::canonicalize(&mapping.root).ok(),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        // A prefix map rewrites text, so `/repo` also rewrites
                        // `/repo-target`: match the textual prefix and keep
                        // the suffix as written.
                        // On Unix a backslash can be part of a name, so only
                        // Windows paths get their separators unified.
                        let text = |path: &Path| {
                            let text = path.to_string_lossy().into_owned();
                            if cfg!(windows) {
                                text.replace('\\', "/")
                            } else {
                                text
                            }
                        };
                        let root_text = text(&root);
                        let value_text = text(&value);
                        let Some(rest) = root_text.strip_prefix(value_text.as_str()) else {
                            continue;
                        };
                        if rest.is_empty() {
                            continue;
                        }
                        spellings
                            .entry(format!("{mapped}{rest}"))
                            .or_default()
                            .insert(&mapping.placeholder);
                    }
                }
            }
        }
        let Ok(contents) = std::fs::read(path) else {
            // Unreadable is not evidence of cleanliness.
            return Retained::Unknown;
        };
        if embedded_text::may_hide_text(&contents) {
            return Retained::Unknown;
        }
        let mut roots = BTreeSet::new();
        for (value, placeholders) in &spellings {
            let slashes = value.replace('\\', "/");
            // Windows canonicalization returns verbatim paths, while compiler
            // strings usually use ordinary drive or UNC spellings.
            let plain = if let Some(unc) = slashes.strip_prefix("//?/UNC/") {
                format!("//{unc}")
            } else {
                slashes.strip_prefix("//?/").unwrap_or(&slashes).to_owned()
            };
            if ![value.as_str(), &slashes, &plain, &plain.replace('/', "\\")]
                .iter()
                .any(|spelling| embedded_text::contains(&contents, spelling))
            {
                continue;
            }
            if !placeholders.is_empty() {
                roots.extend(placeholders.iter().map(|name| (*name).to_owned()));
                continue;
            }
            match root_placeholder(value, mappings) {
                Some(placeholder) => roots.insert(placeholder),
                // Named, and under no root that could be bound for it.
                None => return Retained::Unknown,
            };
        }
        Retained::Roots(roots)
    }
}

/// The roots that are one checkout's own. An object that names any of them is
/// of no use to another checkout. One that names only the others (Cargo's
/// home, the toolchain, an SDK) is the same object wherever those are the same.
pub(crate) const CHECKOUT_ROOTS: &[&str] = &["target", "workspace", "package"];

/// What an output still names of the paths its key normalized away.
#[derive(Debug, PartialEq, Eq)]
enum Retained {
    /// Paths under the roots with these placeholders, and no others. Empty
    /// for an output that names none.
    Roots(BTreeSet<String>),
    /// A path that belongs to no known root, or an output that was not read.
    Unknown,
}

impl Retained {
    /// Whether the output can be shared by every equivalent checkout.
    fn is_clean(&self) -> bool {
        matches!(self, Self::Roots(roots) if roots.is_empty())
    }

    /// Whether only the checkout that built the output can reuse it, which is
    /// what `cc_store_path_specific = false` declines to store.
    fn names_the_checkout(&self) -> bool {
        match self {
            Self::Unknown => true,
            Self::Roots(roots) => roots
                .iter()
                .any(|root| CHECKOUT_ROOTS.contains(&root.as_str())),
        }
    }

    /// The roots a prediction records for an output that is not clean. `None`
    /// leaves the action tied to every root.
    fn bound_roots(&self) -> Option<Vec<String>> {
        match self {
            Self::Roots(roots) if !roots.is_empty() => Some(roots.iter().cloned().collect()),
            _ => None,
        }
    }
}

/// The key entry of an object that holds what looks like a wide path, and was
/// searched before it was stored. An earlier release never stores a result
/// under such a key, so the object needs no second search, which could only
/// turn it away. No variable has `=` in its name.
const WIDE_TEXT_KEY: &str = "mbx=wide-text";

fn holds_marked_wide_text(prediction: &CcInputPrediction) -> bool {
    prediction
        .environment
        .iter()
        .any(|name| name == WIDE_TEXT_KEY)
}

/// Look for the result a prediction describes under the key it was stored by.
fn carry_wide_text_mark(prediction: &CcInputPrediction, context: &mut CcActionContext) {
    if holds_marked_wide_text(prediction) {
        context
            .environment
            .insert(WIDE_TEXT_KEY.into(), Some("1".into()));
    }
}

/// Whether a stored object has to be searched for the paths that earlier
/// releases passed over, which may have stored it under the same key.
///
/// A record of this release does not settle it: a shared cache keeps the first
/// result stored under a key, which need not be the one the record is about.
/// An object this release stores under such a key always passes the search.
fn needs_path_search(prediction: &CcInputPrediction) -> bool {
    // A result tied to every root is only ever used where it was built, and
    // only a release that searched it marks one as holding wide text.
    prediction.path_binding() != CcPathBindingScope::EveryRoot
        && !holds_marked_wide_text(prediction)
}

/// Whether an object an earlier release may have stored holds nothing that its
/// search for paths passed over.
///
/// Another checkout may have built the object, and the record does not say
/// where that was, so any wide path counts and not only those of this one.
fn earlier_object_is_usable(object: &Path) -> bool {
    std::fs::read(object).is_ok_and(|contents| {
        !embedded_text::may_hide_text(&contents) && !embedded_text::may_hold_wide_path(&contents)
    })
}

/// The placeholder of the root a directory lies under, by either spelling.
fn root_placeholder(value: &str, mappings: &[PathMapping]) -> Option<String> {
    let canonical = std::fs::canonicalize(value).unwrap_or_else(|_| PathBuf::from(value));
    let normalized = normalize_mapped_path(Path::new(value), Path::new("/"), mappings)
        .or_else(|_| normalize_mapped_path(&canonical, Path::new("/"), mappings))
        .ok()?;
    let (placeholder, _) = normalized.strip_prefix("${")?.split_once('}')?;
    Some(placeholder.to_owned())
}

/// Include the logical spellings of macOS's system directory aliases only
/// when they resolve to the same root. Canonicalization alone loses them.
fn mapping_root_spellings(path: PathBuf) -> Vec<String> {
    let mut spellings = Vec::new();
    if let Some(value) = path.to_str() {
        spellings.push(value.to_owned());
    }
    #[cfg(target_os = "macos")]
    if let Ok(relative) = path.strip_prefix("/private") {
        let logical = Path::new("/").join(relative);
        if let (Ok(physical), Ok(alias)) = (
            std::fs::canonicalize(&path),
            std::fs::canonicalize(&logical),
        ) && physical == alias
            && let Some(value) = logical.to_str()
        {
            spellings.push(value.to_owned());
        }
    }
    spellings
}

/// The environment values a C or C++ compilation may be made independent of.
///
/// `OUT_DIR` alone, for the same reason the rustc adapter names only that one:
/// it is what a build script hands its own compilations, and what differs
/// between two checkouts and two target directories.
const PORTABLE_ENVIRONMENT: &[&str] = &["OUT_DIR"];

/// Read the dependency list and turn it into digested inputs.
fn discover(
    invocation: &CcInvocation,
    context: &CcActionContext,
    depfile: &Path,
) -> Result<CcDiscoveredInputs> {
    let dependencies = CcDepfile::read_for(depfile, context.compiler.family)?;
    let mut files = BTreeSet::new();
    for path in dependencies
        .files
        .into_iter()
        .chain(invocation.required_inputs().iter().map(ToOwned::to_owned))
    {
        files.insert(absolute(&path, &context.working_dir));
    }
    let discovered = CcDiscoveredInputs::collect(
        &context.working_dir,
        files.clone(),
        manifest_directories(invocation, context, &files),
        session::file_digest_cache(),
    )?;
    // After collecting, which refuses anything but a regular file: opening a
    // pipe the compiler drained would wait for a writer that is gone.
    invocation.validate_discovered_inputs(&discovered)?;
    Ok(discovered)
}

/// Directories a shadowing header could appear in that are known before the
/// compiler runs.
///
/// The include search path and the source's own directory are named on the
/// command line or by a search-path variable such as `CPATH`, so they can be
/// snapshotted up front. A directory reached only through a header that
/// includes its neighbour is not known until the dependency list names it,
/// and is covered by the digests of the files that were actually read.
fn searchable_directories(
    invocation: &CcInvocation,
    context: &CcActionContext,
) -> BTreeSet<PathBuf> {
    let working_dir = &context.working_dir;
    invocation
        .include_dirs()
        .iter()
        .map(|directory| absolute(directory, working_dir))
        .chain(environment_search_directories(
            &context.environment,
            working_dir,
        ))
        .chain(
            invocation
                .source()
                .parent()
                .map(|parent| absolute(parent, working_dir)),
        )
        .filter(|directory| !is_system_include_path(directory))
        .collect()
}

/// Reject a compilation whose include search path shifted underneath it.
fn verify_search_path_unchanged(
    searchable: &BTreeSet<PathBuf>,
    before: Result<BTreeMap<PathBuf, CacheDigest>, CcBypassReason>,
) -> Result<()> {
    // A later successful walk cannot establish what the compiler saw when
    // the pre-compilation snapshot failed. Compile normally, but do not cache.
    let before = before?;
    let after = crate::phase_timing::measure("include_scan", || manifest_snapshot(searchable))?;
    for (directory, digest) in &before {
        if after.get(directory) != Some(digest) {
            return Err(
                CcBypassReason::SearchPathModifiedDuringCompilation(directory.clone()).into(),
            );
        }
    }
    Ok(())
}

/// The key entry for the file names in the directories `INCLUDE` lists. No
/// variable has `=` in its name, so this cannot collide with one.
const INCLUDE_NAMES_KEY: &str = "mbx=include-names";

/// Digest the file names in the directories `INCLUDE` and `EXTERNAL_INCLUDE`
/// list, so a header that newly shadows one from a later directory changes the
/// key. Nothing when every directory belongs to the toolset or an SDK.
///
/// A directory given with `/I` has a manifest among the inputs instead. That
/// needs a mapped root, and a Visual Studio prompt lists directories under
/// none, such as the .NET Framework SDK's. The key holds these paths as text
/// already, so naming the files beside it binds nothing further.
fn msvc_include_names(
    environment: &BTreeMap<String, Option<String>>,
    working_dir: &Path,
) -> Result<Option<String>> {
    include_names(msvc_search_directories(environment, working_dir))
}

/// Digest the names of the headers in `directories`, which are searched in this
/// order. Nothing when every one belongs to the toolset or an SDK.
fn include_names(directories: Vec<PathBuf>) -> Result<Option<String>> {
    let directories = directories
        .into_iter()
        .filter(|directory| !is_system_include_path(directory))
        .collect::<Vec<_>>();
    if directories.is_empty() {
        return Ok(None);
    }
    let searched = directories.iter().cloned().collect();
    let names = crate::phase_timing::measure("include_scan", || manifest_snapshot(&searched))?;
    // In search order and without the paths. The key has the variables or the
    // configuration as written, and a relative directory resolves differently
    // in each checkout.
    // One listed within another has no digest of its own.
    let names = directories
        .iter()
        .map(|directory| names.get(directory))
        .collect::<Vec<_>>();
    Ok(Some(CacheDigest::blake3(&canonical_json(&names)?).hash))
}

/// Reject a compilation during which those names changed.
fn verify_msvc_include_names(context: &CcActionContext) -> Result<()> {
    if !context.compiler.family.is_msvc() {
        return Ok(());
    }
    let after = msvc_include_names(&context.environment, &context.working_dir)?;
    let before = context
        .environment
        .get(INCLUDE_NAMES_KEY)
        .cloned()
        .flatten();
    if after != before {
        return Err(CcBypassReason::SearchPathModifiedDuringCompilation("INCLUDE".into()).into());
    }
    Ok(())
}

/// Directories whose contents could change which file a future include
/// resolves to.
///
/// Every search directory named on the command line or by a search-path
/// variable such as `CPATH` qualifies, and so does the directory each
/// discovered header actually came from -- a quoted include searches the
/// includer's own directory, which never appears in argv. System roots are
/// left out: enumerating an SDK per compile costs more than the residual
/// risk, and anything actually read from one is digested anyway.
fn manifest_directories(
    invocation: &CcInvocation,
    context: &CcActionContext,
    files: &BTreeSet<PathBuf>,
) -> BTreeSet<PathBuf> {
    invocation
        .include_dirs()
        .iter()
        .map(|directory| absolute(directory, &context.working_dir))
        .chain(environment_search_directories(
            &context.environment,
            &context.working_dir,
        ))
        .chain(
            files
                .iter()
                .filter_map(|file| file.parent().map(Path::to_path_buf)),
        )
        .filter(|directory| !is_system_include_path(directory))
        .collect()
}

fn absolute(path: &Path, working_dir: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        working_dir.join(path)
    }
}

/// Roots the key replaces with placeholders.
///
/// Deliberately the same roots the rustc shim maps, and read from the same
/// session variables, so both adapters agree on which paths belong to a
/// checkout rather than to the machine.
fn path_mappings(working_dir: &Path) -> Vec<PathMapping> {
    let mut mappings = Vec::new();
    let mut add = |root: Option<PathBuf>, placeholder: &str| {
        if let Some(root) = root.filter(|root| root.is_absolute())
            && !mappings
                .iter()
                .any(|existing: &PathMapping| existing.root == root)
        {
            mappings.push(PathMapping::new(root, placeholder));
        }
    };
    add(session_path(session::TARGET_DIR_ENV), "target");
    add(session_path(session::WORKSPACE_ROOT_ENV), "workspace");
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".cargo")));
    add(
        cargo_home.as_ref().map(|home| home.join("registry")),
        "cargo_registry",
    );
    add(cargo_home, "cargo_home");
    add(
        std::env::var_os("RUSTUP_HOME")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|home| home.join(".rustup"))),
        "rustup_home",
    );
    add(dirs::home_dir(), "home");
    add(std::env::var_os("VCINSTALLDIR").map(PathBuf::from), "msvc");
    add(
        std::env::var_os("WindowsSdkDir").map(PathBuf::from),
        "windows_sdk",
    );
    add(
        std::env::var_os("UniversalCRTSdkDir").map(PathBuf::from),
        "ucrt_sdk",
    );
    // A build script of a path dependency outside the workspace compiles
    // sources from its own package, which none of the roots above but home
    // can name -- and home only when the checkout happens to be below it.
    if let Some(root) = session_path("CARGO_MANIFEST_DIR").filter(|root| {
        root.is_absolute()
            && !mappings
                .iter()
                .any(|existing| existing.placeholder != "home" && root.starts_with(&existing.root))
    }) {
        mappings.push(PathMapping::new(root, "package"));
    }
    let _ = working_dir;
    mappings
}

fn is_system_include_path(path: &Path) -> bool {
    is_system_path(path)
        || ["VCINSTALLDIR", "WindowsSdkDir", "UniversalCRTSdkDir"]
            .iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from)
            .any(|root| path.starts_with(root))
}

fn rustc_path_mappings(mappings: &[PathMapping]) -> Vec<mbx_cache_rustc::PathMapping> {
    mappings
        .iter()
        .map(|mapping| mbx_cache_rustc::PathMapping::new(&mapping.root, &mapping.placeholder))
        .collect()
}

fn session_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Fingerprint the driver, and for gcc the assembler it hands objects to.
///
/// The probe output is memoized through the agent, because a build script may
/// compile hundreds of translation units and each one would otherwise re-run
/// the compiler just to ask its version.
fn compiler_identity(
    compiler: &OsStr,
    language: CcLanguage,
    arguments: &[OsString],
) -> Result<CcCompilerIdentity> {
    let _phase = crate::phase_timing::phase("key");
    let executable = resolve_executable(compiler)?;
    let is_cl = executable
        .file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cl"));
    let mut probe = if is_cl {
        probe_msvc(&executable)?
    } else {
        probe_driver(&executable, &[], &executable)?
    };
    let family = CcCompilerFamily::classify(&probe)?;
    let target = if family.is_msvc() {
        std::env::var("VSCMD_ARG_TGT_ARCH").unwrap_or_default()
    } else {
        probe
            .lines()
            .find_map(|line| line.strip_prefix("Target: "))
            .unwrap_or_default()
            .to_string()
    };
    let assembler = if family.uses_external_assembler() {
        assembler_identity(&executable)
    } else {
        String::new()
    };
    if matches!(
        family,
        CcCompilerFamily::Clang | CcCompilerFamily::AppleClang
    ) {
        // Parsed, so that the value of another option is not taken for one.
        let invocation = CcInvocation::parse_for(arguments, family)?;
        if let Some(configuration) =
            clang_configuration(&executable, invocation.target_options(), &probe)?
        {
            probe.push_str(&format!(
                "\nmbx configuration digest: {}",
                configuration.digest
            ));
            // Here rather than among the inputs, which would need a mapped
            // root, and a configuration file can name directories under none.
            match configuration_include_names(&configuration.include_dirs) {
                Ok(None) => {}
                Ok(Some(names)) => {
                    probe.push_str(&format!("\nmbx configuration include names: {names}"));
                }
                // Only publishing is refused, by `verify_compiler_unchanged`.
                // An error here would also run the compiler without a permit.
                Err(error) => {
                    probe.push_str(&format!("\n{UNKNOWN_INCLUDE_NAMES}{error}"));
                }
            }
        }
    }
    let _ = language;
    Ok(CcCompilerIdentity {
        family,
        version_text: probe,
        target,
        assembler,
    })
}

/// Starts the line of a compiler's identity that says why the headers in the
/// directories its configuration files name are not known.
const UNKNOWN_INCLUDE_NAMES: &str = "mbx configuration include names unknown: ";

/// Why nothing this compiler makes can be published, when that is so.
fn unknown_include_names(compiler: &CcCompilerIdentity) -> Option<&str> {
    compiler
        .version_text
        .lines()
        .find_map(|line| line.strip_prefix(UNKNOWN_INCLUDE_NAMES))
}

/// [`include_names`] for the directories Clang configuration files name.
fn configuration_include_names(directories: &[PathBuf]) -> Result<Option<String>> {
    // Which sysroot Clang puts there depends on several options and variables.
    if let Some(directory) = directories
        .iter()
        .find(|directory| directory.as_os_str().as_encoded_bytes().starts_with(b"="))
    {
        bail!("{} is relative to the sysroot", directory.display());
    }
    let working_dir = std::env::current_dir()?;
    include_names(
        directories
            .iter()
            .map(|directory| absolute(directory, &working_dir))
            .collect(),
    )
}

/// Digest the configuration files Clang reads for this command line, or
/// nothing when it reads none.
///
/// Clang adds the options in them to every compilation, and `clang -v` prints
/// only their paths. The target selects the files, as in
/// `aarch64-linux-gnu-clang.cfg`, so a command line that names one is asked
/// about separately.
///
/// The report is remembered for as long as the directories Clang looks in are
/// unchanged, so a file added to one during a build is noticed.
///
/// `description` is what the driver printed about itself.
fn clang_configuration(
    executable: &Path,
    selection: &[String],
    description: &str,
) -> Result<Option<Configuration>> {
    let mut directories = configuration_directories(executable);
    // A wrapper script can choose directories by the working directory, for
    // example with a relative path. Clang itself never does, so what it reports
    // is remembered for the whole build.
    let place = if is_script(executable) {
        let directory = std::env::current_dir()?;
        CacheDigest::blake3(directory.as_os_str().as_encoded_bytes()).hash
    } else {
        String::new()
    };
    let mut reported = description.to_owned();
    // The choice can also depend on the target, so a report that names a
    // directory not watched yet is asked for again.
    for _ in 0..MAX_CONFIGURATION_PROBES {
        for directory in reported_configuration_directories(&reported) {
            if !directories.contains(&directory) {
                directories.push(directory);
            }
        }
        let state = configuration_directories_state(&directories);
        let memo = executable.join(format!(
            "mbx-configuration {state} {place} {}",
            selection.join(" ")
        ));
        reported = probe_driver(executable, selection, &memo)?;
        if reported_configuration_directories(&reported)
            .any(|directory| !directories.contains(&directory))
        {
            continue;
        }
        let files = reported
            .lines()
            .filter_map(|line| line.strip_prefix("Configuration file: "))
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        if files.is_empty() {
            return Ok(None);
        }
        return Ok(Some(read_configuration(files)?));
    }
    Err(CcBypassReason::CompilerIdentityUnavailable(
        "the compiler keeps changing where it looks for configuration files".into(),
    )
    .into())
}

/// How often to ask a driver that names further configuration directories.
/// Two settles one whose choice depends on the target and the working directory.
const MAX_CONFIGURATION_PROBES: usize = 4;

/// Whether `executable` is a script rather than a compiler itself.
fn is_script(executable: &Path) -> bool {
    use std::io::Read;

    let mut start = [0; 2];
    std::fs::File::open(executable)
        .and_then(|mut file| file.read_exact(&mut start))
        .is_ok()
        && start == *b"#!"
}

/// Directories Clang may look for configuration files in: its own, by either
/// spelling, and those distributions build it to use. It reports any others,
/// such as those a wrapper chooses with `--config-user-dir`.
fn configuration_directories(executable: &Path) -> Vec<PathBuf> {
    let resolved = std::fs::canonicalize(executable).ok();
    [Some(executable), resolved.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(Path::parent)
        .map(Path::to_path_buf)
        .chain(
            [
                "/etc/clang",
                "/opt/homebrew/etc/clang",
                "/usr/local/etc/clang",
            ]
            .map(PathBuf::from),
        )
        .chain(std::env::home_dir().map(|home| home.join(".config/clang")))
        .collect()
}

/// The directories Clang says it looks for configuration files in.
fn reported_configuration_directories(report: &str) -> impl Iterator<Item = PathBuf> + '_ {
    report.lines().filter_map(|line| {
        line.strip_prefix("User configuration file directory: ")
            .or_else(|| line.strip_prefix("System configuration file directory: "))
            .map(PathBuf::from)
    })
}

/// A digest that changes when a file is added to one of `directories`, or
/// removed from it.
fn configuration_directories_state(directories: &[PathBuf]) -> String {
    let modified = directories
        .iter()
        .map(|directory| {
            std::fs::metadata(directory)
                .and_then(|state| state.modified())
                .ok()
        })
        .collect::<Vec<_>>();
    CacheDigest::blake3(format!("{modified:?}").as_bytes()).hash
}

/// Reject a compilation during which its compiler, or a configuration file the
/// compiler reads, changed, or whose configured include directories are unknown.
fn verify_compiler_unchanged(
    compiler: &OsStr,
    language: CcLanguage,
    arguments: &[OsString],
    before: &CcCompilerIdentity,
) -> Result<()> {
    if let Some(reason) = unknown_include_names(before) {
        return Err(CcBypassReason::CompilerIdentityUnavailable(format!(
            "include directory in a configuration file: {reason}"
        ))
        .into());
    }
    if compiler_identity(compiler, language, arguments)? != *before {
        bail!("the compiler or its configuration changed during the compilation");
    }
    Ok(())
}

/// The options in a Clang configuration file, split as Clang splits them on
/// every platform: a line whose first character is `#` is a comment, quotes
/// may open anywhere in an option, a backslash takes the next character
/// literally, and one at the end of a line continues it.
fn configuration_options(contents: &str) -> Vec<String> {
    let contents = contents.replace("\r\n", "\n");
    let mut options = Vec::new();
    let mut option: Option<String> = None;
    let mut quote = None;
    let mut line_start = true;
    let mut characters = contents.chars();
    while let Some(character) = characters.next() {
        match character {
            '#' if line_start => {
                characters.by_ref().find(|character| *character == '\n');
                continue;
            }
            '\\' => match characters.next() {
                Some('\n') => {}
                escaped => option.get_or_insert_default().push(escaped.unwrap_or('\\')),
            },
            '\n' => {
                options.extend(option.take());
                quote = None;
                line_start = true;
                continue;
            }
            _ if quote == Some(character) => quote = None,
            _ if quote.is_some() => option.get_or_insert_default().push(character),
            '"' | '\'' => {
                quote = Some(character);
                option.get_or_insert_default();
            }
            _ if character.is_ascii_whitespace() => {
                options.extend(option.take());
                continue;
            }
            _ => option.get_or_insert_default().push(character),
        }
        line_start = false;
    }
    options.extend(option);
    options
}

/// What the configuration files Clang reads amount to.
#[derive(Debug)]
struct Configuration {
    /// Digest of the files and the files they include.
    digest: String,
    /// Directories they have Clang search for headers.
    include_dirs: Vec<PathBuf>,
}

/// Read configuration files and the files they include with `@file`.
fn read_configuration(files: Vec<PathBuf>) -> Result<Configuration> {
    let mut digests = Vec::new();
    let mut include_dirs = Vec::new();
    for file in files {
        // Clang parses the options of each file it finds apart from the others,
        // together with those of the files it includes.
        let mut options = Vec::new();
        expand_configuration(&file, &mut Vec::new(), &mut digests, &mut options)?;
        CcInvocation::check_configuration(&options)?;
        include_dirs.extend(CcInvocation::configuration_include_dirs(&options));
    }
    Ok(Configuration {
        digest: CacheDigest::blake3(&canonical_json(&digests)?).hash,
        include_dirs,
    })
}

/// More options than any real configuration holds, which files that include
/// each other over and over would exceed.
const MAX_CONFIGURATION_OPTIONS: usize = 64 * 1024;

/// Append the options in `file` to `options`, with those of an included file in
/// the place of the option that names it, as Clang does before it parses any.
/// `including` holds the files this one is included from.
fn expand_configuration(
    file: &Path,
    including: &mut Vec<PathBuf>,
    digests: &mut Vec<CacheDigest>,
    options: &mut Vec<String>,
) -> Result<()> {
    // Clang refuses a file that includes itself.
    if including.iter().any(|ancestor| ancestor == file) {
        return Ok(());
    }
    let unavailable = |problem: &str| {
        CcBypassReason::CompilerIdentityUnavailable(format!(
            "could not read the Clang configuration file {}: {problem}",
            file.display()
        ))
    };
    let contents = std::fs::read(file).map_err(|error| unavailable(&error.to_string()))?;
    digests.push(CacheDigest::blake3(&contents));
    if digests.len() > MAX_CONFIGURATION_OPTIONS {
        return Err(unavailable("too many included files").into());
    }
    let directory = file.parent().unwrap_or(Path::new(""));
    including.push(file.to_path_buf());
    for option in configuration_options(&String::from_utf8_lossy(&contents)) {
        // Which stands for the directory of the file that names it.
        let option = option.replace("<CFGDIR>", &directory.to_string_lossy());
        // Relative to the file that names it.
        if let Some(name) = option.strip_prefix('@') {
            let included = directory.join(name);
            expand_configuration(&included, including, digests, options)?;
        } else {
            options.push(option);
        }
        if options.len() > MAX_CONFIGURATION_OPTIONS {
            return Err(unavailable("too many options").into());
        }
    }
    including.pop();
    Ok(())
}

/// Ask `cl.exe` for its `_MSC_VER`, `_MSC_FULL_VER` and `_MSC_BUILD` by
/// preprocessing a tiny source.
///
/// The banner text is localized and reworded between releases, so it is not an
/// identity. The macros are, and `/EP` prints them without compiling anything.
fn probe_msvc(executable: &Path) -> Result<String> {
    let environment = BTreeMap::new();
    let key = probe_key(executable, executable);
    if let Ok(responses) = session::request_agent(&[AgentRequest::FindExecutableIdentity {
        executable: key.clone(),
        environment: environment.clone(),
    }]) && let Some(AgentResponse::ExecutableIdentity { stdout: Some(text) }) =
        responses.into_iter().next()
    {
        return Ok(String::from_utf8_lossy(&text).into_owned());
    }
    let text = run_msvc_probe(executable)?;
    let _ = session::request_agent(&[AgentRequest::StoreExecutableIdentity {
        executable: key,
        environment,
        stdout: text.clone().into_bytes(),
        pins: Vec::new(),
    }]);
    Ok(text)
}

/// Run the preprocessing probe itself, without consulting the agent's memo.
fn run_msvc_probe(executable: &Path) -> Result<String> {
    let unavailable = |reason: String| CcBypassReason::CompilerIdentityUnavailable(reason);
    let scratch = crate::util::private_temp_dir("mbx-cc-probe-")
        .map_err(|error| unavailable(error.to_string()))?;
    let source = scratch.path().join("identity.c");
    std::fs::write(&source, mbx_cache_cc::MSVC_IDENTITY_SOURCE)
        .map_err(|error| unavailable(error.to_string()))?;
    let output = Command::new(executable)
        .args(["/nologo", "/EP"])
        .arg(&source)
        .output()
        .map_err(|error| unavailable(error.to_string()))?;
    if !output.status.success() {
        return Err(unavailable(format!(
            "{} exited with {} while reporting its identity",
            executable.display(),
            output.status
        ))
        .into());
    }
    let text =
        mbx_cache_cc::msvc_identity(&String::from_utf8_lossy(&output.stdout)).ok_or_else(|| {
            unavailable(format!(
                "{} did not report an MSVC compiler identity",
                executable.display()
            ))
        })?;
    Ok(text)
}

/// The assembler path a driver named, if it named one at all.
///
/// `-print-prog-name` echoes the bare name back when the driver cannot resolve
/// the tool, which is not a path and means the driver would search `PATH` for
/// it -- so the caller does the same.
fn named_assembler(printed: &str) -> Option<PathBuf> {
    let trimmed = printed.trim();
    Path::new(trimmed)
        .is_absolute()
        .then(|| PathBuf::from(trimmed))
}

/// The assembler gcc will hand objects to.
///
/// Its version changes object bytes without changing anything `gcc -v` prints,
/// so it belongs in the identity.
///
/// The driver is asked which assembler it will run rather than the first `as`
/// on `PATH`: gcc resolves the tool through its own exec prefix and whatever it
/// was configured with, so a toolchain shipping its own binutils runs one
/// assembler while `PATH` names another. Keying the wrong one would let two
/// toolchains share an entry whose object bytes they do not agree on.
///
/// An assembler that cannot be resolved yields a marker rather than a bypass:
/// the compile still happens, and the key is simply less specific than it could
/// have been -- which every machine in that state shares.
fn assembler_identity(compiler: &Path) -> String {
    // A driver that cannot resolve the tool echoes the bare name back, and then
    // searching PATH is exactly what it does itself.
    let named = probe_executable(compiler, &["-print-prog-name=as"], &compiler.join("as"))
        .unwrap_or_default();
    let assembler = match named_assembler(&named) {
        Some(assembler) => assembler,
        None => match resolve_executable(OsStr::new("as")) {
            Ok(found) => found,
            Err(_) => return "unresolved".into(),
        },
    };
    let version = probe_executable(&assembler, &["--version"], &assembler)
        .ok()
        .and_then(|probe| probe.lines().next().map(ToOwned::to_owned))
        .unwrap_or_default();
    format!("{}; {version}", assembler.display())
}

/// The key a probe's answer is remembered under: `memo`, and the state of the
/// executable, so one replaced during a build is asked again.
fn probe_key(executable: &Path, memo: &Path) -> PathBuf {
    match PinnedFile::describe(executable) {
        Some(file) => {
            let state = CacheDigest::blake3(format!("{:?}", file.state).as_bytes());
            memo.join(format!("mbx-state {}", state.hash))
        }
        None => memo.to_path_buf(),
    }
}

/// Run a probe once per session, memoized by the agent.
///
/// `memo` is the key the answer is stored under. The agent keys an executable
/// identity by path alone, so two probes of the same binary would otherwise
/// return each other's output; a caller asking a compiler something other than
/// its version passes a key that cannot collide with a real path.
fn probe_executable(executable: &Path, arguments: &[&str], memo: &Path) -> Result<String> {
    remembered_probe(executable, memo, || run_probe(executable, arguments))
}

/// Ask a C driver to describe itself under the options in `selection`,
/// memoized like [`probe_executable`].
///
/// A linker option in a Clang configuration file gives `clang -v` something to
/// link, and that link replaces or removes `a.out` in the working directory.
/// `-###` prints the same description and runs nothing, so it goes first, and
/// `-v` is skipped if it would run a command. Otherwise the text is that of
/// `-v`, because it is part of every key and not every driver knows `-###`.
fn probe_driver(executable: &Path, selection: &[String], memo: &Path) -> Result<String> {
    let run = |last: &[&'static str]| {
        let mut arguments = selection.iter().map(String::as_str).collect::<Vec<_>>();
        arguments.extend(last);
        run_probe(executable, &arguments)
    };
    remembered_probe(executable, memo, || {
        match run(&["-###", "-v"])
            .ok()
            .and_then(|report| configured_description(&report))
        {
            Some(description) => Ok(description),
            None => run(&["-v"]),
        }
    })
}

/// The description in a Clang dry run, without the commands it would run, or
/// nothing unless a configuration file gives it commands to run.
///
/// The commands are left out because they can name temporary files, and the
/// options in the configuration file are digested from the file itself.
fn configured_description(report: &str) -> Option<String> {
    let is_command = |line: &str| line.starts_with(" \"");
    let configured = report
        .lines()
        .any(|line| line.starts_with("Configuration file: "));
    (configured && report.lines().any(is_command)).then(|| {
        report
            .lines()
            .filter(|line| !is_command(line))
            .map(|line| format!("{line}\n"))
            .collect()
    })
}

/// The answer remembered under `memo`, or that of `probe`, which is then
/// remembered.
fn remembered_probe(
    executable: &Path,
    memo: &Path,
    probe: impl FnOnce() -> Result<String>,
) -> Result<String> {
    let key = probe_key(executable, memo);
    // No environment variable changes what a C driver prints for these, so the
    // memo needs nothing beyond the key.
    let environment = BTreeMap::new();
    let responses = session::request_agent(&[AgentRequest::FindExecutableIdentity {
        executable: key.clone(),
        environment: environment.clone(),
    }]);
    if let Ok(responses) = responses
        && let Some(AgentResponse::ExecutableIdentity { stdout: Some(text) }) =
            responses.into_iter().next()
    {
        return Ok(String::from_utf8_lossy(&text).into_owned());
    }
    let text = probe()?;
    let _ = session::request_agent(&[AgentRequest::StoreExecutableIdentity {
        executable: key,
        environment,
        stdout: text.clone().into_bytes(),
        pins: Vec::new(),
    }]);
    Ok(text)
}

/// What `executable` prints for `arguments`.
fn run_probe(executable: &Path, arguments: &[&str]) -> Result<String> {
    let output = Command::new(executable)
        .args(arguments)
        .output()
        .map_err(|error| CcBypassReason::CompilerIdentityUnavailable(error.to_string()))?;
    if !output.status.success() {
        return Err(CcBypassReason::CompilerIdentityUnavailable(format!(
            "{} exited with {}",
            executable.display(),
            output.status
        ))
        .into());
    }
    // Drivers print their banner on stderr; clang and gcc both do.
    let mut text = String::from_utf8_lossy(&output.stderr).into_owned();
    if text.trim().is_empty() {
        text = String::from_utf8_lossy(&output.stdout).into_owned();
    }
    Ok(text)
}

/// Separate extended predictions from legacy manifests and flight identities.
fn prediction_invocation(invocation: &CacheDigest) -> CacheDigest {
    versioned_invocation(PREDICTION_ADAPTER, invocation)
}

/// The identity predictions and flights of one payload version are filed
/// under, so a release never reads a payload it cannot parse.
fn versioned_invocation(adapter: &str, invocation: &CacheDigest) -> CacheDigest {
    CacheDigest::blake3(format!("{adapter}\0{}", invocation.hash).as_bytes())
}

/// This release's prediction for a compile, or failing that the one an earlier
/// release recorded. Both are asked for at once, so a build with nothing
/// recorded pays for one exchange with the agent, as it did before.
fn find_prediction(
    invocation: &CacheDigest,
    earlier: &CacheDigest,
) -> Result<Option<CcInputPrediction>> {
    find_prediction_with(
        session::request_agent,
        std::env::var(session::BUILD_ENV).ok(),
        invocation,
        earlier,
    )
}

/// [`find_prediction`], asking through `request`.
fn find_prediction_with(
    request: impl Fn(&[AgentRequest]) -> Result<Vec<AgentResponse>>,
    build: Option<String>,
    invocation: &CacheDigest,
    earlier: &CacheDigest,
) -> Result<Option<CcInputPrediction>> {
    let recorded = prediction_lookups(build, invocation, earlier);
    let requests = recorded
        .clone()
        .map(|(task, invocation, _)| AgentRequest::FindActionPrediction { task, invocation });
    let responses = match request(&requests) {
        Ok(responses) => responses,
        // Outside a build the earlier record is in a task of its own, and a
        // task that cannot be loaded fails the exchange. The earlier record
        // is a convenience, so ask again as releases before this one did, for
        // this release's record alone.
        Err(_) => request(&requests[..1])?,
    };
    for (response, (_, _, adapter)) in responses.into_iter().zip(recorded) {
        let AgentResponse::ActionPrediction {
            prediction: Some(prediction),
        } = response
        else {
            continue;
        };
        if prediction.adapter != adapter {
            continue;
        }
        return Ok(Some(serde_json::from_str(&prediction.payload)?));
    }
    Ok(None)
}

fn record_prediction(
    task: &str,
    invocation: &CacheDigest,
    action: &CacheDigest,
    prediction: &CcInputPrediction,
    flight: Option<&crate::scheduler::Flight>,
    remote_claim: Option<&str>,
) {
    let _phase = crate::phase_timing::phase("predict");
    let Ok(payload) = serde_json::to_string(prediction) else {
        return;
    };
    // Anyone waiting on this flight -- and any later build of the same
    // invocation -- restores through this instead of compiling.
    if let Some(flight) = flight {
        flight.leave(&payload);
    }
    let wire_prediction = ActionPrediction {
        invocation: invocation.clone(),
        action: action.clone(),
        adapter: PREDICTION_ADAPTER.into(),
        payload,
    };
    // Best-effort like the rest of publication, but not silent in a debug
    // build: a prediction that is never recorded is a compilation that is
    // never looked up again, with nothing in the summary to say why.
    let recorded = session::request_agent(&[AgentRequest::RecordActionPrediction {
        task: task.to_string(),
        prediction: wire_prediction.clone(),
    }]);
    #[cfg(debug_assertions)]
    match recorded.map(|responses| responses.into_iter().next()) {
        Ok(Some(AgentResponse::ActionPredictionRecorded)) => {}
        Ok(other) => session::report_shim_warning(&format!(
            "cc prediction was not recorded: unexpected agent response {other:?}"
        )),
        Err(error) => {
            session::report_shim_warning(&format!("cc prediction was not recorded: {error:#}"))
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = recorded;
    if let Some(claim) = remote_claim {
        let _ = session::request_agent(&[AgentRequest::CompleteActionPromise {
            claim: claim.to_string(),
            prediction: wire_prediction,
        }]);
    }
}

/// Task identity for a compilation's predictions.
///
/// Inside a build this is the session's own run, the same manifest the rustc
/// shim records into: it is the one the session loads before the build and
/// commits after it, so a prediction written by one checkout is there to be
/// found by the next. A shim running outside a session falls back to sharding
/// by the invocation fingerprint, which keeps each manifest bounded.
fn prediction_task(invocation: &CacheDigest) -> String {
    task_in(std::env::var(session::BUILD_ENV).ok(), invocation)
}

/// The task of the build with this identity, or of a shim outside any build.
fn task_in(build: Option<String>, invocation: &CacheDigest) -> String {
    build.unwrap_or_else(|| standalone_prediction_task(invocation))
}

/// Where this release's record of one compile is filed, then where an earlier
/// release filed its own: the task, the identity within it, and the adapter
/// that wrote it.
///
/// Inside a build both are in the build's task. Outside one a task is a shard
/// of the identity, so the earlier record is in the shard of the earlier
/// identity, which is rarely the shard of this release's.
fn prediction_lookups(
    build: Option<String>,
    invocation: &CacheDigest,
    earlier: &CacheDigest,
) -> [(String, CacheDigest, &'static str); 2] {
    [
        (invocation, PREDICTION_ADAPTER),
        (earlier, EARLIER_PREDICTION_ADAPTER),
    ]
    .map(|(invocation, adapter)| {
        (
            task_in(build.clone(), invocation),
            invocation.clone(),
            adapter,
        )
    })
}

/// Shard predictions by invocation fingerprint, which is what a shim outside a
/// session has to fall back to. A single manifest would eventually reach the
/// protocol's prediction limit.
fn standalone_prediction_task(invocation: &CacheDigest) -> String {
    let shard = invocation.hash.get(..2).unwrap_or(&invocation.hash);
    CacheDigest::blake3(format!("cc-standalone-predictions-v1\0{shard}").as_bytes()).hash
}

fn restore_result(
    action: &CcAction,
    invocation: &CcInvocation,
    discovered: &CcDiscoveredInputs,
    restore_outputs: bool,
    search_paths: bool,
    mappings: &[PathMapping],
    working_dir: &Path,
) -> Result<Option<CachedCompilation>> {
    let _phase = crate::phase_timing::phase("restore");
    let text_mappings = rustc_path_mappings(mappings);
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
        bail!("cached cc action result has an invalid identity");
    }
    let metadata_digest = result
        .metadata
        .ok_or_else(|| jdx_err::err!("cached cc action result has no metadata"))?;
    let output_root_digest = result
        .output_root
        .ok_or_else(|| jdx_err::err!("cached cc action result has no output root"))?;
    let roots = find_blobs(&[
        action.digest.clone(),
        metadata_digest.clone(),
        output_root_digest.clone(),
    ])?;
    let cached_action = read_verified_blob(&roots[0], &action.digest, "action descriptor")?;
    if cached_action != action.bytes {
        bail!("cached cc action descriptor does not match the invocation");
    }
    let metadata: CcMetadata = read_canonical_blob(&roots[1], &metadata_digest, "cc metadata")?;
    if !metadata.validate() {
        bail!("cached cc metadata is unsupported");
    }
    let directory: CacheDirectory =
        read_canonical_blob(&roots[2], &output_root_digest, "output directory")?;
    let node = validated_object(directory, invocation)?;
    let destination = invocation.output_in(working_dir);

    let blobs = find_blobs(&[
        metadata.stdout.clone(),
        metadata.stderr.clone(),
        node.digest.clone(),
    ])?;
    // A compiler diagnostic names the file it is about, so a warning stored by
    // one checkout would otherwise be replayed in another pointing at paths
    // that belong to the checkout that published it.
    let stdout = denormalize_output_text(
        &read_verified_blob(&blobs[0], &metadata.stdout, "stdout")?,
        &text_mappings,
    );
    let stderr = denormalize_output_text(
        &read_verified_blob(&blobs[1], &metadata.stderr, "stderr")?,
        &text_mappings,
    );

    let materialization_started = Instant::now();
    let parent = destination
        .parent()
        .ok_or_else(|| jdx_err::err!("cc output has no parent directory"))?;
    std::fs::create_dir_all(parent)?;
    let staging = tempfile::tempdir_in(parent)?;
    let mut restore = RestoreStats {
        output_files: 1,
        output_bytes: node.digest.size,
        ..RestoreStats::default()
    };
    // An object already holding these bytes is kept, not rewritten: the
    // rewrite would only refresh its modification time, which is what keeps
    // downstream freshness checks re-dirtying whatever reads it.
    let mut staged_files = Vec::new();
    if restore_outputs
        && crate::rustc::output_already_in_place(&node, &destination, session::file_digest_cache())
    {
        restore.reused_output_files = 1;
        restore.reused_output_bytes = node.digest.size;
    } else {
        let (temporary, materialization) =
            stage_verified_cached_output(staging.path(), 0, &blobs[2], &node, true)?;
        match materialization {
            Materialization::Reflink => {
                restore.reflinked_output_files = 1;
                restore.reflinked_output_bytes = node.digest.size;
            }
            Materialization::Hardlink => {
                restore.hardlinked_output_files = 1;
                restore.hardlinked_output_bytes = node.digest.size;
            }
            Materialization::Copy => {
                restore.copied_output_files = 1;
                restore.copied_output_bytes = node.digest.size;
            }
        }
        staged_files.push((temporary, destination.clone()));
    }
    // Before anything replaces the caller's object.
    let object = staged_files
        .first()
        .map_or(destination.as_path(), |(staged, _)| staged);
    if search_paths && !earlier_object_is_usable(object) {
        return Ok(None);
    }
    let staged = StagedOutputs {
        directory: staging,
        files: staged_files,
    };

    // Re-check the inputs after staging: a header rewritten while the lookup
    // was in flight must not be answered from the key it no longer matches.
    discovered.verify()?;
    if restore_outputs {
        persist_outputs(staged)?;
        // The restored object is what a later native link hashes as an input,
        // so its digest enters the content ledger the moment its identity is
        // fixed by the rename.
        if let Ok(metadata) = std::fs::metadata(&destination)
            && metadata.len() == node.digest.size
            && let Ok(Some(file)) = FileIdentity::for_digest_cache(&destination, &metadata)
        {
            session::record_file_digests(
                FileDigestScope::Content,
                vec![RecordedFileDigest {
                    file,
                    digest: node.digest.clone(),
                }],
            );
        }
    }
    restore.duration_ns = duration_ns(materialization_started.elapsed());
    Ok(Some(CachedCompilation {
        action: action.digest.clone(),
        stdout,
        stderr,
        outputs: vec![CachedOutput {
            path: destination,
            digest: node.digest,
            executable: node.executable,
            mode: node.mode,
        }],
        restore,
    }))
}

/// Confirm the cached directory holds exactly the one object this compile
/// produces.
fn validated_object(directory: CacheDirectory, invocation: &CcInvocation) -> Result<CacheFileNode> {
    if directory.version != 1 || !directory.directories.is_empty() || !directory.symlinks.is_empty()
    {
        bail!("cached cc output directory has unsupported entries");
    }
    let name = invocation
        .output()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| jdx_err::err!("cc output name is not UTF-8"))?;
    let [node] = <[CacheFileNode; 1]>::try_from(directory.files)
        .map_err(|_| jdx_err::err!("cached cc output set does not match the invocation"))?;
    if node.name != name {
        bail!("cached cc output is unexpected: {}", node.name);
    }
    validate_file_mode(&node, false)?;
    Ok(node)
}

fn publish_result(
    action: &CcAction,
    object: &Path,
    output: &Output,
    mappings: &[PathMapping],
) -> Result<()> {
    let _phase = crate::phase_timing::phase("store");
    let text_mappings = rustc_path_mappings(mappings);
    let metadata = std::fs::metadata(object)
        .wrap_err_with(|| format!("failed to inspect cc output {}", object.display()))?;
    if !metadata.is_file() {
        bail!("cc output is not a regular file: {}", object.display());
    }
    let staging = staging_directory()?;
    let mut blobs = vec![staged_bytes(staging.path(), "action.json", &action.bytes)?];
    let stdout = staged_bytes(
        staging.path(),
        "stdout",
        &normalize_output_text(&output.stdout, &text_mappings),
    )?;
    let stderr = staged_bytes(
        staging.path(),
        "stderr",
        &normalize_output_text(&output.stderr, &text_mappings),
    )?;
    blobs.extend([stdout.clone(), stderr.clone()]);

    let digest = CacheDigest::blake3_file(object)?;
    blobs.push((digest.clone(), object.to_path_buf()));
    // A freshly compiled object is a future native-link input; the hash just
    // taken is the read a ledger entry stands in for.
    if metadata.len() == digest.size
        && let Ok(Some(file)) = FileIdentity::for_digest_cache(object, &metadata)
    {
        session::record_file_digests(
            FileDigestScope::Content,
            vec![RecordedFileDigest {
                file,
                digest: digest.clone(),
            }],
        );
    }
    let files = vec![CacheFileNode {
        digest,
        // An object file is never executable, which is what makes the mode
        // model here trivial compared with the rustc adapter's.
        executable: false,
        mode: file_mode(&metadata),
        name: object
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| jdx_err::err!("cc output name is not UTF-8"))?
            .to_string(),
    }];

    let metadata_bytes = canonical_json(&CcMetadata {
        version: 1,
        kind: ADAPTER.into(),
        stdout: stdout.0,
        stderr: stderr.0,
    })?;
    let metadata = staged_bytes(staging.path(), "metadata.json", &metadata_bytes)?;
    blobs.push(metadata.clone());
    let directory_bytes = canonical_json(&CacheDirectory {
        directories: Vec::new(),
        files,
        symlinks: Vec::new(),
        version: 1,
    })?;
    let directory = staged_bytes(staging.path(), "directory.json", &directory_bytes)?;
    blobs.push(directory.clone());

    let mut requests = Vec::new();
    let mut published = BTreeSet::new();
    for (digest, source) in blobs {
        if published.insert(digest.clone()) {
            // Copied, never linked: these land in a build script's
            // `OUT_DIR`, which the script and the archiver it runs next may
            // write again in place.
            requests.push(AgentRequest::StoreBlob {
                digest,
                source,
                link: false,
            });
        }
    }
    requests.push(AgentRequest::StoreActionResult {
        result: RemoteActionResult {
            action: action.digest.clone(),
            metadata: Some(metadata.0),
            output_root: Some(directory.0),
            version: 1,
        },
    });
    for response in session::request_agent(&requests)? {
        match response {
            AgentResponse::Stored { .. } | AgentResponse::ActionStored { .. } => {}
            AgentResponse::Error { message } => bail!(message),
            _ => bail!("cache agent returned an unexpected publish response"),
        }
    }
    Ok(())
}

fn staged_bytes(directory: &Path, name: &str, bytes: &[u8]) -> Result<(CacheDigest, PathBuf)> {
    let path = directory.join(name);
    std::fs::write(&path, bytes)?;
    Ok((CacheDigest::blake3(bytes), path))
}

/// Why a shadow compilation disagreed with the cached result, if it did.
///
/// Said in words rather than as a bare `false`, the way the rustc adapter
/// says it. A qualification run reports a count, and a count with no reason
/// attached is not something anybody can act on: every divergence looks
/// alike in the log, so a systematic one and a real modeling bug read the
/// same.
fn verification_divergence(cached: &CachedCompilation, output: &Output) -> Option<String> {
    if !output.status.success() {
        return Some("the shadow compilation failed".into());
    }
    if let Some(difference) =
        crate::materialize::stream_divergence("standard output", &cached.stdout, &output.stdout)
            .or_else(|| {
                crate::materialize::stream_divergence(
                    "standard error",
                    &cached.stderr,
                    &output.stderr,
                )
            })
    {
        return Some(difference);
    }
    output_divergence(cached)
}

/// A stderr-only publication conflict may retain the validated first result.
/// Verification still compares both streams and reports every byte difference.
fn publication_outputs_match(cached: &CachedCompilation, output: &Output) -> bool {
    output.status.success() && cached.stdout == output.stdout && output_divergence(cached).is_none()
}

fn output_divergence(cached: &CachedCompilation) -> Option<String> {
    for expected in &cached.outputs {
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

/// Name this compilation goes by in build statistics.
///
/// Prefixed so a C source cannot be mistaken for a crate in the same table.
fn compilation_name(invocation: &CcInvocation) -> String {
    format!("{ADAPTER}:{}", invocation.source_name())
}

fn duration_ns(duration: std::time::Duration) -> u64 {
    duration.as_nanos().try_into().unwrap_or(u64::MAX)
}

#[cfg(test)]
#[path = "cc_tests.rs"]
mod tests;
