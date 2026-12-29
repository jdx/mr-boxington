//! Build servers: compiles sent to another machine when this one is full.
//!
//! A compilation that would have to wait for a local scheduler slot is offered
//! to each configured server in turn. The client starts `mbx build-server` on
//! the server over SSH and speaks the protocol below on that process's
//! standard streams, one compilation per process. The server takes a permit
//! from its own machine's scheduler without waiting, so "no room" is an
//! immediate answer and the client goes on waiting locally.
//!
//! Inputs travel by content: the client lists every file the compilation may
//! read with its digest, the server names the digests it lacks, and only those
//! are sent. The server runs the compiler in a sandbox that holds exactly the
//! listed files at the client's own absolute paths, so the command line, the
//! environment and the output are what a local compilation would have had.
//!
//! Nothing here may fail a build. Every error on this path ends in the client
//! compiling locally as if no server were configured.

use mbx_cache_core::CacheDigest;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(crate) mod client;
pub(crate) mod inputs;
#[cfg(target_os = "linux")]
pub(crate) mod worker;

/// Version of the messages below. Both ends must agree exactly.
pub(crate) const PROTOCOL: u32 = 1;

/// The configured servers, comma-separated, as the session hands them to the
/// compiler wrappers. Also the environment form of the `build_servers` setting.
pub(crate) const SERVERS_ENV: &str = "MBX_BUILD_SERVERS";

/// A shell command to run instead of `ssh <server> mbx build-server`. The
/// server's name is in `MBX_BUILD_SERVER_NAME`. For tests and for transports
/// other than SSH.
pub(crate) const COMMAND_ENV: &str = "MBX_BUILD_SERVER_COMMAND";

/// The SSH client to run and any arguments to give it before mbx's own, as in
/// `ssh -F /path/to/config`, split at spaces. `ssh` when unset.
pub(crate) const SSH_ENV: &str = "MBX_BUILD_SERVER_SSH";

/// Set to `first` to offer every eligible compilation to a server before
/// asking for a local slot, rather than only once it would wait. For tests
/// and measurements, which need to know where a compilation ran; a build is
/// slower for it whenever this machine has room.
pub(crate) const OFFER_ENV: &str = "MBX_BUILD_SERVER_OFFER";

/// Largest message header accepted. A header lists every input file of one
/// compilation, which for a large workspace is a few megabytes.
const MAX_HEADER_BYTES: u32 = 256 << 20;

/// One compilation as the scheduler on the server needs to see it.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub(crate) struct Offer {
    pub(crate) crate_name: String,
    /// The compiler as the client would run it.
    pub(crate) rustc: PathBuf,
    /// The compiler's version, commit and LLVM version, as [`compiler_version`]
    /// reads them from `rustc -vV`.
    pub(crate) compiler: String,
    pub(crate) host: String,
    /// Whether the client's toolchain has the standard library's sources
    /// (the `rust-src` component). A compiler reads the sources of macros it
    /// expands and writes a different crate hash when they are missing, so
    /// the server's compiler must find them exactly when the client's would.
    pub(crate) rust_src: bool,
    pub(crate) arguments: Vec<String>,
    /// The client remembers a refusal for one target apart from one for the
    /// whole compiler. A server tells a client that does not about a missing
    /// target only by the compilation failing, as older servers do.
    #[serde(default)]
    pub(crate) target_refusals: bool,
}

/// Whether `rustc` is spelled as the compiler of a toolchain: an absolute
/// `<toolchain>/bin/rustc` with nothing in it that climbs out of where it
/// says it is. A server runs that program of each toolchain it has, outside
/// its sandbox, to find the one a client means, so it runs no other name.
pub(crate) fn is_toolchain_compiler(rustc: &Path) -> bool {
    use std::path::Component;
    rustc.is_absolute()
        && rustc.ends_with("bin/rustc")
        && rustc
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

/// Where a toolchain keeps the standard library's sources, when it has them.
pub(crate) const RUST_SRC: &str = "lib/rustlib/src/rust/library";

/// The target a compiler's command line builds for, when it names one.
/// Without `--target` a compiler builds for its host.
pub(crate) fn target_of(arguments: &[String]) -> Option<&str> {
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if argument == "--target" {
            return arguments.next().map(String::as_str);
        }
        if let Some(target) = argument.strip_prefix("--target=") {
            return Some(target);
        }
    }
    None
}

