//! The server side of a build server: one offered compilation per process.
//!
//! `mbx build-server` is started by a client over SSH and speaks the protocol
//! on its standard streams. Standard output carries nothing but protocol
//! messages; anything for a person goes to standard error.

use super::{
    Execute, Finished, Message, Offer, PROTOCOL, RUST_SRC, Watch, Watched, artifact_path,
    builds_std, compiler_version, is_toolchain_compiler, never_waiting, read_message,
    target_library, target_of, with_heartbeat, write_message, write_message_from,
};
use crate::config::Config;
use crate::scheduler::{Admission, Demand};
use jdx_err::{Result, WrapErr, bail, ensure, err};
use mbx_cache_core::CacheDigest;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// How long a successful sandbox probe is trusted.
const SANDBOX_PROBE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How stale an input's access time may be before a use sets it again.
/// Eviction goes by it, least recently used first, so it must tell an input
/// used this hour from one used this morning; setting it on every use would
/// cost a write per input per compilation.
const USE_STAMP_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How long a client that holds a slot here may send nothing before its
/// compiler starts. A client that is listing its inputs or sending them
/// says so every few seconds; one that is silent this long has stopped, and
/// the slot is worth more to the next compilation.
const CLIENT_QUIET_FOR: Duration = Duration::from_secs(60);
/// System directories a compiler and the proc macros it loads may need. The
/// rest of the server's filesystem is not visible in the sandbox.
const SYSTEM_DIRECTORIES: [&str; 7] = ["usr", "bin", "sbin", "lib", "lib64", "lib32", "etc"];

/// Serve one compilation on standard input and output, then keep the inputs
/// under `input_budget` (`gc.build_server_max_size`).
pub(crate) fn serve(config: &Config, input_budget: Option<u64>) -> Result<ExitCode> {
    let state = super::inputs::state_dir(&config.cache_dir);
    std::fs::create_dir_all(&state)?;
    if let Err(error) = keep_other_accounts_out(&state) {
        log::warn!(
            "other accounts may be able to read what clients send to {}: {error}",
            state.display()
        );
    }
    // A private handle, so the thread that later watches for the client going
    // away shares no buffer with the reader below.
    let input = std::fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    // How long the client may be silent. Nothing limits it until it holds
    // a slot here.
    let patience = Watch::new();
    let mut reader = BufReader::new(Watched {
        inner: input.try_clone()?,
        watch: patience.clone(),
    });
    // A handle of its own here too: a second thread writes to it while a
    // compiler runs, which a lock on standard output could not be sent to.
    //
    // A client that has stopped takes nothing either, and a write to it
    // would wait for as long as it stays that way, slot and all. So a write
    // never waits: only the limit below does.
    let output = never_waiting(std::fs::File::from(
        std::io::stdout().as_fd().try_clone_to_owned()?,
    ))?;
    let taking = Watch::new();
    taking.each_wait_within(CLIENT_QUIET_FOR);
    let mut writer = BufWriter::new(Watched {
        inner: output,
        watch: taking.clone(),
    });

    let (Message::Hello { protocol, .. }, _) = read_message(&mut reader)? else {
        bail!("the client did not start with a hello");
    };
    write_message(
        &mut writer,
        &Message::Hello {
            protocol: PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
        },
        &[],
    )?;
    if protocol != PROTOCOL {
        // The client reads the hello above and reports the mismatch itself.
        return Ok(ExitCode::SUCCESS);
    }
    let (Message::Offer(offer), _) = read_message(&mut reader)? else {
        bail!("the client did not send an offer");
    };
    let refusal = admissible(toolchain_for(&offer, &state), || sandbox_available(&state));
    let toolchain = match refusal {
        Ok(toolchain) => toolchain,
        Err(Refusal { reason, target }) => {
            write_message(&mut writer, &Message::Refused { reason, target }, &[])?;
            return Ok(ExitCode::SUCCESS);
        }
    };

    let arguments: Vec<OsString> = offer.arguments.iter().map(OsString::from).collect();
    let demand = Demand::new(&offer.crate_name, false)
        .with_compiler_execution(&arguments, None, false, false);
    // Asked once and never queued: a client that is told "busy" keeps its
    // place in its own machine's queue, which is where waiting belongs.
    let permit = match crate::scheduler::pool() {
        Some(pool) => match pool.admit_or_spill(&demand, &mut |_| Some(())) {
            Admission::Local(permit) => permit,
            Admission::Spilled(()) => {
                write_message(&mut writer, &Message::Busy, &[])?;
                return Ok(ExitCode::SUCCESS);
            }
        },
        None => None,
    };
    write_message(&mut writer, &Message::Accepted, &[])?;
    // A client that dies closes the connection, and the read that is waiting
    // for it fails. One that is alive and has stopped does not, and would
    // keep the slot for as long as it stays that way. So from here until the
    // compiler can start, a read waits only so long, and running out is an
    // error like any other: what was half received is removed on the way out.
    patience.quiet_for(CLIENT_QUIET_FOR);
    let outcome = (|| {
        let execute = loop {
            match read_message(&mut reader)? {
                // Still listing what the compilation reads.
                (Message::Alive, _) => {}
                (Message::Execute(execute), _) => break execute,
                _ => bail!("the client did not send the compilation it offered"),
            }
        };
        Job {
            offer: &offer,
            execute: &execute,
            toolchain: &toolchain,
            state: &state,
            patience: &patience,
            taking: &taking,
        }
        .run(&mut reader, &mut writer, input)
    })();
    drop(permit);
    let outcome = outcome.map_err(|error| {
        let stopped = if taking.expired() {
            "took"
        } else if patience.expired() {
            "sent"
        } else {
            return error;
        };
        err!(
            "the client {stopped} nothing for {} seconds",
            CLIENT_QUIET_FOR.as_secs()
        )
    });
    let code = match outcome {
        Ok(status) => {
            crate::scheduler::record_compiler_memory(&demand, &status);
            ExitCode::SUCCESS
        }
        Err(error) => {
            // Best effort: the usual cause is that the client has gone. One
            // that takes nothing is not waited for again, here or when the
            // writer is dropped with what it still holds.
            if taking.expired() {
                eprintln!("mbx build-server: {error:#}");
            }
            let reason = format!("{error:#}");
            let _ = write_message(&mut writer, &Message::Failed { reason }, &[]);
            ExitCode::FAILURE
        }
    };
    // After the client has its answer, and after a failure too: a compilation
    // that failed may still have received inputs.
    let pruned = super::inputs::prune(&state, input_budget);
    if let Some(pruned) = pruned.as_ref().filter(|pruned| pruned.unlisted == 0) {
        // Named to other accounts on this disk: a machine that only serves
        // never runs `mbx gc`, which would otherwise. Only a size it saw
        // whole: a partial one would hide the store.
        super::inputs::record_holding(&state, pruned.remaining_bytes);
    }
    if let Some(pruned) = pruned
        && pruned.removed_bytes > 0
    {
        // Counted as `mbx gc` counts what it collects here.
        crate::savings::record_quietly(
            &config.store_dir(),
            &crate::savings::Delta {
                freed_target_bytes: pruned.removed_bytes,
                auto_pruned_bytes: pruned.removed_bytes,
                ..crate::savings::Delta::default()
            },
        );
    }
    Ok(code)
}

