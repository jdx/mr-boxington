//! Cache adapter for Cargo's rustdoc invocations.

use crate::materialize::{
    find_blobs, read_canonical_blob, read_verified_blob, record_action_hit, resolve_executable,
};
use crate::session;
use crate::util::duration_ns;
use jdx_err::{Context as _, Result, bail};
use mbx_cache_core::{
    ActionPrediction, AgentRequest, AgentResponse, CacheDigest, CacheDirectory, CacheFileNode,
    RemoteActionResult, RustcMetadata, canonical_json,
};
use mbx_cache_rustc::{RustcDepInfo, RustcInvocation};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Instant, SystemTime};

const ARCHIVE_MAGIC: &[u8] = b"mbx-rustdoc-v1\0";
/// Marks a crate whose parts no merge has listed yet.
const PENDING_EXTENSION: &str = "pending";
const REMOVED_ENVIRONMENT: &[&str] = &[
    "CARGO_MAKEFLAGS",
    "MBX_BUILD",
    "MBX_CC_SHIM_COMPILERS",
    "MBX_LEARNED_INCREMENTAL",
    "MBX_REAL_CC",
    "MBX_REAL_CXX",
    "MBX_REAL_RUSTDOC",
    "MBX_SCHED_DIR",
    "MBX_SCHED_PRIORITY",
    "MBX_SCHED_SLOT_BYTES",
    "MBX_SCHED_SLOTS",
    "MBX_SHARE_OUT_DIR",
    "MBX_SOCKET",
    "MBX_STAGING_DIR",
    "MBX_VERIFY",
    "RUSTC_WRAPPER",
    "RUSTC_BOOTSTRAP",
    "RUSTDOC",
];
/// Variables keyed for every documentation action, along with `CARGO_PKG_*`.
///
/// Cargo derives them from the package, so they agree between machines, and a
/// procedural macro may read one with `std::env::var`, which dep-info does not
/// record. Every other variable enters a key only when rustdoc reports reading
/// it, which is what `env!`, `option_env!` and tracked procedural-macro reads
/// do. The rustc adapter chooses its variables the same way.
const KEYED_ENVIRONMENT: &[&str] = &[
    "CARGO_BIN_NAME",
    "CARGO_CRATE_NAME",
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "DOCS_RS",
];
const KEYED_ENVIRONMENT_PREFIX: &str = "CARGO_PKG_";

#[derive(Serialize)]
struct ActionDescriptor<'a> {
    adapter: &'static str,
    version: u8,
    rustdoc: &'a str,
    arguments: &'a [String],
    /// A digest of each variable's value, or null when it is unset.
    environment: BTreeMap<String, Option<String>>,
    inputs: &'a BTreeMap<String, CacheDigest>,
    /// Files rustdoc reported reading that `inputs` does not already cover,
    /// such as build-script output.
    discovered: BTreeMap<String, CacheDigest>,
}

/// What rustdoc reported reading for one invocation, which the next lookup
/// reads again. Holds names and paths only.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct Observed {
    environment: BTreeSet<String>,
    files: BTreeSet<String>,
}

/// The parts of an action known before rustdoc runs.
struct Action {
    rustdoc: String,
    arguments: Vec<String>,
    mappings: Vec<(String, String)>,
    /// The names of the set `CARGO_PKG_*` variables.
    package_variables: Vec<String>,
    file_mappings: Vec<(String, String)>,
    inputs: BTreeMap<String, CacheDigest>,
    covered: BTreeSet<PathBuf>,
    /// What rustdoc loads and never reports, from [`compiler_files`].
    compiler_files: BTreeMap<String, Option<String>>,
}

struct Invocation {
    crate_name: String,
    output: PathBuf,
    manifest: PathBuf,
    arguments: Vec<OsString>,
}

struct CachedDocs {
    archive: PathBuf,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Default)]
struct InstalledDocs {
    files: u64,
    bytes: u64,
}

pub(crate) fn document(rustdoc: &OsStr, arguments: &[OsString]) -> Result<ExitCode> {
    // Cargo moves every argument, `-o` included, into an `@file` when the
    // command line would be too long.
    let expanded = RustcInvocation::expand_arguments(arguments)?;
    let response_file = expanded != arguments;
    let invocation = Invocation::parse(&expanded)?;
    // A crate the cache cannot serve is still documented into its own parts.
    // In rustdoc's default merge mode its entries in the shared files would
    // last only until the next crate's `finalize` rewrote them from the parts.
    // So is one whose archive turns out to be bad, before any of it is installed.
    let lookup = look_up(rustdoc, &invocation).and_then(|lookup| {
        if let Some((_, cached)) = &lookup.cached {
            check_archive(&cached.archive)?;
        }
        Ok(lookup)
    });
    let lookup = match lookup {
        Ok(lookup) => Some(lookup),
        Err(error) => {
            session::record_rustdoc_bypass(&error);
            None
        }
    };
    if let Some(Lookup {
        key,
        observed,
        cached: Some((digest, cached)),
        ..
    }) = &lookup
    {
        let started = Instant::now();
        let installed = install_archive(&cached.archive, &invocation)?;
        finalize(rustdoc, &invocation)?;
        record_action_hit(
            digest,
            mbx_cache_core::RestoreStats {
                duration_ns: duration_ns(started.elapsed()),
                output_files: installed.files,
                output_bytes: installed.bytes,
                copied_output_files: installed.files,
                copied_output_bytes: installed.bytes,
                ..Default::default()
            },
            &invocation.crate_name,
        );
        record_prediction(
            key.clone(),
            digest.clone(),
            observed,
            &invocation.crate_name,
        );
        std::io::stdout().write_all(&cached.stdout)?;
        std::io::stderr().write_all(&cached.stderr)?;
        return Ok(ExitCode::SUCCESS);
    }

    let generated = crate::util::private_temp_dir("mbx-rustdoc-")?;
    // Pages that will be stored are rendered apart, so only this crate's end up
    // in the archive. The rest go straight into the output, where rustdoc finds
    // its dependencies' pages and links to them.
    let doc = if lookup.is_some() {
        generated.path().join("doc")
    } else {
        invocation.output.clone()
    };
    let parts = generated.path().join("parts");
    let dep_info = generated.path().join("rustdoc.d");
    std::fs::create_dir_all(&doc)?;
    std::fs::create_dir_all(&parts)?;
    let mut rewritten = invocation.rewritten(&doc, &parts);
    // Dep-info is only for keying what gets stored.
    if let Some(lookup) = &lookup {
        rewritten.push(emit_argument(&lookup.action.rustdoc, &dep_info)?);
    }
    let started = Instant::now();
    let started_at = SystemTime::now();
    let mut command = Command::new(rustdoc);
    if response_file {
        // The line that was too long for Cargo is too long for us as well.
        command.arg(write_response_file(generated.path(), &rewritten)?);
    } else {
        command.args(&rewritten);
    }
    prepare_command(&mut command);
    // Rendering into the output reads `crates.js`, which `finalize` rewrites.
    let lock = match lookup {
        Some(_) => None,
        None => lock_expanded_output(&expanded),
    };
    let output = command.output().wrap_err("failed to run rustdoc")?;
    // `finalize` takes this lock itself.
    drop(lock);
    let duration = duration_ns(started.elapsed());
    session::check_disk_after_compile();
    std::io::stdout().write_all(&output.stdout)?;
    std::io::stderr().write_all(&output.stderr)?;
    // Recorded before the failure check: the lookup above happened either way,
    // so a documentation build that fails is still a compilation the cache was
    // asked about and could not answer. Returning first left it out of the
    // session's accounting entirely.
    if lookup.is_some() {
        session::record_compiler_invocation("miss", Some(&invocation.crate_name), duration);
    }
    if !output.status.success() {
        return Ok(ExitCode::from(
            u8::try_from(output.status.code().unwrap_or(1)).unwrap_or(1),
        ));
    }

    let archive = generated.path().join("rustdoc.archive");
    let mut roots = vec![(parts.as_path(), "parts")];
    if lookup.is_some() {
        roots.push((doc.as_path(), "doc"));
    }
    write_archive(&archive, &roots)?;
    install_archive(&archive, &invocation)?;
    finalize(rustdoc, &invocation)?;
    let Some(Lookup {
        action,
        key: lookup_key,
        ..
    }) = lookup
    else {
        return Ok(ExitCode::SUCCESS);
    };
    let keyed = action.observe(&dep_info).and_then(|observed| {
        let bytes = action.descriptor(&observed, |name| std::env::var_os(name))?;
        // After hashing, so a write between rustdoc's read and ours is seen.
        action.verify_unchanged_since(&observed, started_at)?;
        action.verify_compiler_files(rustdoc, &invocation)?;
        Ok((observed, bytes))
    });
    let (observed, action_bytes) = match keyed {
        Ok(keyed) => keyed,
        Err(error) => {
            session::report_shim_warning(&format!(
                "documentation for {} was not stored: {error:#}",
                invocation.crate_name
            ));
            return Ok(ExitCode::SUCCESS);
        }
    };
    let digest = CacheDigest::blake3(&action_bytes);
    // Documentation that was written but not stored is still written: only a
    // store keeping its free-space reserve gets here without running rustdoc
    // a second time, because the agent has already warned about it.
    match publish(
        &digest,
        &action_bytes,
        &archive,
        &output.stdout,
        &output.stderr,
    ) {
        Ok(()) => record_prediction(lookup_key, digest, &observed, &invocation.crate_name),
        Err(error) if session::is_space_refusal(&error) => {
            session::report_unstored("documentation", &error);
        }
        Err(error) => return Err(error),
    }
    Ok(ExitCode::SUCCESS)
}