/// Whether a compiler's command line brings its own `core` and `std`, as
/// Cargo's `-Zbuild-std` passes them: as `noprelude` externs, among other
/// modifiers (`noprelude,nounused:core=…`). Such a compilation needs no
/// standard library installed for its target.
pub(crate) fn builds_std(arguments: &[String]) -> bool {
    arguments.iter().any(|argument| {
        argument
            .split_once(':')
            .is_some_and(|(modifiers, _)| modifiers.split(',').any(|one| one == "noprelude"))
    })
}

/// Where a toolchain keeps the standard library it links for `target`, when a
/// target named by its triple is installed. `None` for a target given as the
/// path of a target specification, which no toolchain holds.
// Only a server looks for another toolchain's targets, and servers are Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn target_library(target: &str) -> Option<PathBuf> {
    let triple = !target.is_empty()
        && !target.ends_with(".json")
        && target.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
        && target != "."
        && target != "..";
    triple.then(|| Path::new("lib/rustlib").join(target).join("lib"))
}

/// The lines of `rustc -vV` that say which compiler build this is.
// Only a server reads another compiler's version, and servers are Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn compiler_version(verbose: &str) -> String {
    verbose
        .lines()
        .map(str::trim)
        .filter(|line| {
            line.starts_with("rustc ")
                || line.starts_with("commit-hash:")
                || line.starts_with("commit-date:")
                || line.starts_with("LLVM version:")
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Whether a line of compiler output announces a finished artifact, and which.
pub(crate) fn artifact_path(line: &[u8]) -> Option<PathBuf> {
    #[derive(Deserialize)]
    struct Notification {
        artifact: PathBuf,
        #[allow(dead_code)]
        emit: String,
    }
    if !line.starts_with(b"{") {
        return None;
    }
    serde_json::from_slice::<Notification>(line)
        .ok()
        .map(|notification| notification.artifact)
}

/// A name for `server` that is safe in a file name and distinct per server.
pub(crate) fn server_slug(server: &str) -> String {
    let readable: String = server
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-'))
        .take(24)
        .collect();
    let hash = blake3::hash(server.as_bytes()).to_hex();
    format!("{readable}-{}", &hash[..8])
}

/// An input file at the client's path, named by content.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub(crate) struct InputFile {
    pub(crate) path: PathBuf,
    pub(crate) digest: CacheDigest,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) executable: bool,
}

/// Everything the server needs to run an accepted compilation.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub(crate) struct Execute {
    pub(crate) working_dir: PathBuf,
    pub(crate) environment: Vec<(String, String)>,
    /// Client directories the sandbox replaces. Every input and output is
    /// inside one of them.
    pub(crate) roots: Vec<PathBuf>,
    /// Directories that must exist even when no input is inside them.
    pub(crate) directories: Vec<PathBuf>,
    pub(crate) files: Vec<InputFile>,
    /// Symbolic links inside the roots, as (path, target).
    pub(crate) symlinks: Vec<(PathBuf, PathBuf)>,
    /// The files the compiler is expected to write.
    pub(crate) outputs: Vec<PathBuf>,
}

/// How a finished remote compiler run went.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub(crate) struct Finished {
    /// The compiler's exit code, or none when a signal ended it.
    pub(crate) code: Option<i32>,
    /// CPU time of the compiler's process tree.
    pub(crate) cpu_ns: u64,
    /// Receiving and storing the inputs this compilation lacked.
    pub(crate) receive_ns: u64,
    /// Building the sandbox.
    pub(crate) prepare_ns: u64,
    /// The compiler itself.
    pub(crate) compile_ns: u64,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Message {
    /// First message in each direction.
    Hello { protocol: u32, version: String },
    /// Client: may this compilation run there now?
    Offer(Offer),
    /// Server: yes, and capacity is held for it.
    Accepted,
    /// Server: not now.
    Busy,
    /// Server: never, for the stated reason (no such compiler, no sandbox).
    /// `target` when only the compilation's target is missing there.
    Refused {
        reason: String,
        #[serde(default)]
        target: bool,
    },
    /// Client: the accepted compilation's inputs and command.
    Execute(Box<Execute>),
    /// Server: the input digests it does not hold.
    Missing { digests: Vec<CacheDigest> },
    /// Client: one of those, with its bytes as the payload.
    Blob { digest: CacheDigest },
    /// Server: an output file, with its bytes as the payload.
    File {
        path: PathBuf,
        digest: CacheDigest,
        mode: u32,
    },
    /// Server: one line of the compiler's standard error, as the payload.
    Stderr,
    /// Either side: still at work. A client sends it while it lists what a
    /// compilation reads, and a server from then until the compiler exits,
    /// every few seconds, so that silence means something is wrong.
    Alive,
    /// Server: the compiler exited. The payload is its standard output.
    Exit(Finished),
    /// Server: the compilation could not be run.
    Failed { reason: String },
}