/// A toolchain on this machine that is the client's compiler.
struct Toolchain {
    /// Where it is here.
    server: PathBuf,
    /// Where the client's command line expects it.
    client: PathBuf,
    /// It has the standard library's sources and the client's does not.
    hide_rust_src: bool,
}

/// The toolchain to compile with, or why not: the toolchain lookup's answer,
/// unless the sandbox cannot be used. A missing sandbox refuses every target,
/// so it is what the client hears even when this target is missing too.
fn admissible(
    toolchain: Result<Toolchain, Refusal>,
    sandbox: impl FnOnce() -> Result<(), String>,
) -> Result<Toolchain, Refusal> {
    let refused = |reason| Refusal {
        reason,
        target: false,
    };
    match toolchain {
        Ok(toolchain) => sandbox().map_err(refused).map(|()| toolchain),
        Err(refusal) if refusal.target => match sandbox() {
            Ok(()) => Err(refusal),
            Err(reason) => Err(refused(reason)),
        },
        Err(refusal) => Err(refusal),
    }
}

/// Why a server will not take a compilation.
#[derive(Debug)]
struct Refusal {
    reason: String,
    /// Only for the compilation's target: the compiler is here, and takes
    /// compilations for other targets.
    target: bool,
}

impl From<String> for Refusal {
    fn from(reason: String) -> Self {
        Self {
            reason,
            target: false,
        }
    }
}

/// Find the client's compiler here: at the same path, or as any installed
/// rustup toolchain that reports the same version, commit and host.
fn toolchain_for(offer: &Offer, state: &Path) -> Result<Toolchain, Refusal> {
    let client = offer
        .rustc
        .parent()
        .and_then(Path::parent)
        .filter(|root| root.is_absolute() && root.parent().is_some())
        .ok_or_else(|| format!("{} is not inside a toolchain", offer.rustc.display()))?;
    // What is run to ask a version is the same two names under each
    // toolchain here, and this runs outside the sandbox. So they are exactly
    // these, and nothing in the path climbs out of where it says it is.
    let program = Path::new("bin/rustc");
    if !is_toolchain_compiler(&offer.rustc) {
        return Err(format!(
            "{} is not the `bin/rustc` of a toolchain",
            offer.rustc.display()
        )
        .into());
    }
    let mut candidates = vec![client.to_path_buf()];
    let rustup = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".rustup")));
    if let Some(rustup) = rustup
        && let Ok(entries) = std::fs::read_dir(rustup.join("toolchains"))
    {
        let mut installed: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        installed.sort();
        candidates.extend(installed);
    }
    // A toolchain of the right version without the standard library for the
    // client's target cannot compile for it: its compiler fails at once on a
    // missing `core` or `std`, and the client compiles again itself. A
    // client that would take a refusal for this target as one for the whole
    // compiler is left to that, as before; so is a compilation that brings
    // its own `core` and `std` (Cargo's `-Zbuild-std` passes them as
    // `noprelude` externs, among other modifiers: `noprelude,nounused:core=`).
    let target = target_of(&offer.arguments)
        .filter(|_| offer.target_refusals && !builds_std(&offer.arguments));
    let library = target.and_then(target_library);
    let mut lacks_sources = false;
    let mut lacks_target = false;
    for candidate in candidates {
        let Some(verbose) = verbose_version(&candidate.join(program), state) else {
            continue;
        };
        let host = verbose
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .map(str::trim);
        if compiler_version(&verbose) != offer.compiler || host != Some(offer.host.as_str()) {
            continue;
        }
        let has_sources = candidate.join(RUST_SRC).is_dir();
        if offer.rust_src && !has_sources {
            lacks_sources = true;
            continue;
        }
        if library
            .as_ref()
            .is_some_and(|library| !candidate.join(library).is_dir())
        {
            lacks_target = true;
            continue;
        }
        return Ok(Toolchain {
            server: candidate,
            client: client.to_path_buf(),
            hide_rust_src: has_sources && !offer.rust_src,
        });
    }
    if lacks_target && let Some(target) = target {
        return Err(Refusal {
            reason: format!(
                "the toolchain for `{}` there has no standard library for `{target}`; run `rustup target add {target}` for it there",
                offer.compiler
            ),
            target: true,
        });
    }
    Err(if lacks_sources {
        format!(
            "the toolchain for `{}` there has no `rust-src` component and this machine's has; run `rustup component add rust-src` for it there",
            offer.compiler
        )
    } else {
        format!(
            "no Rust toolchain installed there is `{}` for {}",
            offer.compiler, offer.host
        )
    }
    .into())
}