/// The names this rustdoc gives the HTML outputs it emits by default, which
/// have to be asked for once `--emit` is passed at all.
///
/// Rust 1.96 renamed them and 1.99 dropped the old names. The releases between
/// accept both, so the older names serve everything before 1.99.
fn html_emit_kinds(identity: &str) -> &'static str {
    let minor = identity
        .lines()
        .find_map(|line| line.strip_prefix("release: 1."))
        .and_then(|release| release.split('.').next()?.parse::<u32>().ok());
    if minor.is_some_and(|minor| minor < 99) {
        "toolchain-shared-resources,invocation-specific"
    } else {
        "html-static-files,html-non-static-files"
    }
}

/// Ask for the HTML outputs and for dep-info at `dep_info`. Rustdoc splits the
/// value on commas, so a temporary directory holding one cannot be named.
fn emit_argument(identity: &str, dep_info: &Path) -> Result<OsString> {
    if dep_info.as_os_str().as_encoded_bytes().contains(&b',') {
        bail!(
            "rustdoc dep-info path contains a comma: {}",
            dep_info.display()
        );
    }
    let mut emit = OsString::from(format!("--emit={},dep-info=", html_emit_kinds(identity)));
    emit.push(dep_info);
    Ok(emit)
}

fn find_prediction(invocation: &CacheDigest) -> Option<Observed> {
    let response = session::request_agent(&[AgentRequest::FindActionPrediction {
        task: crate::rustc::prediction_task(invocation),
        invocation: invocation.clone(),
    }])
    .ok()?
    .into_iter()
    .next()?;
    let AgentResponse::ActionPrediction {
        prediction: Some(prediction),
    } = response
    else {
        return None;
    };
    (prediction.adapter == "rustdoc")
        .then(|| serde_json::from_str(&prediction.payload).ok())
        .flatten()
}

/// Best-effort: losing this costs a later build a miss, never a wrong hit.
fn record_prediction(
    invocation: CacheDigest,
    action: CacheDigest,
    observed: &Observed,
    crate_name: &str,
) {
    let result = (|| {
        let responses = session::request_agent(&[AgentRequest::RecordActionPrediction {
            task: crate::rustc::prediction_task(&invocation),
            prediction: ActionPrediction {
                invocation,
                action,
                adapter: "rustdoc".into(),
                payload: serde_json::to_string(observed)?,
            },
        }])?;
        match responses.into_iter().next() {
            Some(AgentResponse::ActionPredictionRecorded) => Ok(()),
            Some(AgentResponse::Error { message }) => bail!(message),
            _ => bail!("cache agent returned an unexpected prediction response"),
        }
    })();
    if let Err(error) = result {
        session::report_shim_warning(&format!(
            "action prediction for {crate_name} was not recorded: {error:#}"
        ));
    }
}

impl Invocation {
    fn parse(arguments: &[OsString]) -> Result<Self> {
        let arguments_utf8 = arguments
            .iter()
            .map(|arg| {
                arg.to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| jdx_err::err!("rustdoc argument is not UTF-8"))
            })
            .collect::<Result<Vec<_>>>()?;
        if arguments_utf8.iter().any(|arg| {
            arg == "--test"
                || arg == "--check"
                || arg.starts_with("--merge")
                || arg.starts_with("--parts-out-dir")
                || arg.starts_with("--include-parts-dir")
                || arg.starts_with("--emit")
                || arg.starts_with("--output-format")
                || arg == "-Zunstable-options"
        }) || arguments_utf8
            .windows(2)
            .any(|pair| pair[0] == "-Z" && pair[1] == "unstable-options")
        {
            bail!("rustdoc invocation owns its execution or merge mode");
        }
        let output = output_directory(arguments)
            .ok_or_else(|| jdx_err::err!("rustdoc has no output directory"))?;
        let output = std::path::absolute(output)?;
        let crate_name = std::env::var("CARGO_CRATE_NAME")
            .or_else(|_| std::env::var("CARGO_PKG_NAME"))
            .wrap_err("rustdoc invocation has no Cargo crate name")?;
        let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .ok_or_else(|| jdx_err::err!("rustdoc invocation has no Cargo manifest directory"))?;
        Ok(Self {
            crate_name,
            output,
            manifest: std::path::absolute(manifest)?,
            arguments: arguments.to_vec(),
        })
    }

    fn rewritten(&self, output: &Path, parts: &Path) -> Vec<OsString> {
        let mut rewritten = Vec::new();
        let mut skip_output = false;
        for argument in &self.arguments {
            if skip_output {
                skip_output = false;
                continue;
            }
            let text = argument.to_string_lossy();
            if matches!(text.as_ref(), "-o" | "--out-dir" | "--output") {
                skip_output = true;
                continue;
            }
            if text.starts_with("--out-dir=") || text.starts_with("--output=") {
                continue;
            }
            rewritten.push(argument.clone());
        }
        rewritten.extend([
            "-o".into(),
            output.as_os_str().into(),
            "-Zunstable-options".into(),
            "--merge=none".into(),
            "--parts-out-dir".into(),
            parts.as_os_str().into(),
        ]);
        rewritten
    }

    fn parts_root(&self) -> Result<PathBuf> {
        parts_root(&self.output)
    }
}

/// The `@file` argument holding `arguments`, one to a line as rustdoc reads it.
fn write_response_file(directory: &Path, arguments: &[OsString]) -> Result<OsString> {
    let mut contents = String::new();
    for argument in arguments {
        let argument = argument
            .to_str()
            .ok_or_else(|| jdx_err::err!("rustdoc argument is not UTF-8"))?;
        // Reading splits on newlines, and drops a `\r` before one.
        if argument.contains('\n') || argument.ends_with('\r') {
            bail!("rustdoc argument with a line ending cannot go in a response file");
        }
        contents.push_str(argument);
        contents.push('\n');
    }
    let path = directory.join("arguments");
    std::fs::write(&path, contents)?;
    let mut argument = OsString::from("@");
    argument.push(path);
    Ok(argument)
}

fn output_directory(arguments: &[OsString]) -> Option<PathBuf> {
    let mut output = None;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let Some(text) = argument.to_str() else {
            continue;
        };
        if matches!(text, "-o" | "--out-dir" | "--output") {
            output = arguments.next().map(PathBuf::from);
        } else if let Some(value) = text
            .strip_prefix("--out-dir=")
            .or_else(|| text.strip_prefix("--output="))
        {
            output = Some(PathBuf::from(value));
        }
    }
    output
}

fn parts_root(output: &Path) -> Result<PathBuf> {
    Ok(output
        .parent()
        .ok_or_else(|| jdx_err::err!("rustdoc output has no parent"))?
        .join(".mbx-rustdoc-parts"))
}

/// The lock guarding the shared files in the output beside `parts_root`.
fn merge_lock(parts_root: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(parts_root)?;
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parts_root.join("merge.lock"))
}

/// Holds `finalize` off while rustdoc runs exactly as Cargo asked.
///
/// Such a run reads and rewrites the shared files under rustdoc's own `.lock`,
/// which `--merge=finalize` does not take, so the two could otherwise remove
/// and write the search index at once. Shared, because rustdoc already
/// serializes these runs among themselves. `None` means there is nothing to
/// guard, or that the lock could not be taken; the run goes ahead either way.
pub(crate) fn lock_shared_output(arguments: &[OsString]) -> Option<File> {
    lock_expanded_output(&RustcInvocation::expand_arguments(arguments).ok()?)
}

/// [`lock_shared_output`] for arguments whose `@file`s are already read. One
/// left beginning with `@` is a literal value, not another file to read.
fn lock_expanded_output(arguments: &[OsString]) -> Option<File> {
    // Doctests write no documentation, and can run for a long time.
    if arguments.iter().any(|argument| argument == "--test") {
        return None;
    }
    let output = std::path::absolute(output_directory(arguments)?).ok()?;
    let lock = merge_lock(&parts_root(&output).ok()?).ok()?;
    lock.lock_shared().ok()?;
    Some(lock)
}

/// What the cache knows about an invocation it can key.
struct Lookup {
    action: Action,
    /// Where the record of what rustdoc read is filed.
    key: CacheDigest,
    observed: Observed,
    cached: Option<(CacheDigest, CachedDocs)>,
}

fn look_up(rustdoc: &OsStr, invocation: &Invocation) -> Result<Lookup> {
    let action = Action::new(rustdoc, invocation)?;
    let key = action.invocation_digest()?;
    // With nothing recorded, the lookup assumes rustdoc reads nothing beyond
    // the inputs already known, which only matches a run that did just that.
    let observed = find_prediction(&key).unwrap_or_default();
    let mut cached = None;
    // A file the last run read may be gone, leaving nothing to look up.
    if let Ok(action_bytes) = action.descriptor(&observed, |name| std::env::var_os(name)) {
        let digest = CacheDigest::blake3(&action_bytes);
        cached = restore(&digest, &action_bytes)?.map(|docs| (digest, docs));
    }
    Ok(Lookup {
        action,
        key,
        observed,
        cached,
    })
}