/// Write one message: header length, payload length, JSON header, payload.
pub(crate) fn write_message(
    writer: &mut impl Write,
    message: &Message,
    payload: &[u8],
) -> std::io::Result<()> {
    write_header(writer, message, payload.len() as u64)?;
    writer.write_all(payload)?;
    writer.flush()
}

/// Write a message whose payload is `length` bytes read from `source`.
pub(crate) fn write_message_from(
    writer: &mut impl Write,
    message: &Message,
    source: &mut impl Read,
    length: u64,
) -> std::io::Result<()> {
    write_header(writer, message, length)?;
    let copied = std::io::copy(&mut source.take(length), writer)?;
    if copied != length {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "a file changed size while it was being sent",
        ));
    }
    writer.flush()
}

fn write_header(writer: &mut impl Write, message: &Message, payload: u64) -> std::io::Result<()> {
    let header = serde_json::to_vec(message).map_err(std::io::Error::other)?;
    let length = u32::try_from(header.len())
        .ok()
        .filter(|length| *length <= MAX_HEADER_BYTES)
        .ok_or_else(|| std::io::Error::other("message header is too large"))?;
    writer.write_all(&length.to_be_bytes())?;
    writer.write_all(&payload.to_be_bytes())?;
    writer.write_all(&header)
}

/// Read one message's header, leaving its payload of the returned length in
/// the stream for [`read_payload`] or [`read_payload_into`].
pub(crate) fn read_message(reader: &mut impl Read) -> std::io::Result<(Message, u64)> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length);
    if length > MAX_HEADER_BYTES {
        return Err(std::io::Error::other("message header is too large"));
    }
    let mut payload = [0; 8];
    reader.read_exact(&mut payload)?;
    let mut header = vec![0; length as usize];
    reader.read_exact(&mut header)?;
    let message = serde_json::from_slice(&header).map_err(std::io::Error::other)?;
    Ok((message, u64::from_be_bytes(payload)))
}