/// `rustc -vV` for a compiler here, remembered for as long as its file is
/// unchanged, since every offer asks.
fn verbose_version(rustc: &Path, state: &Path) -> Option<String> {
    let metadata = std::fs::metadata(rustc).ok()?;
    let key = blake3::hash(
        format!(
            "{}\0{}\0{}\0{}",
            rustc.display(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec()
        )
        .as_bytes(),
    )
    .to_hex();
    let cached = state.join("toolchains").join(key.as_str());
    if let Ok(verbose) = std::fs::read_to_string(&cached) {
        return Some(verbose);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let output = loop {
        match Command::new(rustc)
            .arg("-vV")
            .env_remove("RUSTUP_TOOLCHAIN")
            .stdin(Stdio::null())
            .output()
        {
            Ok(output) => break output,
            // Linux refuses to run a file open for writing, and a sibling test
            // thread that forks while a test writes its compiler script holds
            // that descriptor until its own exec.
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    };
    if !output.status.success() {
        return None;
    }
    let verbose = String::from_utf8(output.stdout).ok()?;
    let _ = write_atomically(&cached, verbose.as_bytes());
    Some(verbose)
}

/// Whether bubblewrap can build a sandbox here, probed at most once a day.
fn sandbox_available(state: &Path) -> Result<(), String> {
    let stamp = state.join("sandbox-ok");
    if age_of(&stamp).is_some_and(|age| age < SANDBOX_PROBE_TTL) {
        return Ok(());
    }
    // By its full path: inside the sandbox there is no `PATH` to find it
    // with, as there is none for the compiler, which is run by path too.
    let nothing = std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|directory| directory.join("true"))
                .find(|program| program.is_absolute() && program.is_file())
        })
        .unwrap_or_else(|| PathBuf::from("/usr/bin/true"));
    let probe = Command::new("bwrap")
        .args(["--unshare-pid", "--die-with-parent", "--clearenv"])
        .args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"])
        .arg(nothing)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("bubblewrap (`bwrap`) could not be run there: {error}"))?;
    if !probe.status.success() {
        return Err(format!(
            "bubblewrap cannot create a sandbox there: {}",
            String::from_utf8_lossy(&probe.stderr).trim()
        ));
    }
    let _ = write_atomically(&stamp, b"");
    Ok(())
}

struct Job<'a> {
    offer: &'a Offer,
    execute: &'a Execute,
    toolchain: &'a Toolchain,
    state: &'a Path,
    patience: &'a Watch,
    /// The limit on the client taking what is written to it.
    taking: &'a Watch,
}