impl Action {
    fn new(rustdoc: &OsStr, invocation: &Invocation) -> Result<Self> {
        let rustdoc = resolve_executable(rustdoc)?;
        let identity = Command::new(&rustdoc).arg("-Vv").output()?;
        if !identity.status.success() {
            bail!("rustdoc identity query failed");
        }
        let mappings = path_mappings(invocation);
        let arguments = invocation
            .arguments
            .iter()
            .map(|arg| normalize(&arg.to_string_lossy(), &mappings))
            .collect();
        let mut inputs = BTreeMap::new();
        let mut covered = BTreeSet::new();
        let target = std::env::var_os(session::TARGET_DIR_ENV).map(PathBuf::from);
        let workspace = std::env::var_os(session::WORKSPACE_ROOT_ENV).map(PathBuf::from);
        let (input_root, portable_root) = workspace
            .as_deref()
            .filter(|workspace| invocation.manifest.starts_with(workspace))
            .map_or((invocation.manifest.as_path(), "${package}"), |workspace| {
                (workspace, "${workspace}")
            });
        collect_tree(
            input_root,
            input_root,
            portable_root,
            target.as_deref(),
            &mut inputs,
            &mut covered,
        )?;
        collect_argument_inputs(&invocation.arguments, &mappings, &mut inputs)?;
        let identity = String::from_utf8(identity.stdout)?;
        Ok(Self {
            compiler_files: compiler_files(
                &rustdoc,
                &identity,
                &invocation.arguments,
                std::env::var_os("RUST_TARGET_PATH").as_deref(),
            )?,
            rustdoc: identity,
            arguments,
            file_mappings: file_mappings(&mappings, std::env::var_os("OUT_DIR").map(PathBuf::from)),
            mappings,
            package_variables: std::env::vars_os()
                .filter_map(|(name, _)| name.into_string().ok())
                .filter(|name| name.starts_with(KEYED_ENVIRONMENT_PREFIX))
                .collect(),
            inputs,
            covered,
        })
    }

    /// Where the record of what rustdoc read is filed. It leaves out source
    /// contents and variable values, so an edit finds the previous record.
    fn invocation_digest(&self) -> Result<CacheDigest> {
        Ok(CacheDigest::blake3(&canonical_json(&(
            "rustdoc",
            &self.rustdoc,
            &self.arguments,
        ))?))
    }

    fn descriptor(
        &self,
        observed: &Observed,
        lookup: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Vec<u8>> {
        let keyed = KEYED_ENVIRONMENT
            .iter()
            .filter(|name| lookup(name).is_some())
            .map(|name| (*name).to_owned());
        let names = self
            .package_variables
            .iter()
            .cloned()
            .chain(keyed)
            .chain(observed.environment.iter().cloned());
        let mut environment = action_environment(names, &self.mappings, &lookup);
        environment.extend(self.compiler_files.clone());
        let discovered = observed
            .files
            .iter()
            .map(|file| {
                let path = PathBuf::from(denormalize(file, &self.file_mappings));
                // The paths come from a stored prediction, and opening a pipe
                // or a device could block the build.
                if !std::fs::metadata(&path)?.is_file() {
                    bail!("rustdoc input is not a file: {}", path.display());
                }
                Ok((file.clone(), CacheDigest::blake3_file(&path)?))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        canonical_json(&ActionDescriptor {
            adapter: "rustdoc",
            version: 2,
            rustdoc: &self.rustdoc,
            arguments: &self.arguments,
            environment,
            inputs: &self.inputs,
            discovered,
        })
    }

    /// Read back what the run that just finished reported reading.
    fn observe(&self, dep_info: &Path) -> Result<Observed> {
        let dep_info = RustcDepInfo::read(dep_info)?;
        let roots = self
            .file_mappings
            .iter()
            .map(|(root, _)| PathBuf::from(root))
            .collect::<Vec<_>>();
        let mut files = BTreeSet::new();
        for file in dep_info.files {
            let file = respell(std::path::absolute(file)?, &roots);
            if self.covered.contains(&file) {
                continue;
            }
            files.insert(portable_file(&file, &self.file_mappings)?);
        }
        Ok(Observed {
            environment: dep_info.environment.into_keys().collect(),
            files,
        })
    }

    /// Refuse an observation whose files changed after `started_at`, whose
    /// digests may not describe what rustdoc read.
    fn verify_unchanged_since(&self, observed: &Observed, started_at: SystemTime) -> Result<()> {
        for file in &observed.files {
            let path = PathBuf::from(denormalize(file, &self.file_mappings));
            if std::fs::metadata(&path)?.modified()? > started_at {
                bail!("{} changed while rustdoc was running", path.display());
            }
        }
        Ok(())
    }

    /// Refuse a run during which what [`compiler_files`] keys changed.
    fn verify_compiler_files(&self, rustdoc: &OsStr, invocation: &Invocation) -> Result<()> {
        let rustdoc = resolve_executable(rustdoc)?;
        let after = compiler_files(
            &rustdoc,
            &self.rustdoc,
            &invocation.arguments,
            std::env::var_os("RUST_TARGET_PATH").as_deref(),
        )?;
        if after != self.compiler_files {
            bail!(
                "the target specification or a sysroot library changed while rustdoc was running"
            );
        }
        Ok(())
    }
}

/// Key entries for a custom target specification, and for the libraries of an
/// explicit `--sysroot`. Rustdoc's dep-info names neither.
fn compiler_files(
    rustdoc: &Path,
    identity: &str,
    arguments: &[OsString],
    target_path: Option<&OsStr>,
) -> Result<BTreeMap<String, Option<String>>> {
    let target = crate::rustc::flag_value(arguments, "--target");
    let sysroot = crate::rustc::flag_value(arguments, "--sysroot").map(PathBuf::from);
    let in_own_sysroot = sysroot.is_none()
        && target.as_deref().is_some_and(|target| {
            !target.ends_with(".json")
                && crate::rustc::target_path_specification(target, target_path).is_none()
        });
    let program = if in_own_sysroot {
        sysroot_program(rustdoc, identity)?
    } else {
        rustdoc.to_path_buf()
    };
    let mut files = crate::rustc::loaded_files(
        program.as_os_str(),
        &std::env::current_dir()?,
        target.as_deref(),
        sysroot.as_deref(),
        target_path,
        || {
            identity
                .lines()
                .find_map(|line| line.strip_prefix("host: "))
                .map(str::to_owned)
                .ok_or_else(|| jdx_err::err!("rustdoc does not say which host it runs on"))
        },
    )?;
    // One given by its path.
    if let Some(path) = target.filter(|target| target.ends_with(".json")) {
        files.insert(
            "mbx=target-specification".into(),
            Some(CacheDigest::blake3_file(Path::new(&path))?.hash),
        );
    }
    Ok(files)
}

/// The program that shows which sysroot `rustdoc` uses, where a `--target`
/// name may have a specification.
///
/// Rustdoc has no stable `--print sysroot`. A link to one is followed into its
/// toolchain, where a script is not believed: it can run a rustdoc from
/// anywhere. A proxy that picks a toolchain when it runs, such as rustup's
/// `~/.cargo/bin/rustdoc`, is the same program as the rustc beside it, which
/// can be asked. Any other rustc there may belong to another toolchain, even
/// at the same release. Without an answer the name could be a custom target
/// whose specification is not keyed, so this is an error.
fn sysroot_program(rustdoc: &Path, identity: &str) -> Result<PathBuf> {
    let resolved = std::fs::canonicalize(rustdoc)?;
    if crate::rustc::toolchain_root(&resolved).is_some() && !is_script(&resolved)? {
        return Ok(resolved);
    }
    // By content, since a proxy can be a link or a copy.
    let same_program = |other: &Path| -> Result<bool> {
        Ok(rustdoc.metadata()?.len() == other.metadata()?.len()
            && CacheDigest::blake3_file(rustdoc)? == CacheDigest::blake3_file(other)?)
    };
    let release = |identity: &str| {
        ["release: ", "commit-hash: ", "host: "].map(|field| {
            identity
                .lines()
                .find_map(|line| line.strip_prefix(field))
                .map(str::to_owned)
        })
    };
    // Keeps an extension or a version suffix.
    let rustc = rustdoc
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|name| name.contains("rustdoc"))
        .map(|name| rustdoc.with_file_name(name.replace("rustdoc", "rustc")));
    if let Some(rustc) = rustc
        && same_program(&rustc).unwrap_or(false)
        && let Ok(output) = Command::new(&rustc).arg("-vV").output()
        && output.status.success()
        && release(&String::from_utf8_lossy(&output.stdout)) == release(identity)
        && crate::rustc::compiler_sysroot(rustc.as_os_str()).is_some()
    {
        return Ok(rustc);
    }
    bail!("cannot find rustdoc's sysroot to look for a target specification in")
}

fn is_script(program: &Path) -> Result<bool> {
    let batch = program.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
    });
    let mut start = Vec::new();
    File::open(program)?.take(2).read_to_end(&mut start)?;
    Ok(batch || start == b"#!")
}