/// Read a payload into memory. For the small ones: a diagnostic line, the
/// compiler's standard output.
pub(crate) fn read_payload(reader: &mut impl Read, length: u64) -> std::io::Result<Vec<u8>> {
    const LIMIT: u64 = 1 << 30;
    if length > LIMIT {
        return Err(std::io::Error::other("message payload is too large"));
    }
    let mut bytes = Vec::with_capacity(length as usize);
    reader.take(length).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != length {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(bytes)
}

/// Copy a payload to `sink`.
pub(crate) fn read_payload_into(
    reader: &mut impl Read,
    length: u64,
    sink: &mut impl Write,
) -> std::io::Result<()> {
    if std::io::copy(&mut reader.take(length), sink)? != length {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// How often a side that is busy says so. The other gives up on one it has
/// heard nothing from for several of these.
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(5);

pub(crate) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// How much longer the other side of a connection may make this process
/// wait.
///
/// ssh notices a machine or a network that has gone, and ends. It does not
/// notice a process that is up and has stopped: its keepalives are answered
/// by sshd whatever `mbx build-server` is doing, and a stopped client's ssh
/// goes on running. So every read and write first waits for the stream to be
/// ready, and for no longer than this allows. Nothing depends on a blocked
/// call being woken from outside, which a transport whose own child still
/// holds the pipe would not do, and a wait that runs out is an ordinary
/// error, so whatever was half done is cleaned up on the way out.
///
/// The limit is read by the thread that is waiting. The atomics are only how
/// a connection's streams and its owner share it.
#[derive(Clone)]
pub(crate) struct Watch(Arc<WatchState>);

struct WatchState {
    opened: Instant,
    /// Milliseconds after `opened`; `u64::MAX` for no limit.
    deadline_ms: AtomicU64,
    /// How far each sign of life moves the deadline on. Zero when the
    /// deadline is for something as a whole and does not move.
    sliding_ms: AtomicU64,
    /// Whether starting to wait counts as a sign of life, so that the limit
    /// is on each wait and not on the time between them.
    each_wait: AtomicBool,
    /// A wait ran out. The connection is given up, and nothing waits on it
    /// again: not another thread with something to write, and not a buffer
    /// being flushed as it is dropped.
    gave_up: AtomicBool,
}

impl Watch {
    pub(crate) fn new() -> Self {
        Self(Arc::new(WatchState {
            opened: Instant::now(),
            deadline_ms: AtomicU64::new(u64::MAX),
            sliding_ms: AtomicU64::new(0),
            each_wait: AtomicBool::new(false),
            gave_up: AtomicBool::new(false),
        }))
    }

    fn now_ms(&self) -> u64 {
        millis(self.0.opened.elapsed())
    }

    fn set(&self, deadline_ms: u64, sliding_ms: u64) {
        self.0.deadline_ms.store(deadline_ms, Ordering::Relaxed);
        self.0.sliding_ms.store(sliding_ms, Ordering::Relaxed);
        self.0.each_wait.store(false, Ordering::Relaxed);
    }

    /// Everything from now must be done within `total`.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn within(&self, total: Duration) {
        self.set(self.now_ms().saturating_add(millis(total)), 0);
    }

    /// From now, the connection may carry nothing for `limit` at a time.
    pub(crate) fn quiet_for(&self, limit: Duration) {
        self.set(self.now_ms().saturating_add(millis(limit)), millis(limit));
    }

    /// From now, each wait may take `limit`, however long it has been since
    /// the last one. For a stream this side writes when it has something to
    /// say: the limit is on the other side taking it, not on how often that is.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn each_wait_within(&self, limit: Duration) {
        self.set(u64::MAX, millis(limit));
        self.0.each_wait.store(true, Ordering::Relaxed);
    }

    /// This side is the one taking its time.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn unlimited(&self) {
        self.set(u64::MAX, 0);
    }

    fn heard(&self) {
        let sliding = self.0.sliding_ms.load(Ordering::Relaxed);
        if sliding != 0 {
            self.0
                .deadline_ms
                .store(self.now_ms().saturating_add(sliding), Ordering::Relaxed);
        }
    }

    /// `None` without a limit, and zero once it has passed.
    fn remaining(&self) -> Option<Duration> {
        let deadline = self.0.deadline_ms.load(Ordering::Relaxed);
        (deadline != u64::MAX)
            .then(|| Duration::from_millis(deadline.saturating_sub(self.now_ms())))
    }

    pub(crate) fn expired(&self) -> bool {
        // Under [`Watch::each_wait_within`] the time between two waits is
        // nobody's to count: only a wait that ran out says so.
        self.0.gave_up.load(Ordering::Relaxed)
            || (!self.0.each_wait.load(Ordering::Relaxed)
                && self.remaining().is_some_and(|left| left.is_zero()))
    }

    /// A read or a write is starting. Under [`Watch::each_wait_within`] its
    /// limit starts here, once, however many times the stream is then asked
    /// whether it is ready: one that says it is and then takes nothing must
    /// not have the limit start over each time it is asked.
    fn starting(&self) {
        if self.0.each_wait.load(Ordering::Relaxed) {
            self.heard();
        }
    }

    /// Wait until `stream` can be read or written, or fail once the limit
    /// has passed.
    #[cfg(unix)]
    fn wait(&self, stream: std::os::fd::RawFd, events: libc::c_short) -> std::io::Result<()> {
        let late = || {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the other side did not answer in the time allowed",
            )
        };
        if self.0.gave_up.load(Ordering::Relaxed) {
            return Err(late());
        }
        loop {
            let timeout = match self.remaining() {
                None => -1,
                Some(left) if left.is_zero() => {
                    self.0.gave_up.store(true, Ordering::Relaxed);
                    return Err(late());
                }
                Some(left) => i32::try_from(left.as_millis()).unwrap_or(i32::MAX).max(1),
            };
            let mut poll = libc::pollfd {
                fd: stream,
                events,
                revents: 0,
            };
            // SAFETY: `poll` is given one initialized entry that lives for
            // the call.
            let ready = unsafe { libc::poll(&mut poll, 1, timeout) };
            if ready > 0 {
                return Ok(());
            }
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

/// A stream [`Watch`] can wait on.
#[cfg(unix)]
pub(crate) trait Stream: std::os::fd::AsRawFd {}
#[cfg(unix)]
impl<T: std::os::fd::AsRawFd> Stream for T {}
#[cfg(not(unix))]
pub(crate) trait Stream {}
#[cfg(not(unix))]
impl<T> Stream for T {}

/// One of a connection's streams, held to the connection's [`Watch`].
///
/// Only where streams can be waited on with `poll`. Elsewhere a read or a
/// write waits as long as the transport lets it; build servers and their
/// clients are Linux machines today.
pub(crate) struct Watched<T> {
    pub(crate) inner: T,
    pub(crate) watch: Watch,
}

impl<T: Read + Stream> Read for Watched<T> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.watch.starting();
        #[cfg(unix)]
        self.watch.wait(self.inner.as_raw_fd(), libc::POLLIN)?;
        let count = self.inner.read(buffer)?;
        self.watch.heard();
        Ok(count)
    }
}