impl Job<'_> {
    fn run(
        &self,
        reader: &mut impl Read,
        writer: &mut (impl Write + Send),
        input: std::fs::File,
    ) -> Result<std::process::ExitStatus> {
        let execute = self.execute;
        validate(execute)?;
        // A client that takes nothing is not listened to either: one that
        // went on sending inputs would otherwise keep the slot for as long
        // as it had any to send.
        let reader = &mut WhileTaking {
            inner: reader,
            taking: self.taking,
        };
        let work_root = super::inputs::work_dir(self.state);
        std::fs::create_dir_all(&work_root)?;
        let work = tempfile::Builder::new()
            .prefix("job-")
            .tempdir_in(&work_root)?;
        // Resolved, so that a path under it that resolves to anything but
        // itself has a link in it the compiler made.
        let work_path = work.path().canonicalize()?;
        // Dropped before `work` removes the directory.
        let _live = super::inputs::hold(&work_path)?;
        let store = InputStore::new(super::inputs::inputs_dir(self.state), &work_path)?;
        let sandbox = Sandbox {
            roots: &execute.roots,
            work: &work_path,
            writable: execute
                .outputs
                .iter()
                .filter_map(|path| path.parent())
                .collect(),
        };
        let outputs: HashSet<&Path> = execute.outputs.iter().map(PathBuf::as_path).collect();
        let mut sent = HashSet::new();

        // From here until everything is sent the client hears from this
        // process every few seconds, whatever it is busy with: looking up
        // and taking in inputs, laying out the sandbox, waiting for the
        // compiler, or reading what it wrote. The lock is held only while a
        // message is being written, when the client is hearing that.
        let ran = with_heartbeat(writer, |writer| -> Result<_> {
            let lock = || writer.lock().unwrap_or_else(|poison| poison.into_inner());
            let receiving = Instant::now();
            let mut asked = HashSet::new();
            let mut missing = Vec::new();
            for file in &execute.files {
                ensure!(
                    file.digest.validate().is_ok() && file.digest.algorithm == "blake3",
                    "an input has a malformed digest"
                );
                if asked.insert(&file.digest.hash) && !store.claim(&file.digest) {
                    missing.push(file.digest.clone());
                }
            }
            write_message(
                &mut **lock(),
                &Message::Missing {
                    digests: missing.clone(),
                },
                &[],
            )?;
            for expected in &missing {
                let (Message::Blob { digest }, length) = read_message(reader)? else {
                    bail!("the client sent something other than a requested input");
                };
                ensure!(
                    &digest == expected && length == digest.size,
                    "the client sent an input that was not requested"
                );
                store.receive(&digest, &mut reader.take(length))?;
            }
            let receive_ns = elapsed_ns(receiving);
            self.patience.unlimited();

            let preparing = Instant::now();
            sandbox.populate(execute, &store)?;
            let prepare_ns = elapsed_ns(preparing);

            let compiling = Instant::now();
            let cpu_before = crate::scheduler::child_cpu_time();
            let mut command = sandbox.command(self.toolchain, &execute.environment)?;
            command
                .arg("--chdir")
                .arg(&execute.working_dir)
                .arg("--")
                .arg(&self.offer.rustc)
                .args(&self.offer.arguments)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = Running::start(&mut command).wrap_err("failed to start bubblewrap")?;
            child.kill_when_gone(input, self.taking.clone());
            let mut output = child.0.stdout.take().expect("stdout is piped");
            let captured = std::thread::spawn(move || {
                let mut bytes = Vec::new();
                let _ = output.read_to_end(&mut bytes);
                bytes
            });

            // An announced artifact must be on the client before the
            // client's Cargo hears of it, because Cargo starts the crates
            // that read it at once. So the file goes first and the
            // announcement after. Before the first of them goes the
            // dependency information, which rustc has written by then: it
            // says which environment variables the crate read, and the
            // client checks that before it lets Cargo use anything.
            let mut errors = BufReader::new(child.0.stderr.take().expect("stderr is piped"));
            let mut line = Vec::new();
            loop {
                line.clear();
                if errors.read_until(b'\n', &mut line)? == 0 {
                    break;
                }
                let mut ready = Vec::new();
                if let Some(artifact) = artifact_path(line.trim_ascii_end())
                    && let Some(expected) = outputs.get(artifact.as_path())
                {
                    let dependency_info = execute
                        .outputs
                        .iter()
                        .map(PathBuf::as_path)
                        .filter(|path| path.extension().is_some_and(|kind| kind == "d"));
                    for path in dependency_info.chain([*expected]) {
                        if sent.contains(path) || (path != *expected && !sandbox.holds(path)) {
                            continue;
                        }
                        sent.insert(path);
                        ready.push(Output::read(&sandbox, path)?);
                    }
                }
                {
                    let mut writer = lock();
                    for output in &mut ready {
                        output.send(&mut **writer)?;
                    }
                    write_message(&mut **writer, &Message::Stderr, &line)?;
                }
                for output in &mut ready {
                    output.keep(&store);
                }
            }
            let status = child.finish()?;
            let stdout = captured.join().unwrap_or_default();
            let compile_ns = elapsed_ns(compiling);
            let cpu_ns = crate::scheduler::child_cpu_time()
                .zip(cpu_before)
                .map_or(0, |(after, before)| {
                    after.saturating_sub(before).as_nanos() as u64
                });
            if status.success() {
                for expected in &execute.outputs {
                    if !sent.contains(expected.as_path()) && sandbox.holds(expected) {
                        let mut output = Output::read(&sandbox, expected)?;
                        output.send(&mut **lock())?;
                        output.keep(&store);
                    }
                }
            }
            Ok((
                status,
                stdout,
                Finished {
                    code: status.code(),
                    cpu_ns,
                    receive_ns,
                    prepare_ns,
                    compile_ns,
                },
            ))
        });
        super::inputs::record_added(self.state, store.added());
        let (status, stdout, finished) = ran?;
        write_message(writer, &Message::Exit(finished), &stdout)?;
        Ok(status)
    }
}

/// A file the compiler wrote, opened and hashed.
///
/// One handle for everything: what is hashed is what is sent and what is
/// kept, whatever the compiler does to the name meanwhile.
struct Output<'a> {
    path: &'a Path,
    file: std::fs::File,
    digest: CacheDigest,
    mode: u32,
}

impl<'a> Output<'a> {
    fn read(sandbox: &Sandbox<'_>, path: &'a Path) -> Result<Self> {
        let mut file = sandbox.open_output(path)?;
        let mode = file.metadata()?.permissions().mode() & 0o777;
        let mut hasher = blake3::Hasher::new();
        let size = std::io::copy(&mut file, &mut hasher)?;
        Ok(Self {
            path,
            file,
            digest: CacheDigest {
                algorithm: "blake3".into(),
                hash: hasher.finalize().to_hex().to_string(),
                size,
            },
            mode,
        })
    }

    fn send(&mut self, writer: &mut impl Write) -> Result<()> {
        self.file.rewind()?;
        write_message_from(
            writer,
            &Message::File {
                path: self.path.to_path_buf(),
                digest: self.digest.clone(),
                mode: self.mode,
            },
            &mut self.file,
            self.digest.size,
        )?;
        Ok(())
    }