/// The digest of the value rustdoc sees for each named variable.
fn action_environment(
    names: impl IntoIterator<Item = String>,
    mappings: &[(String, String)],
    lookup: impl Fn(&str) -> Option<OsString>,
) -> BTreeMap<String, Option<String>> {
    names
        .into_iter()
        .map(|name| {
            // What `prepare_command` does to the child's environment.
            let value = if name == "RUSTC_BOOTSTRAP" {
                Some("1".into())
            } else if name.starts_with("MBX_") || REMOVED_ENVIRONMENT.contains(&name.as_str()) {
                None
            } else {
                lookup(&name)
            };
            let digest = value.map(|value| match value.to_str() {
                Some(value) => CacheDigest::blake3(normalize(value, mappings).as_bytes()).hash,
                None => CacheDigest::blake3(value.as_encoded_bytes()).hash,
            });
            (name, digest)
        })
        .collect()
}

/// Mappings for the files rustdoc read. `OUT_DIR` gets its own placeholder so
/// a later lookup reads this build's generated files, even where no target
/// directory is known to map it.
fn file_mappings(mappings: &[(String, String)], out_dir: Option<PathBuf>) -> Vec<(String, String)> {
    let mut mappings = mappings.to_vec();
    if let Some(out_dir) = out_dir {
        mappings.push((out_dir.to_string_lossy().into_owned(), "${out_dir}".into()));
        mappings.sort_by_key(|root| std::cmp::Reverse(root.0.len()));
    }
    mappings
}

/// Spell `file` under the root it belongs to.
///
/// Rustdoc reports sources relative to its working directory, which the kernel
/// names physically. Cargo's roots keep the links they were reached through, as
/// every macOS temporary directory does.
fn respell(file: PathBuf, roots: &[PathBuf]) -> PathBuf {
    if roots.iter().any(|root| file.starts_with(root)) {
        return file;
    }
    roots
        .iter()
        .filter_map(|root| {
            let physical = std::fs::canonicalize(root).ok()?;
            let rest = file.strip_prefix(&physical).ok()?;
            Some((physical.components().count(), root.join(rest)))
        })
        .max_by_key(|(depth, _)| *depth)
        .map_or(file, |(_, respelled)| respelled)
}

/// The portable spelling of a file, which `denormalize` reads back. Roots match
/// whole components, so one that merely appears inside a path does not.
fn portable_file(file: &Path, mappings: &[(String, String)]) -> Result<String> {
    let utf8 = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| jdx_err::err!("rustdoc input path is not UTF-8"))
    };
    for (root, key) in mappings {
        if let Ok(rest) = file.strip_prefix(root) {
            let rest = utf8(rest)?;
            // A backslash separates components only on Windows. Elsewhere it
            // is part of a name, and replacing it would name another file.
            let rest = if cfg!(windows) {
                rest.replace('\\', "/")
            } else {
                rest
            };
            return Ok(format!("{key}/{rest}"));
        }
    }
    utf8(file)
}

fn denormalize(value: &str, mappings: &[(String, String)]) -> String {
    mappings
        .iter()
        .find_map(|(root, key)| {
            value
                .strip_prefix(key.as_str())
                .map(|rest| format!("{root}{rest}"))
        })
        .unwrap_or_else(|| value.to_owned())
}

fn path_mappings(invocation: &Invocation) -> Vec<(String, String)> {
    let mut roots = Vec::new();
    for (name, value) in [
        ("target", std::env::var_os(session::TARGET_DIR_ENV)),
        ("workspace", std::env::var_os(session::WORKSPACE_ROOT_ENV)),
    ] {
        if let Some(value) = value {
            roots.push((
                PathBuf::from(value).to_string_lossy().into_owned(),
                format!("${{{name}}}"),
            ));
        }
    }
    roots.push((
        invocation.manifest.to_string_lossy().into_owned(),
        "${package}".into(),
    ));
    roots.sort_by_key(|root| std::cmp::Reverse(root.0.len()));
    roots
}

fn normalize(value: &str, mappings: &[(String, String)]) -> String {
    mappings
        .iter()
        .fold(value.to_owned(), |value, (root, key)| {
            value.replace(root, key)
        })
}

fn collect_tree(
    root: &Path,
    directory: &Path,
    portable_root: &str,
    excluded: Option<&Path>,
    inputs: &mut BTreeMap<String, CacheDigest>,
    covered: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let file_type = entry.file_type()?;
        // Managed target views are symlinks, so exclude generated output by
        // name and configured location before applying the conservative source
        // symlink check.
        if (name == "target" && (file_type.is_dir() || file_type.is_symlink()))
            || excluded.is_some_and(|excluded| path == excluded || path.starts_with(excluded))
        {
            continue;
        }
        if file_type.is_symlink() {
            bail!(
                "rustdoc input tree contains a symbolic link: {}",
                path.display()
            );
        }
        if path.is_dir() {
            if name != ".git" {
                collect_tree(root, &path, portable_root, excluded, inputs, covered)?;
            }
        } else if path.is_file() {
            let relative = path.strip_prefix(root)?;
            inputs.insert(
                format!("{portable_root}/{}", relative.to_string_lossy()),
                CacheDigest::blake3_file(&path)?,
            );
            covered.insert(path);
        }
    }
    // `root` is used to establish the portable spelling above; keeping this
    // assertion here also refuses a symlink walk that escaped the package.
    if !directory.starts_with(root) {
        bail!("package input escaped its manifest directory");
    }
    Ok(())
}

fn collect_argument_inputs(
    arguments: &[OsString],
    mappings: &[(String, String)],
    inputs: &mut BTreeMap<String, CacheDigest>,
) -> Result<()> {
    const PATH_FLAGS: &[&str] = &[
        "--extend-css",
        "--index-page",
        "--markdown-css",
        "--html-in-header",
        "--html-before-content",
        "--html-after-content",
        "--theme",
        "--with-examples",
    ];
    let mut index = 0;
    while index < arguments.len() {
        let text = arguments[index].to_string_lossy();
        let path = if text == "--extern" {
            index += 1;
            let value = arguments
                .get(index)
                .and_then(|value| value.to_str())
                .ok_or_else(|| jdx_err::err!("rustdoc --extern has no UTF-8 value"))?;
            extern_artifact(value)?
        } else if let Some(value) = text.strip_prefix("--extern=") {
            extern_artifact(value)?
        } else if PATH_FLAGS.contains(&text.as_ref()) {
            index += 1;
            Some(
                arguments
                    .get(index)
                    .and_then(|value| value.to_str())
                    .ok_or_else(|| jdx_err::err!("rustdoc path flag has no UTF-8 value"))?,
            )
        } else {
            PATH_FLAGS
                .iter()
                .find_map(|flag| text.strip_prefix(&format!("{flag}=")))
        };
        if let Some(path) = path {
            let path = Path::new(path);
            if !path.is_file() {
                bail!("rustdoc input is not a file: {}", path.display());
            }
            inputs.insert(
                normalize(&std::path::absolute(path)?.to_string_lossy(), mappings),
                CacheDigest::blake3_file(path)?,
            );
        }
        index += 1;
    }
    Ok(())
}

fn extern_artifact(value: &str) -> Result<Option<&str>> {
    match value.split_once('=') {
        Some((_, path)) => Ok(Some(path)),
        // Cargo names a proc-macro crate's `proc_macro` without a path. It
        // comes from the sysroot, which the rustdoc version already keys.
        None if value == "proc_macro" => Ok(None),
        None => bail!("rustdoc --extern has no artifact"),
    }
}

fn restore(action: &CacheDigest, action_bytes: &[u8]) -> Result<Option<CachedDocs>> {
    let response = session::request_agent(&[AgentRequest::FindActionResult {
        action: action.clone(),
    }])?
    .into_iter()
    .next();
    let Some(AgentResponse::ActionResult {
        result: Some(result),
    }) = response
    else {
        return Ok(None);
    };
    if result.version != 1 || result.action != *action {
        bail!("cached rustdoc result has an invalid identity");
    }
    let metadata = result
        .metadata
        .ok_or_else(|| jdx_err::err!("rustdoc metadata is missing"))?;
    let directory = result
        .output_root
        .ok_or_else(|| jdx_err::err!("rustdoc output is missing"))?;
    let roots = find_blobs(&[action.clone(), metadata.clone(), directory.clone()])?;
    if read_verified_blob(&roots[0], action, "rustdoc action")? != action_bytes {
        bail!("cached rustdoc action descriptor does not match");
    }
    let metadata: RustcMetadata = read_canonical_blob(&roots[1], &metadata, "rustdoc metadata")?;
    if metadata.version != 1 || metadata.kind != "rustc" {
        bail!("cached rustdoc metadata is unsupported");
    }
    let directory: CacheDirectory = read_canonical_blob(&roots[2], &directory, "rustdoc output")?;
    if directory.version != 1
        || !directory.directories.is_empty()
        || !directory.symlinks.is_empty()
        || directory.files.len() != 1
        || directory.files[0].name != "rustdoc.archive"
    {
        bail!("cached rustdoc output directory is invalid");
    }
    let node = &directory.files[0];
    let blobs = find_blobs(&[
        node.digest.clone(),
        metadata.stdout.clone(),
        metadata.stderr.clone(),
    ])?;
    let stdout = read_verified_blob(&blobs[1], &metadata.stdout, "rustdoc stdout")?;
    let stderr = read_verified_blob(&blobs[2], &metadata.stderr, "rustdoc stderr")?;
    Ok(Some(CachedDocs {
        archive: blobs[0].clone(),
        stdout,
        stderr,
    }))
}