impl<T: Write + Stream> Write for Watched<T> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // Both ends of a connection make their stream [`never_waiting`], so
        // a write that finds no room says so and the wait is asked again,
        // within the same limit. The size is no more than a pipe takes whole
        // or not at all.
        #[cfg(unix)]
        let bytes = &bytes[..bytes.len().min(libc::PIPE_BUF)];
        self.watch.starting();
        loop {
            #[cfg(unix)]
            self.watch.wait(self.inner.as_raw_fd(), libc::POLLOUT)?;
            match self.inner.write(bytes) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(error),
                Ok(count) => {
                    self.watch.heard();
                    return Ok(count);
                }
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Make writes to `stream` fail when there is no room instead of waiting for
/// some, so that only [`Watch::wait`] ever waits and its limit always holds.
/// This end of a pipe only: the process reading the other is not affected.
pub(crate) fn never_waiting<T: Stream>(stream: T) -> std::io::Result<T> {
    #[cfg(unix)]
    {
        let descriptor = stream.as_raw_fd();
        // SAFETY: the descriptor is open, since `stream` owns it, and these
        // calls only read and set its status flags.
        let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(stream)
}

/// Run `work`, and meanwhile tell the other side every [`HEARTBEAT`] that
/// this process is still at it. `work` writes through the lock it is given.
pub(crate) fn with_heartbeat<W: Write + Send, T>(
    writer: &mut W,
    work: impl FnOnce(&Mutex<&mut W>) -> T,
) -> T {
    let writer = Mutex::new(writer);
    let done = (Mutex::new(false), Condvar::new());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut finished = done.0.lock().unwrap_or_else(|poison| poison.into_inner());
            // The flag is looked at before each wait, so work that ended
            // while this thread was starting or writing is not waited for.
            while !*finished {
                let (guard, waited) = done
                    .1
                    .wait_timeout_while(finished, HEARTBEAT, |finished| !*finished)
                    .unwrap_or_else(|poison| poison.into_inner());
                finished = guard;
                if waited.timed_out() && !*finished {
                    drop(finished);
                    {
                        let mut writer = writer.lock().unwrap_or_else(|poison| poison.into_inner());
                        let _ = write_message(&mut **writer, &Message::Alive, &[]);
                    }
                    finished = done.0.lock().unwrap_or_else(|poison| poison.into_inner());
                }
            }
        });
        let result = work(&writer);
        *done.0.lock().unwrap_or_else(|poison| poison.into_inner()) = true;
        done.1.notify_all();
        result
    })
}

/// Run `mbx build-server`: serve one compilation on standard input and output,
/// keeping received inputs under `input_budget`.
pub(crate) fn serve(
    config: &crate::config::Config,
    input_budget: Option<u64>,
) -> jdx_err::Result<std::process::ExitCode> {
    #[cfg(target_os = "linux")]
    {
        worker::serve(config, input_budget)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (config, input_budget);
        jdx_err::bail!("a build server must run Linux")
    }
}

/// Whether this build has any build server to ask. One environment read, so
/// every compilation can afford it.
pub(crate) fn configured() -> bool {
    std::env::var_os(SERVERS_ENV).is_some_and(|servers| !servers.is_empty())
}

/// Whether [`OFFER_ENV`] asks for servers to be offered work first.
pub(crate) fn offers_first() -> bool {
    std::env::var_os(OFFER_ENV).is_some_and(|value| value == "first")
}

/// The servers named by [`SERVERS_ENV`], in the order to ask them.
pub(crate) fn servers_from(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|server| !server.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
#[path = "build_server_tests.rs"]
mod tests;