    /// Crates compiled here later read this metadata; keeping it saves the
    /// client sending back what this machine just produced.
    fn keep(&mut self, store: &InputStore) {
        if self
            .path
            .extension()
            .is_some_and(|extension| extension == "rmeta")
            && self.file.rewind().is_ok()
        {
            store.adopt(&self.digest, &mut self.file);
        }
    }
}

/// Open `path` under `root` for reading in one system call that refuses a
/// symbolic link anywhere on the way and anything that leads out of `root`.
fn open_beneath(root: &Path, path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    /// `struct open_how`, as `openat2(2)` defines it.
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    const RESOLVE_NO_SYMLINKS: u64 = 0x04;
    const RESOLVE_BENEATH: u64 = 0x08;
    let root = std::fs::File::open(root)?;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::other("a path holds a NUL byte"))?;
    let how = OpenHow {
        // Not blocking, so a pipe left in an output's place cannot hold
        // this process up.
        flags: (libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH,
    };
    // SAFETY: the path is a NUL-terminated string and `how` a structure of
    // the stated size, both alive for the call; the kernel writes to neither.
    let descriptor = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            path.as_ptr(),
            &raw const how,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the kernel just returned this descriptor and nothing else
    // owns it.
    Ok(unsafe { std::fs::File::from_raw_fd(descriptor as std::os::fd::RawFd) })
}

/// Reject a request that could make the sandbox touch anything but itself.
fn validate(execute: &Execute) -> Result<()> {
    fn plain(path: &Path) -> bool {
        path.is_absolute()
            && path
                .components()
                .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
    }
    ensure!(
        !execute.roots.is_empty() && execute.roots.len() <= 16_384,
        "the request names no directories, or too many"
    );
    for (index, root) in execute.roots.iter().enumerate() {
        ensure!(
            plain(root) && root.parent().is_some(),
            "a directory in the request is not a plain absolute path"
        );
        ensure!(
            execute
                .roots
                .iter()
                .enumerate()
                .all(|(other, path)| other == index || !root.starts_with(path)),
            "directories in the request overlap"
        );
    }
    let inside =
        |path: &Path| plain(path) && execute.roots.iter().any(|root| path.starts_with(root));
    ensure!(
        inside(&execute.working_dir)
            && execute.directories.iter().all(|path| inside(path))
            && execute.outputs.iter().all(|path| inside(path))
            && execute.files.iter().all(|file| inside(&file.path))
            && execute.symlinks.iter().all(|(path, _)| inside(path)),
        "the request names a path outside its directories"
    );
    // The links are made one after another, so one named through another would
    // be made wherever that one leads, which can be outside the sandbox.
    // Everything else is in place before the first link is.
    let links: HashSet<&Path> = execute
        .symlinks
        .iter()
        .map(|(path, _)| path.as_path())
        .collect();
    ensure!(
        links
            .iter()
            .all(|path| path.ancestors().skip(1).all(|above| !links.contains(above))),
        "the request names a link through another link"
    );
    Ok(())
}