fn publish(
    action: &CacheDigest,
    action_bytes: &[u8],
    archive: &Path,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<()> {
    let staging = crate::util::private_temp_dir("mbx-rustdoc-")?;
    let stage = |name: &str, bytes: &[u8]| -> Result<(CacheDigest, PathBuf)> {
        let path = staging.path().join(name);
        std::fs::write(&path, bytes)?;
        Ok((CacheDigest::blake3(bytes), path))
    };
    let action_blob = stage("action", action_bytes)?;
    let stdout = stage("stdout", stdout)?;
    let stderr = stage("stderr", stderr)?;
    let archive_digest = CacheDigest::blake3_file(archive)?;
    let metadata_bytes = canonical_json(&RustcMetadata {
        version: 1,
        // This is the common compiler-output metadata envelope. Keeping its
        // protocol kind lets existing agents and collectors follow the two
        // diagnostic blobs without teaching the wire format a second
        // structurally identical record.
        kind: "rustc".into(),
        stdout: stdout.0.clone(),
        stderr: stderr.0.clone(),
    })?;
    let metadata = stage("metadata", &metadata_bytes)?;
    let directory_bytes = canonical_json(&CacheDirectory {
        directories: Vec::new(),
        files: vec![CacheFileNode {
            digest: archive_digest.clone(),
            executable: false,
            mode: 0o644,
            name: "rustdoc.archive".into(),
        }],
        symlinks: Vec::new(),
        version: 1,
    })?;
    let directory = stage("directory", &directory_bytes)?;
    let mut requests = vec![
        AgentRequest::StoreBlob {
            digest: action_blob.0,
            source: action_blob.1,
            link: false,
        },
        AgentRequest::StoreBlob {
            digest: stdout.0,
            source: stdout.1,
            link: false,
        },
        AgentRequest::StoreBlob {
            digest: stderr.0,
            source: stderr.1,
            link: false,
        },
        AgentRequest::StoreBlob {
            digest: archive_digest,
            source: archive.to_path_buf(),
            link: false,
        },
        AgentRequest::StoreBlob {
            digest: metadata.0.clone(),
            source: metadata.1,
            link: false,
        },
        AgentRequest::StoreBlob {
            digest: directory.0.clone(),
            source: directory.1,
            link: false,
        },
        AgentRequest::StoreActionResult {
            result: RemoteActionResult {
                action: action.clone(),
                metadata: Some(metadata.0),
                output_root: Some(directory.0),
                version: 1,
            },
        },
    ];
    for response in session::request_agent(&requests)? {
        if let AgentResponse::Error { message } = response {
            bail!(message);
        }
    }
    requests.clear();
    Ok(())
}

fn write_archive(path: &Path, roots: &[(&Path, &str)]) -> Result<()> {
    let mut files = Vec::new();
    for (root, prefix) in roots {
        collect_archive_files(root, root, prefix, &mut files)?;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut output = File::create(path)?;
    output.write_all(ARCHIVE_MAGIC)?;
    output.write_all(&(files.len() as u64).to_le_bytes())?;
    for (name, source) in files {
        let bytes = name.as_bytes();
        let size = std::fs::metadata(&source)?.len();
        output.write_all(&(bytes.len() as u32).to_le_bytes())?;
        output.write_all(bytes)?;
        output.write_all(&size.to_le_bytes())?;
        std::io::copy(&mut File::open(source)?, &mut output)?;
    }
    Ok(())
}

fn collect_archive_files(
    root: &Path,
    dir: &Path,
    prefix: &str,
    files: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_archive_files(root, &path, prefix, files)?;
        } else if path.is_file() {
            let relative = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            files.push((format!("{prefix}/{relative}"), path));
        }
    }
    Ok(())
}

fn validate_archive_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!("cached rustdoc path is unsafe");
    }
    Ok(())
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ArchiveRoot {
    Doc,
    Parts,
}

/// One file of an archive. Its contents, `size` bytes, come next in the input.
struct ArchiveEntry {
    root: ArchiveRoot,
    path: PathBuf,
    size: u64,
}

/// Open an archive and read how many entries follow.
fn open_archive(archive: &Path) -> Result<(File, u64)> {
    let mut input = File::open(archive)?;
    let mut magic = vec![0; ARCHIVE_MAGIC.len()];
    input.read_exact(&mut magic)?;
    if magic != ARCHIVE_MAGIC {
        bail!("cached rustdoc archive has an invalid header");
    }
    let count = read_u64(&mut input)?;
    if count > 1_000_000 {
        bail!("cached rustdoc archive has too many files");
    }
    Ok((input, count))
}

fn read_archive_entry(input: &mut File) -> Result<ArchiveEntry> {
    let name_len = read_u32(input)? as usize;
    if name_len > 1024 * 1024 {
        bail!("cached rustdoc path is too long");
    }
    let mut name = vec![0; name_len];
    input.read_exact(&mut name)?;
    let name = String::from_utf8(name)?;
    let relative = Path::new(&name);
    validate_archive_path(relative)?;
    let (root, path) = if let Ok(path) = relative.strip_prefix("doc") {
        (ArchiveRoot::Doc, path)
    } else if let Ok(path) = relative.strip_prefix("parts") {
        (ArchiveRoot::Parts, path)
    } else {
        bail!("cached rustdoc path has an unknown root");
    };
    // Check again what will be joined: on Windows, `C:` is an ordinary
    // component inside `doc/C:/file` and a drive in `C:/file`.
    validate_archive_path(path)?;
    Ok(ArchiveEntry {
        root,
        path: path.to_path_buf(),
        size: read_u64(input)?,
    })
}

/// Refuse a bad archive as a whole. [`install_archive`] writes into output that
/// other crates share, so it should not find out halfway.
fn check_archive(archive: &Path) -> Result<()> {
    let (mut input, count) = open_archive(archive)?;
    let length = input.metadata()?.len();
    let mut files = BTreeSet::new();
    for _ in 0..count {
        let entry = read_archive_entry(&mut input)?;
        let end = input
            .stream_position()?
            .checked_add(entry.size)
            .filter(|end| *end <= length)
            .ok_or_else(|| jdx_err::err!("cached rustdoc archive is truncated"))?;
        input.seek(std::io::SeekFrom::Start(end))?;
        files.insert((entry.root, entry.path));
    }
    // `w` and `w/index.html` cannot both be files. Paths sort by component, so
    // whatever is below a file comes right after it.
    if files
        .iter()
        .zip(files.iter().skip(1))
        .any(|((root, file), (next_root, next))| root == next_root && next.starts_with(file))
    {
        bail!("cached rustdoc path is below another file");
    }
    Ok(())
}

fn install_archive(archive: &Path, invocation: &Invocation) -> Result<InstalledDocs> {
    let (mut input, count) = open_archive(archive)?;
    let parts = invocation.parts_root()?.join(&invocation.crate_name);
    let mut installed = InstalledDocs::default();
    for _ in 0..count {
        let ArchiveEntry { root, path, size } = read_archive_entry(&mut input)?;
        let destination = match root {
            ArchiveRoot::Doc => invocation.output.join(path),
            ArchiveRoot::Parts => parts.join(path),
        };
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temporary = destination.with_extension(format!("mbx-{}", std::process::id()));
        let mut output = File::create(&temporary)?;
        let copied = std::io::copy(&mut (&mut input).take(size), &mut output)?;
        if copied != size {
            bail!("cached rustdoc archive is truncated");
        }
        match std::fs::rename(&temporary, &destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                std::fs::remove_file(&destination)?;
                std::fs::rename(temporary, destination)?;
            }
            Err(error) => return Err(error.into()),
        }
        installed.files = installed.files.saturating_add(1);
        installed.bytes = installed.bytes.saturating_add(size);
    }
    Ok(installed)
}