/// Have bubblewrap set these variables for the compiler.
///
/// They go through a file only bubblewrap is given, because every user of this
/// machine can read a command line. bubblewrap closes it before it starts the
/// compiler.
fn pass_environment(command: &mut Command, environment: &[(String, String)]) -> Result<()> {
    use std::os::fd::FromRawFd;

    let mut arguments = Vec::new();
    for argument in environment
        .iter()
        .flat_map(|(name, value)| ["--setenv", name, value])
    {
        // One would end the argument, and what follows it would be an option
        // to bubblewrap.
        ensure!(
            !argument.contains('\0'),
            "a variable in the request contains a NUL byte"
        );
        arguments.extend_from_slice(argument.as_bytes());
        arguments.push(0);
    }
    if arguments.is_empty() {
        return Ok(());
    }
    // Not `libc::memfd_create`: glibc has that only since 2.27, and the release
    // binaries are linked against an older one.
    // SAFETY: the name is a NUL-terminated string that lives for the call.
    let descriptor = unsafe {
        libc::syscall(
            libc::SYS_memfd_create,
            c"mbx-environment".as_ptr(),
            libc::MFD_CLOEXEC,
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error())
            .wrap_err("failed to create a file for the compiler's environment");
    }
    // SAFETY: the kernel just returned this descriptor and nothing else owns
    // it.
    let mut file = unsafe { std::fs::File::from_raw_fd(descriptor as std::os::fd::RawFd) };
    file.write_all(&arguments)?;
    command.arg("--args").arg(descriptor.to_string());
    // Rewound for each start, since bubblewrap reads through this same offset.
    // SAFETY: both calls are async-signal-safe and take no pointers here. The
    // closure owns the file, so the descriptor is open for as long as the
    // command can be started.
    unsafe {
        command.pre_exec(move || {
            if libc::lseek(file.as_raw_fd(), 0, libc::SEEK_SET) < 0
                || libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

/// The directory tree a compilation sees in place of the client's own.
///
/// The compiler can write only where its outputs go. Everything else is
/// mounted read-only, because the files there are links to the input store
/// and belong to every later compilation that reads the same content.
struct Sandbox<'a> {
    roots: &'a [PathBuf],
    /// Resolved: no part of it is a link.
    work: &'a Path,
    /// The client directories the compiler writes its outputs into.
    writable: HashSet<&'a Path>,
}

impl Sandbox<'_> {
    fn root(&self, index: usize) -> PathBuf {
        self.work.join(format!("r{index}"))
    }

    /// Where a client path really is on this machine.
    fn locate(&self, path: &Path) -> Result<PathBuf> {
        self.roots
            .iter()
            .enumerate()
            .find_map(|(index, root)| {
                path.strip_prefix(root)
                    .ok()
                    .map(|rest| self.root(index).join(rest))
            })
            .ok_or_else(|| err!("{} is outside the request's directories", path.display()))
    }

    fn is_writable(&self, path: &Path) -> bool {
        self.writable
            .iter()
            .any(|directory| path.starts_with(directory))
    }

    /// Whether the compiler left a file at an output's path.
    fn holds(&self, path: &Path) -> bool {
        self.locate(path)
            .and_then(|real| Ok(std::fs::symlink_metadata(real)?))
            .is_ok_and(|metadata| metadata.is_file())
    }

    /// Open an output the compiler wrote, and nothing else.
    ///
    /// The compiler and the proc macros it loads control the directory this
    /// is in. A link there, to a file of this machine's that the sandbox
    /// never showed them, would otherwise be read here and sent to the
    /// client. So no part of the path may be a link, and the thing opened
    /// must be an ordinary file.
    fn open_output(&self, path: &Path) -> Result<std::fs::File> {
        let real = self.locate(path)?;
        let inside = real
            .strip_prefix(self.work)
            .expect("a located path is under the sandbox");
        let file = match open_beneath(self.work, inside) {
            Ok(file) => file,
            // A kernel before 5.6, or a container that filters the call.
            // The directory an output is in is a mount of its own, which
            // the compiler cannot move or replace, and everything above it
            // is read-only to the compiler. So checking the directory and
            // then refusing a link as the last step is sound as well; it is
            // only not a single question to the kernel.
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) => {
                let directory = real.parent().expect("a located path has a parent");
                ensure!(
                    std::fs::canonicalize(directory)? == directory,
                    "the directory of {} was replaced by a link",
                    path.display()
                );
                std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&real)
                    .wrap_err_with(|| format!("{} could not be opened as a file", path.display()))?
            }
            Err(error) => {
                return Err(error)
                    .wrap_err_with(|| format!("{} could not be opened as a file", path.display()));
            }
        };
        ensure!(
            file.metadata()?.is_file(),
            "{} is not an ordinary file",
            path.display()
        );
        Ok(file)
    }

    fn populate(&self, execute: &Execute, store: &InputStore) -> Result<()> {
        let mut made = HashSet::new();
        let mut directory = |path: &Path| -> Result<()> {
            if made.insert(path.to_path_buf()) {
                std::fs::create_dir_all(path)?;
            }
            Ok(())
        };
        for index in 0..self.roots.len() {
            directory(&self.root(index))?;
        }
        for path in execute.directories.iter().chain([&execute.working_dir]) {
            directory(&self.locate(path)?)?;
        }
        for path in &execute.outputs {
            let real = self.locate(path)?;
            directory(real.parent().expect("a located path has a parent"))?;
        }
        for file in &execute.files {
            let real = self.locate(&file.path)?;
            directory(real.parent().expect("a located path has a parent"))?;
            let stored = store.path_for(&file.digest, file.executable)?;
            // A link costs nothing, and where the compiler cannot write it
            // cannot change the stored file through one. Where it can write
            // it gets a copy of its own. A copy also covers the rare
            // filesystem limit on links to one file.
            if self.is_writable(&file.path) || std::fs::hard_link(&stored, &real).is_err() {
                std::fs::copy(&stored, &real).wrap_err_with(|| {
                    format!("failed to place {} in the sandbox", file.path.display())
                })?;
            }
        }
        for (path, target) in &execute.symlinks {
            let real = self.locate(path)?;
            directory(real.parent().expect("a located path has a parent"))?;
            std::os::unix::fs::symlink(target, &real)?;
        }
        Ok(())
    }

    /// bubblewrap, set up to show the system, the toolchain at the client's
    /// path, and this sandbox in place of each of the client's directories.
    ///
    /// The client's environment is given to the compiler inside the sandbox
    /// and to nothing else. bubblewrap itself is found and started with this
    /// machine's own, so no `PATH` or loader setting a client sends decides
    /// what runs here outside the sandbox.
    fn command(&self, toolchain: &Toolchain, environment: &[(String, String)]) -> Result<Command> {
        let mut command = Command::new("bwrap");
        command.args(["--unshare-pid", "--die-with-parent", "--clearenv"]);
        pass_environment(&mut command, environment)?;
        for name in SYSTEM_DIRECTORIES {
            let path = Path::new("/").join(name);
            if let Ok(target) = std::fs::read_link(&path) {
                command.arg("--symlink").arg(target).arg(&path);
            } else if path.is_dir() {
                command.arg("--ro-bind").arg(&path).arg(&path);
            }
        }
        command.args(["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"]);
        // Outer directories first, so one bound inside another is not hidden
        // by it.
        let mut binds: Vec<(PathBuf, PathBuf, bool)> = self
            .roots
            .iter()
            .enumerate()
            .map(|(index, root)| (root.clone(), self.root(index), true))
            .collect();
        binds.push((toolchain.client.clone(), toolchain.server.clone(), true));
        for path in &self.writable {
            binds.push((path.to_path_buf(), self.locate(path)?, false));
        }
        // Stable, so the writable view of a whole root follows that root.
        binds.sort_by_key(|(destination, ..)| destination.components().count());
        for (destination, source, read_only) in binds {
            command
                .arg(if read_only { "--ro-bind" } else { "--bind" })
                .arg(source)
                .arg(destination);
        }
        if toolchain.hide_rust_src {
            command.arg("--tmpfs").arg(
                toolchain
                    .client
                    .join(RUST_SRC)
                    .parent()
                    .expect("has a parent"),
            );
        }
        Ok(command)
    }
}

/// Close `directory` to accounts it is not shared with. The inputs below it are
/// clients' sources, in files anyone who reaches them can read, and a server
/// set up by an earlier mbx left the way to them open.
///
/// Accounts that share a cache through a group need to write there, so a group
/// that cannot is not one of those and loses its access too. A directory
/// another account made is that account's to close, and a link another account
/// made could lead to any directory of this one's.
fn keep_other_accounts_out(directory: &Path) -> std::io::Result<()> {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    let account = unsafe { libc::geteuid() };
    if std::fs::symlink_metadata(directory)?.uid() != account {
        return Ok(());
    }
    // One handle to look and to change, so both are about one directory.
    let directory = std::fs::File::open(directory)?;
    let metadata = directory.metadata()?;
    let mode = metadata.permissions().mode() & 0o7777;
    let closed = if mode & 0o020 == 0 {
        mode & !0o077
    } else {
        mode & !0o007
    };
    if closed == mode || metadata.uid() != account {
        return Ok(());
    }
    directory.set_permissions(std::fs::Permissions::from_mode(closed))
}

/// Inputs clients have sent, named by content.
///
/// Its own directory rather than the build cache's store: these are sources
/// and dependency metadata no cached result refers to, and they are linked
/// into sandboxes, so they must be on the sandboxes' filesystem and stay
/// read-only.
///
/// A compilation claims every input it uses: it links each one into a
/// directory of its own, beside its sandbox, before it relies on it, and lays
/// out the sandbox from those links. Collection can then evict any input at
/// any time (see [`super::inputs`]): it removes only the store's name, and
/// the compilation keeps its own until its directory is removed.
struct InputStore {
    root: PathBuf,
    /// This compilation's links to what it uses.
    claimed: PathBuf,
    /// Bytes this compilation added to the store.
    added: AtomicU64,
}

impl InputStore {
    /// The store at `root`, for the compilation whose work directory is
    /// `work`.
    fn new(root: PathBuf, work: &Path) -> Result<Self> {
        let claimed = work.join("claimed");
        std::fs::create_dir_all(&claimed)?;
        Ok(Self {
            root,
            claimed,
            added: AtomicU64::new(0),
        })
    }

    fn added(&self) -> u64 {
        self.added.load(Ordering::Relaxed)
    }

    fn plain_path(&self, digest: &CacheDigest) -> PathBuf {
        self.root
            .join(&digest.hash[..2])
            .join(format!("{}-{}", digest.hash, digest.size))
    }

    fn claimed_path(&self, digest: &CacheDigest) -> PathBuf {
        self.claimed
            .join(format!("{}-{}", digest.hash, digest.size))
    }

    /// Claim the input if it is here, and say whether it is. Using it counts
    /// as a use, recorded at most once per [`USE_STAMP_INTERVAL`], which is
    /// what eviction goes by.
    fn claim(&self, digest: &CacheDigest) -> bool {
        let stored = self.plain_path(digest);
        let claimed = self.claimed_path(digest);
        if !link_or_copy(&stored, &claimed) {
            return false;
        }
        let Ok(metadata) = std::fs::metadata(&claimed) else {
            return false;
        };
        if metadata.len() != digest.size {
            // Damaged: the client sends it again, and receiving it replaces
            // the stored file.
            let _ = std::fs::remove_file(&claimed);
            return false;
        }
        mark_used(&stored);
        true
    }

    /// Store an input the client sent, and claim it.
    fn receive(&self, digest: &CacheDigest, source: &mut impl Read) -> Result<()> {
        self.write(digest, source, true)
    }

    fn write(&self, digest: &CacheDigest, source: &mut impl Read, claim: bool) -> Result<()> {
        let destination = self.plain_path(digest);
        let directory = destination.parent().expect("a stored path has a parent");
        std::fs::create_dir_all(directory)?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0; 1 << 16];
        let mut length = 0u64;
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            temporary.write_all(&buffer[..read])?;
            length += read as u64;
        }
        ensure!(
            length == digest.size && hasher.finalize().to_hex().as_str() == digest.hash,
            "a received input does not match its digest"
        );
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o444))?;
        // Claimed before it has a name in the store, so no collection can
        // take it from between the two.
        if claim {
            let claimed = self.claimed_path(digest);
            ensure!(
                link_or_copy(temporary.path(), &claimed),
                "a received input could not be kept for its compilation"
            );
        }
        temporary.persist(&destination)?;
        self.added.fetch_add(length, Ordering::Relaxed);
        Ok(())
    }

    /// The claimed file to link for an input. An executable input has its own
    /// copy, because the mode belongs to the file and not to the link; the
    /// store keeps that too, for later compilations.
    fn path_for(&self, digest: &CacheDigest, executable: bool) -> Result<PathBuf> {
        let plain = self.claimed_path(digest);
        if !executable {
            return Ok(plain);
        }
        let path = plain.with_extension("x");
        if path.exists() {
            return Ok(path);
        }
        let stored = self.plain_path(digest).with_extension("x");
        if link_or_copy(&stored, &path) {
            mark_used(&stored);
            return Ok(path);
        }
        let directory = stored.parent().expect("a stored path has a parent");
        let temporary = tempfile::NamedTempFile::new_in(directory)?;
        std::fs::copy(&plain, temporary.path())?;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o555))?;
        ensure!(
            link_or_copy(temporary.path(), &path),
            "an executable input could not be kept for its compilation"
        );
        if temporary.persist(&stored).is_ok() {
            self.added.fetch_add(digest.size, Ordering::Relaxed);
        }
        Ok(path)
    }

    /// Keep a file this machine just produced, best effort. It is copied and
    /// checked against its digest on the way: the compiler may still be
    /// running and able to write to the original.
    fn adopt(&self, digest: &CacheDigest, file: &mut impl Read) {
        let destination = self.plain_path(digest);
        if destination.exists() {
            return;
        }
        if let Err(error) = self.write(digest, file, false) {
            log::debug!("an output was not kept for later compilations: {error:#}");
        }
    }
}