fn read_u64(input: &mut File) -> Result<u64> {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_u32(input: &mut File) -> Result<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn finalize(rustdoc: &OsStr, invocation: &Invocation) -> Result<()> {
    std::fs::create_dir_all(&invocation.output)?;
    merge_parts(&invocation.parts_root()?, &invocation.crate_name, |parts| {
        let mut arguments: Vec<OsString> = vec![
            "-Zunstable-options".into(),
            "--merge=finalize".into(),
            "-o".into(),
            invocation.output.clone().into(),
        ];
        arguments.extend(finalize_arguments(&invocation.arguments));
        for part in parts {
            arguments.extend(["--include-parts-dir".into(), part.into()]);
        }
        // Always a response file: a value beginning with `@` came out of one
        // and would be read as another from the command line, and one
        // directory per crate outgrows Windows' command line in a large
        // workspace.
        let staging = crate::util::private_temp_dir("mbx-rustdoc-")?;
        let mut command = Command::new(rustdoc);
        command.arg(write_response_file(staging.path(), &arguments)?);
        prepare_command(&mut command);
        if !command.status()?.success() {
            bail!("rustdoc shared-output finalization failed");
        }
        Ok(())
    })
}

/// Runs `merge` over every crate's parts, unless another shim's merge has
/// already covered those `crate_name` just installed.
///
/// One merge rewrites the shared files for the whole workspace, so the shims
/// that queue up behind one need only one more between them. On return the
/// last merge succeeded and read this crate's parts.
fn merge_parts(
    parts_root: &Path,
    crate_name: &str,
    merge: impl FnOnce(Vec<PathBuf>) -> Result<()>,
) -> Result<()> {
    std::fs::create_dir_all(parts_root)?;
    // Created now that the parts are installed. A merge removes these before it
    // lists any parts, so a marker that is gone had its parts read.
    let pending = parts_root.join(format!("{crate_name}.{PENDING_EXTENSION}"));
    File::create(&pending)?;
    let lock = merge_lock(parts_root)?;
    lock.lock()?;
    // Present from the start of a merge until it succeeds, so a merge that
    // failed or was killed is run again by whoever comes next.
    let unfinished = parts_root.join("merge.unfinished");
    if !pending.try_exists()? && !unfinished.try_exists()? {
        return Ok(());
    }
    File::create(&unfinished)?;
    // Two passes: a single listing could show a marker but miss the parts
    // directory installed just before it.
    for entry in std::fs::read_dir(parts_root)? {
        let path = entry?.path();
        if path.extension() == Some(OsStr::new(PENDING_EXTENSION)) {
            std::fs::remove_file(path)?;
        }
    }
    let mut parts = std::fs::read_dir(parts_root)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    parts.sort();
    merge(parts)?;
    std::fs::remove_file(unfinished)?;
    Ok(())
}

fn prepare_command(command: &mut Command) {
    // These variables connect shims to their parent session or carry Cargo's
    // jobserver file descriptors. They are not user compile-time inputs and
    // would otherwise make every session's documentation key unique.
    for name in REMOVED_ENVIRONMENT {
        command.env_remove(name);
    }
    for name in std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| name.starts_with("MBX_"))
    {
        command.env_remove(name);
    }
    // Mergeable rustdoc output is still guarded by unstable-options on stable
    // toolchains. Scope the bootstrap escape hatch to this child; Cargo and
    // every compilation it launches remain untouched.
    command.env("RUSTC_BOOTSTRAP", "1");
}