/// Give `source` a second name at `destination`, or copy it there where a link
/// cannot be made. False when `source` is not there.
///
/// Whatever is at `destination` is whole: a copy appears there only once it
/// is complete, so one already there counts.
fn link_or_copy(source: &Path, destination: &Path) -> bool {
    match std::fs::hard_link(source, destination) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        // A filesystem's limit on links to one file, say. A copy is this
        // compilation's own all the same.
        Err(_) => copy_whole(source, destination).is_ok(),
    }
}

/// Copy `source` to `destination` under a temporary name, and give it its
/// name only once the copy is complete.
fn copy_whole(source: &Path, destination: &Path) -> Result<()> {
    let directory = destination
        .parent()
        .ok_or_else(|| err!("path has no parent"))?;
    let temporary = tempfile::NamedTempFile::new_in(directory)?;
    std::fs::copy(source, temporary.path())?;
    temporary.persist(destination)?;
    Ok(())
}

/// Record a use of a stored input, which eviction goes by, at most once per
/// [`USE_STAMP_INTERVAL`]. The stored file itself, not a compilation's name for
/// it, which may be a copy.
fn mark_used(stored: &Path) {
    let used = std::fs::metadata(stored)
        .and_then(|metadata| metadata.accessed())
        .ok()
        .and_then(|at| at.elapsed().ok());
    if used.is_none_or(|age| age > USE_STAMP_INTERVAL) {
        touch(stored);
    }
}

/// What the client sends, for as long as it takes what it is sent. Once a
/// write to it has run out of time, a heartbeat included, the next read
/// fails rather than going on receiving from a client that hears nothing.
struct WhileTaking<'a, R> {
    inner: R,
    taking: &'a Watch,
}

impl<R: Read> Read for WhileTaking<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.taking.expired() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the client stopped taking what it is sent",
            ));
        }
        self.inner.read(buffer)
    }
}

/// A sandboxed compiler that is killed when this is dropped early, or when the
/// client goes away.
struct Running(Child, Arc<Mutex<bool>>);

impl Running {
    fn start(command: &mut Command) -> std::io::Result<Self> {
        Ok(Self(command.spawn()?, Arc::new(Mutex::new(false))))
    }

    /// Kill the compiler once the client is gone: `input` closes, or
    /// `taking` says a write to it ran out of time. After its request the
    /// client sends nothing more, so the stream ending means it has exited
    /// and the result has nowhere to go. One that is alive and has stopped
    /// reading closes nothing; the write that gave up on it, a heartbeat
    /// while the compiler is quiet, is then the only sign there is.
    fn kill_when_gone(&self, mut input: std::fs::File, taking: Watch) {
        let finished = Arc::clone(&self.1);
        let process = self.0.id() as libc::pid_t;
        std::thread::spawn(move || {
            loop {
                let mut poll = libc::pollfd {
                    fd: input.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `poll` is given one initialized entry that lives
                // for the call.
                let ready = unsafe { libc::poll(&mut poll, 1, 1000) };
                let mut byte = [0];
                let gone = taking.expired()
                    || (ready > 0 && matches!(input.read(&mut byte), Ok(0) | Err(_)));
                // Held across the kill: once `finish` has marked the
                // compiler finished its process id may belong to another.
                let finished = finished.lock().unwrap_or_else(|poison| poison.into_inner());
                if *finished {
                    return;
                }
                if gone {
                    // SAFETY: `kill` takes no pointers; the process is this
                    // one's own unreaped child.
                    unsafe { libc::kill(process, libc::SIGKILL) };
                    return;
                }
                // Something other than the end: not a thing a client
                // sends, and not a reason to stop.
                if ready > 0 {
                    return;
                }
            }
        });
    }

    fn finish(&mut self) -> std::io::Result<std::process::ExitStatus> {
        *self.1.lock().unwrap_or_else(|poison| poison.into_inner()) = true;
        self.0.wait()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut finished = self.1.lock().unwrap_or_else(|poison| poison.into_inner());
        if !*finished {
            *finished = true;
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn age_of(path: &Path) -> Option<Duration> {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
}

/// Set a file's access time to now and leave its modification time alone.
fn touch(path: &Path) {
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.set_times(std::fs::FileTimes::new().set_accessed(SystemTime::now()));
    }
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let directory = path.parent().ok_or_else(|| err!("path has no parent"))?;
    std::fs::create_dir_all(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(bytes)?;
    temporary.persist(path)?;
    Ok(())
}

fn elapsed_ns(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