fn finalize_arguments(arguments: &[OsString]) -> Vec<OsString> {
    const WITH_VALUE: &[&str] = &[
        "--resource-suffix",
        "--static-root-path",
        "--extend-css",
        "--index-page",
        "--markdown-css",
        "--html-in-header",
        "--html-before-content",
        "--html-after-content",
        "--default-theme",
        "--theme",
    ];
    const FLAGS: &[&str] = &["--enable-index-page", "--disable-minification"];
    let mut selected = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        let text = arguments[index].to_string_lossy();
        if WITH_VALUE.contains(&text.as_ref()) {
            if let Some(value) = arguments.get(index + 1) {
                selected.extend([arguments[index].clone(), value.clone()]);
                index += 1;
            }
        } else if WITH_VALUE
            .iter()
            .any(|name| text.starts_with(&format!("{name}=")))
            || FLAGS.contains(&text.as_ref())
        {
            selected.push(arguments[index].clone());
        }
        index += 1;
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_action(mappings: Vec<(String, String)>) -> Action {
        Action {
            rustdoc: "rustdoc 1.0.0".into(),
            arguments: Vec::new(),
            file_mappings: file_mappings(&mappings, None),
            mappings,
            package_variables: Vec::new(),
            inputs: BTreeMap::new(),
            covered: BTreeSet::new(),
            compiler_files: BTreeMap::new(),
        }
    }

    fn descriptor(observed: &Observed, environment: &[(&str, &str)]) -> String {
        let bytes = test_action(Vec::new())
            .descriptor(observed, |name| {
                environment
                    .iter()
                    .find(|(candidate, _)| *candidate == name)
                    .map(|(_, value)| OsString::from(value))
            })
            .unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn descriptor_leaves_out_variables_rustdoc_did_not_read() {
        let observed = Observed {
            environment: ["USER_VAR".into()].into(),
            files: BTreeSet::new(),
        };
        let quiet = descriptor(&observed, &[("USER_VAR", "read-value")]);
        let noisy = descriptor(
            &observed,
            &[
                ("USER_VAR", "read-value"),
                ("UNRELATED_VARIABLE", "unrelated-value"),
                ("CMAKE", "/home/one/.cache/mbx/shims/cmake"),
                ("HOST_CC", "/home/one/.cache/mbx/shims/cc"),
                ("GITHUB_RUN_ID", "123"),
            ],
        );

        assert_eq!(quiet, noisy);
        assert!(!noisy.contains("UNRELATED_VARIABLE"));
        assert!(!noisy.contains("unrelated-value"));
    }

    /// Rustdoc's dep-info names neither, so documentation made from the old
    /// ones would otherwise be restored.
    #[test]
    fn a_target_specification_and_sysroot_libraries_are_keyed_by_content() {
        let directory = tempfile::tempdir().unwrap();
        let identity = "rustdoc 1.102.0\nhost: x86_64-unknown-linux-gnu\n";
        let files = |arguments: &[&str]| {
            let arguments = arguments.iter().map(OsString::from).collect::<Vec<_>>();
            compiler_files(Path::new("rustdoc"), identity, &arguments, None)
        };
        assert!(files(&["src/lib.rs"]).unwrap().is_empty());

        let specification = directory.path().join("custom.json");
        let named = specification.to_str().unwrap();
        assert!(files(&["--target", named]).is_err(), "it does not exist");
        std::fs::write(&specification, r#"{"os": "none"}"#).unwrap();
        let before = files(&["--target", named]).unwrap();
        assert_eq!(before, files(&[&format!("--target={named}")]).unwrap());
        std::fs::write(&specification, r#"{"os": "hermit"}"#).unwrap();
        assert_ne!(before, files(&["--target", named]).unwrap());

        let sysroot = directory.path().join("sysroot");
        let host = sysroot.join("lib/rustlib/x86_64-unknown-linux-gnu/lib");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("libcore.rlib"), "old").unwrap();
        let arguments = ["--sysroot", sysroot.to_str().unwrap()];
        let before = files(&arguments).unwrap();
        assert!(!before.is_empty());
        std::fs::write(host.join("libcore.rlib"), "newer").unwrap();
        assert_ne!(before, files(&arguments).unwrap());
    }

    /// Rustdoc cannot be asked for its sysroot, and a rustup proxy's location
    /// does not show it.
    #[cfg(unix)]
    #[test]
    fn a_target_specification_is_found_for_a_rustdoc_outside_its_toolchain() {
        let directory = tempfile::tempdir().unwrap();
        let sysroot = directory.path().join("sysroot");
        let specification = sysroot.join("lib/rustlib/mine/target.json");
        std::fs::create_dir_all(specification.parent().unwrap()).unwrap();
        std::fs::write(&specification, r#"{"os": "none"}"#).unwrap();
        let identity = |release: &str| {
            format!("release: {release}\ncommit-hash: abc\nhost: x86_64-unknown-linux-gnu\n")
        };
        let bin = directory.path().join("proxies/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let rustdoc = bin.join("rustdoc");
        std::fs::write(&rustdoc, "a wrapper").unwrap();
        let arguments = |target: &str| ["--target", target].map(OsString::from);
        let files = |release: &str, target: &str| {
            compiler_files(&rustdoc, &identity(release), &arguments(target), None)
        };
        assert!(files("1.102.0", "mine").is_err(), "nothing to ask");

        // `RUST_TARGET_PATH` comes first, and needs no sysroot.
        let specs = directory.path().join("specs");
        std::fs::create_dir_all(&specs).unwrap();
        std::fs::write(specs.join("mine.json"), "{}").unwrap();
        let on_path = compiler_files(
            &rustdoc,
            &identity("1.102.0"),
            &arguments("mine"),
            Some(specs.as_os_str()),
        );
        assert!(!on_path.unwrap().is_empty());

        // Written by a child process: a test that forks while this one holds
        // the script open for writing would make running it fail.
        let status = Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$2" >"$1" && chmod 755 "$1""#, "sh"])
            .arg(bin.join("rustc"))
            .arg(format!(
                "#!/bin/sh\nif [ \"$1\" = -vV ]; then printf '%s' '{}'; else echo '{}'; fi\n",
                identity("1.102.0"),
                sysroot.display()
            ))
            .status()
            .unwrap();
        assert!(status.success());
        assert!(files("1.102.0", "mine").is_err(), "another program's rustc");
        std::fs::remove_file(&rustdoc).unwrap();
        std::os::unix::fs::symlink("rustc", &rustdoc).unwrap();
        assert!(files("1.101.0", "mine").is_err(), "another release");
        let before = files("1.102.0", "mine").unwrap();
        assert!(!before.is_empty());
        assert!(files("1.102.0", "built-in").unwrap().is_empty());
        std::fs::write(&specification, r#"{"os": "hermit"}"#).unwrap();
        let after = files("1.102.0", "mine").unwrap();
        assert_ne!(before, after);

        // A link into a toolchain uses that one, not the rustc beside the link.
        let other = directory.path().join("other");
        std::fs::create_dir_all(other.join("bin")).unwrap();
        std::fs::create_dir_all(other.join("lib/rustlib/mine")).unwrap();
        std::fs::write(other.join("lib/rustlib/mine/target.json"), "{}").unwrap();
        std::fs::write(other.join("bin/rustdoc"), "rustdoc").unwrap();
        std::fs::remove_file(&rustdoc).unwrap();
        std::os::unix::fs::symlink(other.join("bin/rustdoc"), &rustdoc).unwrap();
        let linked = files("1.102.0", "mine").unwrap();
        assert!(!linked.is_empty());
        assert_ne!(linked, after);
        // A script there may run a rustdoc from somewhere else.
        std::fs::write(other.join("bin/rustdoc"), "#!/bin/sh\n").unwrap();
        assert!(files("1.102.0", "mine").is_err(), "a wrapper script");
    }

    #[test]
    fn descriptor_keys_read_variables_by_digest() {
        let observed = Observed {
            environment: ["READ_VARIABLE".into()].into(),
            files: BTreeSet::new(),
        };
        let one = descriptor(&observed, &[("READ_VARIABLE", "first-value")]);
        let two = descriptor(&observed, &[("READ_VARIABLE", "second-value")]);
        let unset = descriptor(&observed, &[]);

        assert!(one.contains("READ_VARIABLE"));
        assert!(!one.contains("first-value"));
        assert_ne!(one, two);
        assert_ne!(one, unset);
    }

    #[test]
    fn action_environment_reports_what_the_rustdoc_child_sees() {
        let environment = action_environment(
            [
                "MBX_SOCKET".into(),
                "RUSTDOC".into(),
                "RUSTC_BOOTSTRAP".into(),
                "OUT_DIR".into(),
            ],
            &[("/one".into(), "${target}".into())],
            |name| (name == "OUT_DIR").then(|| "/one/out".into()),
        );

        assert_eq!(environment["MBX_SOCKET"], None);
        assert_eq!(environment["RUSTDOC"], None);
        assert_eq!(
            environment["RUSTC_BOOTSTRAP"],
            Some(CacheDigest::blake3(b"1").hash)
        );
        assert_eq!(
            environment["OUT_DIR"],
            Some(CacheDigest::blake3(b"${target}/out").hash)
        );
    }

    #[test]
    fn html_emit_names_follow_the_rustdoc_release() {
        assert_eq!(
            html_emit_kinds("rustdoc 1.95.0\nrelease: 1.95.0\n"),
            "toolchain-shared-resources,invocation-specific"
        );
        assert_eq!(
            html_emit_kinds("rustdoc 1.101.0-beta.6\nrelease: 1.101.0-beta.6\n"),
            "html-static-files,html-non-static-files"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_backslash_stays_part_of_a_file_name() {
        let mappings = vec![("/out".to_owned(), "${out_dir}".to_owned())];

        let portable = portable_file(Path::new("/out/a\\b.rs"), &mappings).unwrap();

        assert_eq!(portable, "${out_dir}/a\\b.rs");
        assert_eq!(denormalize(&portable, &mappings), "/out/a\\b.rs");
    }

    #[test]
    fn a_file_written_after_rustdoc_started_is_not_stored() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("generated.rs"), "one").unwrap();
        let written = std::fs::metadata(directory.path().join("generated.rs"))
            .unwrap()
            .modified()
            .unwrap();
        let observed = Observed {
            environment: BTreeSet::new(),
            files: ["${out_dir}/generated.rs".into()].into(),
        };
        let mut action = test_action(Vec::new());
        action.file_mappings = file_mappings(&[], Some(directory.path().into()));
        let second = std::time::Duration::from_secs(1);

        assert!(
            action
                .verify_unchanged_since(&observed, written + second)
                .is_ok()
        );
        assert!(
            action
                .verify_unchanged_since(&observed, written - second)
                .is_err()
        );
    }

    #[test]
    fn a_predicted_path_that_is_not_a_file_is_not_opened() {
        let directory = tempfile::tempdir().unwrap();
        let observed = Observed {
            environment: BTreeSet::new(),
            files: [directory.path().to_str().unwrap().into()].into(),
        };

        let error = test_action(Vec::new())
            .descriptor(&observed, |_| None)
            .unwrap_err();

        assert!(error.to_string().contains("not a file"), "{error}");
    }

    #[test]
    fn emit_argument_refuses_a_path_rustdoc_would_split() {
        let identity = "release: 1.100.0\n";

        assert!(emit_argument(identity, Path::new("/tmp/one/rustdoc.d")).is_ok());
        assert!(emit_argument(identity, Path::new("/tmp/one,two/rustdoc.d")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn files_reached_physically_are_spelled_under_the_linked_root() {
        let directory = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(directory.path()).unwrap();
        // As on macOS, the physical path contains the linked one.
        let root = base.join("var");
        let physical = base.join(format!("private{}", root.display()));
        std::fs::create_dir_all(physical.join("src")).unwrap();
        std::os::unix::fs::symlink(&physical, &root).unwrap();
        let mappings = vec![(root.to_string_lossy().into_owned(), "${package}".to_owned())];

        let file = respell(physical.join("src/lib.rs"), std::slice::from_ref(&root));

        assert_eq!(file, root.join("src/lib.rs"));
        assert_eq!(
            portable_file(&file, &mappings).unwrap(),
            "${package}/src/lib.rs"
        );
        let elsewhere = physical.join("src/lib.rs");
        assert_eq!(
            portable_file(&elsewhere, &mappings).unwrap(),
            elsewhere.to_str().unwrap()
        );
    }

    #[test]
    fn discovered_files_are_read_from_this_builds_out_dir() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(first.path().join("generated.rs"), "one").unwrap();
        std::fs::write(second.path().join("generated.rs"), "two").unwrap();
        let observed = Observed {
            environment: BTreeSet::new(),
            files: ["${out_dir}/generated.rs".into()].into(),
        };
        let key = |out_dir: &Path| {
            let mut action = test_action(Vec::new());
            action.file_mappings = file_mappings(&[], Some(out_dir.into()));
            action.descriptor(&observed, |_| None).unwrap()
        };

        assert_ne!(key(first.path()), key(second.path()));
    }

    #[cfg(unix)]
    #[test]
    fn managed_target_symlinks_are_excluded_before_source_symlinks_are_rejected() {
        let package = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        std::fs::write(package.path().join("lib.rs"), "pub fn value() {}\n").unwrap();
        std::os::unix::fs::symlink(managed.path(), package.path().join("target")).unwrap();
        let mut inputs = BTreeMap::new();

        collect_tree(
            package.path(),
            package.path(),
            "${package}",
            Some(managed.path()),
            &mut inputs,
            &mut BTreeSet::new(),
        )
        .unwrap();

        assert_eq!(inputs.len(), 1);
        assert!(inputs.contains_key("${package}/lib.rs"));
    }

    #[test]
    fn archive_round_trip_installs_crate_pages_and_parts() {
        let generated = tempfile::tempdir().unwrap();
        let doc = generated.path().join("doc");
        let parts = generated.path().join("parts");
        std::fs::create_dir_all(doc.join("widget")).unwrap();
        std::fs::create_dir_all(&parts).unwrap();
        std::fs::write(doc.join("widget/index.html"), b"docs").unwrap();
        std::fs::write(parts.join("lib.json"), b"parts").unwrap();
        let archive = generated.path().join("archive");
        write_archive(&archive, &[(&doc, "doc"), (&parts, "parts")]).unwrap();

        let destination = tempfile::tempdir().unwrap();
        let invocation = Invocation {
            crate_name: "widget".into(),
            output: destination.path().join("doc"),
            manifest: destination.path().into(),
            arguments: Vec::new(),
        };
        install_archive(&archive, &invocation).unwrap();

        assert_eq!(
            std::fs::read(invocation.output.join("widget/index.html")).unwrap(),
            b"docs"
        );
        assert_eq!(
            std::fs::read(invocation.parts_root().unwrap().join("widget/lib.json")).unwrap(),
            b"parts"
        );
    }

    #[test]
    fn an_archive_cannot_name_a_file_outside_its_roots() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("target/doc");
        let invocation = Invocation {
            crate_name: "widget".into(),
            output,
            manifest: directory.path().into(),
            arguments: Vec::new(),
        };
        let mut names = vec![
            "/escaped".to_owned(),
            "doc/../../escaped".to_owned(),
            "parts/../../../../escaped".to_owned(),
            "doc".to_owned(),
            "other/file".to_owned(),
        ];
        if cfg!(windows) {
            // `C:/...` once the root is removed.
            let outside = directory.path().join("escaped");
            names.push(format!("doc/{}", outside.display()));
            names.push(format!("parts/{}", outside.display()));
            names.push("doc/C:escaped".to_owned());
        }
        for name in names {
            let mut bytes = ARCHIVE_MAGIC.to_vec();
            bytes.extend(1_u64.to_le_bytes());
            bytes.extend((name.len() as u32).to_le_bytes());
            bytes.extend(name.as_bytes());
            bytes.extend(1_u64.to_le_bytes());
            bytes.push(b'x');
            let archive = directory.path().join("archive");
            std::fs::write(&archive, bytes).unwrap();

            for error in [
                check_archive(&archive).unwrap_err(),
                install_archive(&archive, &invocation).err().unwrap(),
            ] {
                assert!(
                    error.to_string().contains("cached rustdoc path"),
                    "{name}: {error}"
                );
            }
            assert!(!directory.path().join("escaped").exists(), "{name}");
        }
    }

    #[test]
    fn a_bad_entry_is_found_before_any_is_installed() {
        let archive = |entries: &[(&str, u64)]| {
            let mut bytes = ARCHIVE_MAGIC.to_vec();
            bytes.extend((entries.len() as u64).to_le_bytes());
            for (name, size) in entries {
                bytes.extend((name.len() as u32).to_le_bytes());
                bytes.extend(name.as_bytes());
                bytes.extend(size.to_le_bytes());
                bytes.push(b'x');
            }
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(&bytes).unwrap();
            file
        };
        let good = ("doc/widget/index.html", 1);
        check_archive(archive(&[good, ("parts/lib.json", 1)]).path()).unwrap();
        // The roots are separate directories.
        check_archive(archive(&[good, ("parts/widget", 1)]).path()).unwrap();
        // Neither is a name that only starts the same, and a deep one is no
        // slower to check than its length.
        let deep = format!("doc/{}x", "d/".repeat(500_000));
        check_archive(archive(&[good, ("doc/widget-2", 1), (&deep, 1)]).path()).unwrap();
        let conflict = [("doc/widget-2", 1), good, ("doc/widget", 1)];
        assert!(check_archive(archive(&conflict).path()).is_err());
        for bad in [
            ("doc/../escaped", 1),
            ("doc/widget", 1),
            ("doc/widget/index.html/below", 1),
            ("parts/lib.json", 2),
            ("parts/lib.json", u64::MAX),
        ] {
            assert!(
                check_archive(archive(&[good, bad]).path()).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn unstable_options_in_either_spelling_are_left_to_rustdoc() {
        for spelling in [&["-Zunstable-options"][..], &["-Z", "unstable-options"]] {
            let arguments = spelling
                .iter()
                .chain(&["-o", "doc"])
                .map(OsString::from)
                .collect::<Vec<_>>();
            let error = Invocation::parse(&arguments).err().unwrap();
            assert!(error.to_string().contains("merge mode"), "{error}");
        }
    }

    #[test]
    fn only_the_sysroot_proc_macro_extern_needs_no_artifact() {
        for arguments in [
            vec!["--extern".into(), "proc_macro".into()],
            vec!["--extern=proc_macro".into()],
        ] {
            let mut inputs = BTreeMap::new();
            collect_argument_inputs(&arguments, &[], &mut inputs).unwrap();
            assert!(inputs.is_empty());
        }

        let other = ["--extern".into(), "widget".into()];
        assert!(collect_argument_inputs(&other, &[], &mut BTreeMap::new()).is_err());
    }

    fn install_part(parts_root: &Path, crate_name: &str) {
        std::fs::create_dir_all(parts_root.join(crate_name)).unwrap();
    }

    /// Queues a shim for each crate behind a held lock, then lets them merge.
    fn merge_together(parts_root: &Path, crates: &[&str], fail_first: bool) -> Merged {
        let merges = std::sync::Mutex::new(Vec::new());
        let lock = merge_lock(parts_root).unwrap();
        lock.lock().unwrap();
        let failures = std::thread::scope(|scope| {
            let shims = crates
                .iter()
                .map(|name| {
                    install_part(parts_root, name);
                    let merges = &merges;
                    scope.spawn(move || {
                        merge_parts(parts_root, name, |parts| {
                            let mut merges = merges.lock().unwrap();
                            merges.push(
                                parts
                                    .iter()
                                    .map(|part| part.file_name().unwrap().to_owned())
                                    .collect::<Vec<_>>(),
                            );
                            if fail_first && merges.len() == 1 {
                                bail!("merge failed");
                            }
                            Ok(())
                        })
                    })
                })
                .collect::<Vec<_>>();
            while !crates.iter().all(|name| {
                parts_root
                    .join(format!("{name}.{PENDING_EXTENSION}"))
                    .exists()
            }) {
                std::thread::yield_now();
            }
            drop(lock);
            shims
                .into_iter()
                .filter_map(|shim| shim.join().unwrap().err())
                .count()
        });
        Merged {
            merges: merges.into_inner().unwrap(),
            failures,
        }
    }

    struct Merged {
        merges: Vec<Vec<OsString>>,
        failures: usize,
    }

    #[test]
    fn shims_waiting_together_share_one_merge() {
        let target = tempfile::tempdir().unwrap();
        let parts_root = target.path().join(".mbx-rustdoc-parts");

        let merged = merge_together(&parts_root, &["above", "base", "other"], false);

        assert_eq!(
            merged.merges,
            [["above", "base", "other"].map(OsString::from)]
        );
        assert_eq!(merged.failures, 0);
    }

    #[test]
    fn a_failed_merge_is_run_again_by_a_waiting_shim() {
        let target = tempfile::tempdir().unwrap();
        let parts_root = target.path().join(".mbx-rustdoc-parts");

        let merged = merge_together(&parts_root, &["above", "base", "other"], true);

        // The failed merge had claimed every marker, so only the record that it
        // did not finish sends the next shim to merge again.
        let all = ["above", "base", "other"].map(OsString::from);
        assert_eq!(merged.merges, [all.clone(), all]);
        assert_eq!(merged.failures, 1);
        assert!(!parts_root.join("merge.unfinished").exists());
    }

    #[test]
    fn a_crate_documented_again_is_merged_again() {
        let target = tempfile::tempdir().unwrap();
        let parts_root = target.path().join(".mbx-rustdoc-parts");
        let mut merges = 0;

        for _ in 0..2 {
            install_part(&parts_root, "base");
            merge_parts(&parts_root, "base", |_| {
                merges += 1;
                Ok(())
            })
            .unwrap();
        }

        assert_eq!(merges, 2);
    }

    #[test]
    fn a_transparent_run_holds_off_finalize() {
        let target = tempfile::tempdir().unwrap();
        let output = target.path().join("doc");
        let arguments = [OsString::from("-o"), output.clone().into()];
        let finalize = merge_lock(&parts_root(&output).unwrap()).unwrap();

        let first = lock_shared_output(&arguments).unwrap();
        let second = lock_shared_output(&arguments).unwrap();
        assert!(finalize.try_lock().is_err());
        drop((first, second));
        // Waits, because a child that another test forks holds a copy of the
        // released locks until it execs.
        finalize.lock().unwrap();
    }

    #[test]
    fn an_output_named_in_a_response_file_holds_off_finalize() {
        let target = tempfile::tempdir().unwrap();
        let output = target.path().join("doc");
        let response_file =
            write_response_file(target.path(), &["-o".into(), output.clone().into()]).unwrap();
        let finalize = merge_lock(&parts_root(&output).unwrap()).unwrap();

        let run = lock_shared_output(&[response_file]).unwrap();
        assert!(finalize.try_lock().is_err());
        drop(run);
        // Waits for the same reason as above.
        finalize.lock().unwrap();
    }

    #[test]
    fn a_response_file_cannot_carry_an_argument_with_a_line_ending() {
        let directory = tempfile::tempdir().unwrap();

        for argument in ["one\ntwo", "one\r"] {
            assert!(write_response_file(directory.path(), &[argument.into()]).is_err());
        }
    }

    #[test]
    fn a_literal_at_value_from_a_response_file_is_not_read_again() {
        let target = tempfile::tempdir().unwrap();
        let arguments = [
            OsString::from("--html-in-header"),
            "@no-such-file.html".into(),
            "-o".into(),
            target.path().join("doc").into(),
        ];

        assert!(lock_expanded_output(&arguments).is_some());
    }

    #[test]
    fn doctests_do_not_hold_off_finalize() {
        let target = tempfile::tempdir().unwrap();
        let arguments = [
            OsString::from("--test"),
            "-o".into(),
            target.path().join("doc").into(),
        ];

        assert!(lock_shared_output(&arguments).is_none());
    }

    #[test]
    fn finalize_keeps_only_shared_output_arguments() {
        let arguments = vec![
            "--crate-name".into(),
            "widget".into(),
            "--resource-suffix=abc".into(),
            "--extend-css".into(),
            "theme.css".into(),
            "src/lib.rs".into(),
        ];
        assert_eq!(
            finalize_arguments(&arguments),
            vec![
                OsString::from("--resource-suffix=abc"),
                OsString::from("--extend-css"),
                OsString::from("theme.css"),
            ]
        );
    }
}
