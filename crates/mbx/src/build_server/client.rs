//! The client side of a build server: offer a compilation that would wait
//! here, send what it reads, and bring its outputs back.

use super::{
    COMMAND_ENV, Execute, Finished, InputFile, Message, Offer, PROTOCOL, RUST_SRC, SERVERS_ENV,
    SSH_ENV, Watch, Watched, artifact_path, builds_std, is_toolchain_compiler, millis,
    never_waiting, read_message, read_payload, read_payload_into, server_slug, servers_from,
    target_of, with_heartbeat, write_message, write_message_from,
};
use jdx_err::{Result, WrapErr, bail, ensure, err};
use mbx_cache_core::{
    CacheDigest, FileDigestResolution, FileDigestScope, FileIdentity, RecordedFileDigest,
    digest_file,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Where this machine keeps what it knows about its servers, under the cache
/// directory.
const STATE_DIR: &str = "build-server/client";
/// How long a server that answered "busy" is left alone by every build here.
/// Without it each waiting compilation would ask on its own schedule.
const BUSY_FOR: Duration = Duration::from_millis(500);
/// How long a server that could not be reached is left alone.
const DOWN_FOR: Duration = Duration::from_secs(60);
/// An answer that took longer than this came from a server with too much to
/// do, whatever the answer was. A compilation is not asking for a slot here
/// while it asks there, so each such answer is that long lost. An idle server
/// answers in tens of milliseconds; asked from a machine at a load of a
/// hundred, the slowest of a thousand answers took 2.6 seconds.
pub(super) const SLOW_ANSWER: Duration = Duration::from_secs(3);
/// How long a server that answered that slowly is left alone.
const SLOW_FOR: Duration = Duration::from_secs(60);
/// How long an SSH connection is given to come up before another is started.
/// Nothing waits for it meanwhile, so this only has to outlast a slow sign-in.
const CONNECTING_FOR: Duration = Duration::from_secs(30);
/// How long a shared connection may leave the sessions it is asked for
/// untaken before it is given up for stopped and replaced.
#[cfg(unix)]
const STALLED_FOR: Duration = Duration::from_secs(10);
/// How long a server that refused a compiler is not asked about it again.
const REFUSED_FOR: Duration = Duration::from_secs(10 * 60);
/// How often one unreachable server is reported.
const WARNING_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Compilations one client keeps on one server at a time.
const SLOTS: usize = 64;
/// sshd allows ten sessions on a connection by default; stay under it.
const SESSIONS_PER_CONNECTION: usize = 8;
/// How long a server may take to answer an offer, in all. The compilation is
/// not asking for a local slot meanwhile, so this is short.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);
/// How long an accepted compilation's server may say nothing at all. A server
/// whose compiler is running says so every few seconds.
const QUIET_FOR: Duration = Duration::from_secs(30);
/// A compilation that reads more than this is compiled here.
const MAX_INPUT_FILES: usize = 20_000;
const MAX_INPUT_BYTES: u64 = 4 << 30;
/// Directories under a source tree that hold nothing a compiler reads.
const SKIPPED_DIRECTORIES: [&str; 5] = [".git", ".jj", ".hg", ".svn", "node_modules"];
/// The client's log of what was sent where, rotated at this size.
const LOG_BYTES: u64 = 8 << 20;

/// Variables that describe this machine or this process, not the compilation.
const LOCAL_VARIABLES: [&str; 24] = [
    "CARGO_MAKEFLAGS",
    "MAKEFLAGS",
    "MFLAGS",
    "MAKELEVEL",
    "TMPDIR",
    "TMP",
    "TEMP",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "SSH_CONNECTION",
    "SSH_CLIENT",
    "SSH_TTY",
    "TMUX",
    "TMUX_PANE",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
];

/// A compilation that may run on a build server, and the servers to ask.
pub(crate) struct Candidate {
    servers: Vec<String>,
    state: PathBuf,
    offer: Offer,
}

impl Candidate {
    /// `None` when no server is configured or this compilation cannot be
    /// described to one. The first check is the cheap one: with no servers
    /// configured this reads one environment variable.
    pub(crate) fn new(
        rustc: &OsStr,
        compiler: impl FnOnce() -> Option<(String, String)>,
        crate_name: &str,
        arguments: &[OsString],
        cache_dir: &Path,
    ) -> Option<Self> {
        let servers = servers_from(std::env::var(SERVERS_ENV).ok().as_deref());
        if servers.is_empty() {
            return None;
        }
        // Downloaded packages and the workspace's own crates. Anything else,
        // a path dependency outside the workspace for example, stays here:
        // its sources are not this compilation's to describe.
        if !is_sendable_package() {
            return None;
        }
        let rustc = PathBuf::from(rustc);
        // The server looks for the toolchain this path is inside. A bare
        // `rustc` or a rustup proxy names none, and a compiler under another
        // name is one no server would run.
        let toolchain = rustc
            .parent()
            .and_then(Path::parent)
            .filter(|root| is_toolchain_compiler(&rustc) && root.join("lib/rustlib").is_dir())?;
        let rust_src = toolchain.join(RUST_SRC).is_dir();
        let arguments = arguments
            .iter()
            .map(|argument| argument.to_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;
        if !is_portable(&arguments) {
            return None;
        }
        let (compiler, host) = compiler()?;
        Some(Self {
            servers,
            state: cache_dir.join(STATE_DIR),
            offer: Offer {
                crate_name: crate_name.to_owned(),
                rustc,
                compiler,
                host,
                rust_src,
                arguments,
                target_refusals: true,
            },
        })
    }

    /// Ask each server in turn whether it will take this compilation now.
    ///
    /// Called while the compilation keeps its place in the local queue, so
    /// this only asks; the work is done by [`Accepted::run`].
    pub(crate) fn offer(&self, waited: Duration) -> Option<Accepted> {
        self.ask(waited).0
    }

    /// Offer this compilation before it asks for a local slot, as
    /// [`super::OFFER_ENV`] has it.
    ///
    /// Whoever sets that wants to know where a compilation ran, and with a
    /// free slot here this is the only time the compilation is offered. So
    /// this waits for an SSH connection that is still being opened, where
    /// [`Self::offer`] leaves the compilation to this machine.
    pub(crate) fn offer_first(&self) -> Option<Accepted> {
        let asked = Instant::now();
        loop {
            let (accepted, connecting) = self.ask(Duration::ZERO);
            if accepted.is_some() || !connecting || asked.elapsed() >= CONNECTING_FOR {
                return accepted;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// [`Self::offer`], and whether a server was passed over only because the
    /// SSH connection to it is still being opened.
    fn ask(&self, waited: Duration) -> (Option<Accepted>, bool) {
        let mut connecting = false;
        for server in &self.servers {
            let slug = server_slug(server);
            let general = self.state.join("hints").join(&slug);
            let compiler = self.state.join("hints").join(format!(
                "{slug}-{}",
                &blake3::hash(self.offer.compiler.as_bytes()).to_hex()[..8]
            ));
            // A server without the standard library for one target still
            // takes the compiler's others, so that refusal is kept apart.
            let for_target = format!(
                "{}\0{}",
                self.offer.compiler,
                target_of(&self.offer.arguments).unwrap_or(&self.offer.host)
            );
            let target = self.state.join("hints").join(format!(
                "{slug}-{}",
                &blake3::hash(for_target.as_bytes()).to_hex()[..8]
            ));
            // A compilation that brings its own standard library is not
            // refused for a missing one.
            let refused_target = !builds_std(&self.offer.arguments) && hint_active(&target);
            if hint_active(&general) || hint_active(&compiler) || refused_target {
                continue;
            }
            let Some((slot, lock)) = self.take_slot(&slug) else {
                continue;
            };
            let asked = Instant::now();
            let answer = Connection::open(server, &slug, slot, &self.state).and_then(|opened| {
                opened
                    .map(|mut connection| Ok((connection.propose(&self.offer)?, connection)))
                    .transpose()
            });
            let took = asked.elapsed();
            match answer {
                // The SSH connection to share is still being made. Nothing
                // waits for it: this compilation is offered again later if it
                // is still queued here.
                Ok(None) => connecting = true,
                Ok(Some((Answer::Accepted, connection))) => {
                    // What it accepted it has made room for, so this one
                    // still runs there.
                    answered_in(&self.state, server, took);
                    let accepted = Accepted {
                        server: server.clone(),
                        connection,
                        _slot: lock,
                        offer: self.offer.clone(),
                        state: self.state.clone(),
                        waited,
                        asking: took,
                    };
                    return (Some(accepted), connecting);
                }
                Ok(Some((Answer::Busy, _))) => {
                    set_hint(&general, BUSY_FOR, "busy");
                    answered_in(&self.state, server, took);
                }
                Ok(Some((Answer::Refused(reason, only_target), _))) => {
                    let refused = if only_target { &target } else { &compiler };
                    if set_hint(refused, REFUSED_FOR, &reason) {
                        crate::session::report_shim_warning(&format!(
                            "build server {server} cannot compile for this build: {reason}"
                        ));
                    }
                    answered_in(&self.state, server, took);
                }
                Err(error) => {
                    set_hint(&general, DOWN_FOR, "unreachable");
                    let warned = self.state.join("hints").join(format!("{slug}-warned"));
                    if set_hint(&warned, WARNING_INTERVAL, "") {
                        crate::session::report_shim_warning(&format!(
                            "build server {server} could not be used; compiling here instead: {error:#}{}",
                            transport_said(&self.state, &slug)
                        ));
                    }
                }
            }
        }
        (None, connecting)
    }

    /// One of this client's places on a server. A place also names the SSH
    /// connection its session shares.
    fn take_slot(&self, slug: &str) -> Option<(usize, fslock::LockFile)> {
        let directory = self.state.join("slots").join(slug);
        std::fs::create_dir_all(&directory).ok()?;
        (0..SLOTS).find_map(|slot| {
            let mut lock =
                mbx_cache_core::open_shared_lock(&directory.join(slot.to_string())).ok()?;
            lock.try_lock().ok()?.then_some((slot, lock))
        })
    }
}

/// Where ssh keeps the socket its sessions to one server share.
///
/// A Unix socket path is limited to about a hundred bytes and ssh adds a
/// suffix of its own while connecting, so a cache directory with a long path
/// cannot hold it. The user's runtime directory is short, and private.
fn control_socket(state: &Path, name: &str) -> PathBuf {
    const LONGEST: usize = 80;
    let preferred = state.join(name);
    if preferred.as_os_str().len() <= LONGEST {
        return preferred;
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|directory| directory.is_absolute() && directory.is_dir())
        .map(|directory| directory.join("mbx-build-server"))
        .filter(|directory| directory.as_os_str().len() + name.len() < LONGEST);
    match runtime {
        Some(directory) if std::fs::create_dir_all(&directory).is_ok() => directory.join(name),
        // Too long for ssh, which then says so in the transport log and the
        // compilation runs here.
        _ => preferred,
    }
}

/// Note how long `server` took to answer an offer. One that took too long is
/// left alone for a while by every build on this machine, and reported at
/// most as often as an unreachable one. Returns whether it was too long.
pub(super) fn answered_in(state: &Path, server: &str, took: Duration) -> bool {
    if took < SLOW_ANSWER {
        return false;
    }
    let slug = server_slug(server);
    let hints = state.join("hints");
    set_hint(&hints.join(&slug), SLOW_FOR, "slow");
    if set_hint(
        &hints.join(format!("{slug}-slow-warned")),
        WARNING_INTERVAL,
        "",
    ) {
        crate::session::report_shim_warning(&format!(
            "build server {server} took {:.1} seconds to answer; not asking it for {} seconds",
            took.as_secs_f64(),
            SLOW_FOR.as_secs()
        ));
    }
    true
}

/// Whether the SSH connection a session would share is there to use.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Shared {
    Ready,
    /// It is being made, by this call or an earlier one, or the process that
    /// holds it is behind on taking sessions.
    Starting,
}

/// Look for the SSH connection that sessions to `server` share at `socket`,
/// and start making it in the background if there is none.
///
/// Signing in can take seconds, and with a key held in hardware only one
/// sign-in runs at a time. Left to themselves, the compilations of a build
/// that all reach for a server at once each open a connection of their own:
/// they queue behind each other's sign-in while sshd turns the excess away.
/// So one process makes the connection, detached from any compilation, and
/// until it is up every compilation is told the server is not ready and
/// carries on here. A server that cannot be reached is found out the same
/// way, without a compilation waiting for the attempt to time out.
///
/// An attempt that fails leaves a file beside `note`. The first call to see
/// it removes it and returns the error, so one failure is reported once.
///
/// A connection whose process is behind on taking sessions is left alone and
/// not used. Only one that stays so for `STALLED_FOR` is replaced.
#[cfg(unix)]
pub(super) fn shared_connection(
    ssh: &[&str],
    server: &str,
    socket: &Path,
    note: &Path,
    errors: Stdio,
) -> Result<Shared> {
    // Named by adding to the note's name: a server's name can hold dots, and
    // replacing what follows the last one would give two servers one file.
    let beside = |suffix: &str| {
        let mut name = note.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    // Since when the connection's process has been behind, by this file's age.
    let stalled = beside(".stalled");
    // ssh puts the socket in place only once the connection is signed in.
    match look(socket) {
        Socket::Open => {
            let _ = std::fs::remove_file(&stalled);
            return Ok(Shared::Ready);
        }
        // A busy ssh catches up, and its connection is worth more than the
        // sign-in that would replace it. One that has been stopped never
        // does, and nothing else would ever replace that one.
        Socket::Full => {
            let Ok(since) = std::fs::metadata(&stalled).and_then(|file| file.modified()) else {
                std::fs::create_dir_all(note.parent().expect("a note has a directory"))?;
                std::fs::File::create(&stalled)?;
                return Ok(Shared::Starting);
            };
            if since.elapsed().is_ok_and(|age| age < STALLED_FOR) {
                return Ok(Shared::Starting);
            }
        }
        Socket::Dead => {}
    }
    let failed = beside(".failed");
    if let Ok(left) = std::fs::metadata(&failed).and_then(|file| file.modified()) {
        // One that nobody was told of in time says nothing about the server
        // now, and the next attempt will.
        let recent = left.elapsed().map_or(true, |age| age < DOWN_FOR);
        if std::fs::remove_file(&failed).is_ok() && recent {
            bail!("no SSH connection to it could be made");
        }
    }
    if hint_active(note) {
        return Ok(Shared::Starting);
    }
    std::fs::create_dir_all(note.parent().expect("a note has a directory"))?;
    // One attempt at a time: whoever holds this starts it, and everyone else
    // finds the note it leaves.
    let mut lock = mbx_cache_core::open_shared_lock(&beside(".lock"))?;
    if !lock.try_lock()? || hint_active(note) {
        return Ok(Shared::Starting);
    }
    if look(socket) == Socket::Open {
        return Ok(Shared::Ready);
    }
    set_hint(note, CONNECTING_FOR, "connecting");
    // ssh will not share a connection through a path that is taken, even by
    // a file nothing listens on. The connection that replaces a stalled one
    // starts with a clean record.
    let _ = std::fs::remove_file(socket);
    let _ = std::fs::remove_file(&stalled);
    // The command ssh runs there ends at once and the connection stays, for
    // as long as `ControlPersist` says after its last session. Were the
    // connection not shared after all, it would end with the command instead
    // of staying open for nothing. `sh` is here to record a failure.
    Command::new("sh")
        .args(["-c", r#""$@" || : > "$0""#])
        .arg(&failed)
        .args(ssh)
        .args(["-T", "-o", "BatchMode=yes", "-o", "ControlMaster=yes"])
        .arg("-o")
        .arg(format!("ControlPath={}", socket.display()))
        .args(["-o", "ControlPersist=600", "-o", "ConnectTimeout=5"])
        .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3"])
        .arg("--")
        .arg(server)
        .arg("true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(errors)
        .spawn()
        .wrap_err("failed to start an SSH connection")?;
    Ok(Shared::Starting)
}

/// What a look at a Unix socket found.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Socket {
    /// A process holds it and has room for a connection.
    Open,
    /// A process holds it, and the connections it has not taken yet fill its
    /// queue: it is busy, or it has been stopped.
    Full,
    /// Nothing holds it, or it is not there.
    Dead,
}

/// Look at a Unix socket by connecting to it, without waiting for an answer.
///
/// A connection that waited for room in a full queue would wait for as long
/// as the process stays stopped, and this runs before any limit on an offer
/// applies. Linux says the queue is full. Other systems refuse the connection
/// as they do for a file whose process has ended, and such a socket is `Dead`
/// there.
///
/// Every look that finds room leaves a connection for the process to take
/// and find closed.
#[cfg(unix)]
pub(super) fn look(socket: &Path) -> Socket {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let path = socket.as_os_str().as_bytes();
    // SAFETY: an address of all zeroes is a valid one to fill in.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    // Shorter than the field, so that the zero after it ends the path.
    if path.len() >= address.sun_path.len() || path.contains(&0) {
        return Socket::Dead;
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in address.sun_path.iter_mut().zip(path) {
        *to = *from as libc::c_char;
    }
    // SAFETY: creates a descriptor, which is owned from the next line on.
    let descriptor = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if descriptor < 0 {
        return Socket::Dead;
    }
    // SAFETY: just created, and owned by nothing else.
    let descriptor = unsafe { OwnedFd::from_raw_fd(descriptor) };
    let raw = descriptor.as_raw_fd();
    // SAFETY: the descriptor is open, these calls set its flags, and the
    // address outlives the call that reads it, which is told its size.
    let connected = unsafe {
        if libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) != 0
            || libc::fcntl(raw, libc::F_SETFL, libc::O_NONBLOCK) != 0
        {
            return Socket::Dead;
        }
        libc::connect(
            raw,
            (&raw const address).cast(),
            size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if connected == 0 {
        return Socket::Open;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(code) if code == libc::EAGAIN || code == libc::EINPROGRESS => Socket::Full,
        _ => Socket::Dead,
    }
}

/// The last thing the transport said, for a message about why it failed.
fn transport_said(state: &Path, slug: &str) -> String {
    let said = std::fs::read(state.join("log").join(format!("{slug}.stderr"))).unwrap_or_default();
    let tail = &said[said.len().saturating_sub(2048)..];
    String::from_utf8_lossy(tail)
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| format!(" (it said: {})", line.chars().take(200).collect::<String>()))
        .unwrap_or_default()
}

/// Whether a command line means on another machine what it means here.
///
/// A response file is a path on this machine, and a sysroot one the server's
/// toolchain does not have. `native` as the CPU to compile or tune for is
/// whichever CPU the compiler runs on, which on a server is the wrong one.
pub(super) fn is_portable(arguments: &[String]) -> bool {
    // `-C target-cpu=native`, `-Ctarget_cpu=native`, `-Ztune-cpu=native`:
    // rustc takes a codegen option's name with either separator.
    let native_cpu = |argument: &str| {
        argument
            .strip_suffix("=native")
            .is_some_and(|name| name.ends_with("-cpu") || name.ends_with("_cpu"))
    };
    !arguments.iter().any(|argument| {
        argument.starts_with('@') || argument.starts_with("--sysroot") || native_cpu(argument)
    })
}

enum Answer {
    Accepted,
    Busy,
    /// Why, and whether only for this compilation's target.
    Refused(String, bool),
}

/// A running `mbx build-server` and the streams to it.
struct Connection {
    child: Child,
    reader: BufReader<Watched<ChildStdout>>,
    writer: BufWriter<Watched<ChildStdin>>,
    watch: Watch,
}

impl Connection {
    /// Start a session with a server, or `None` while the SSH connection it
    /// would share is still being made.
    fn open(server: &str, slug: &str, slot: usize, state: &Path) -> Result<Option<Self>> {
        std::fs::create_dir_all(state.join("log"))?;
        // Whatever the transport says goes to a file. Cargo reads this
        // process's standard error as compiler output, and a connection that
        // outlives this process must not hold that stream open.
        let errors = || {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(state.join("log").join(format!("{slug}.stderr")))
                .map_or_else(|_| Stdio::null(), Stdio::from)
        };
        let mut command = match std::env::var_os(COMMAND_ENV) {
            Some(custom) => {
                let mut command = Command::new("sh");
                command
                    .arg("-c")
                    .arg(custom)
                    .env("MBX_BUILD_SERVER_NAME", server);
                command
            }
            None => {
                let shared = slot / SESSIONS_PER_CONNECTION;
                let socket =
                    control_socket(state, &format!("s-{}-{shared}", &slug[slug.len() - 8..]));
                let ssh = std::env::var(SSH_ENV).unwrap_or_default();
                let ssh: Vec<&str> = ssh.split_whitespace().collect();
                let ssh = if ssh.is_empty() { vec!["ssh"] } else { ssh };
                #[cfg(unix)]
                let sharing = {
                    let note = state
                        .join("hints")
                        .join(format!("{slug}-connecting-{shared}"));
                    match shared_connection(&ssh, server, &socket, &note, errors())? {
                        Shared::Ready => "ControlMaster=no",
                        Shared::Starting => return Ok(None),
                    }
                };
                // Without Unix sockets to look at, ssh is left to share a
                // connection as it sees fit.
                #[cfg(not(unix))]
                let sharing = "ControlMaster=auto";
                let mut command = Command::new(ssh[0]);
                command
                    .args(&ssh[1..])
                    .args(["-T", "-o", "BatchMode=yes", "-o", sharing])
                    .arg("-o")
                    .arg(format!("ControlPath={}", socket.display()))
                    .args(["-o", "ControlPersist=600", "-o", "ConnectTimeout=5"])
                    .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3"])
                    .arg("--")
                    .arg(server)
                    // A command run over SSH gets a login-less PATH, which
                    // rarely holds a user's own tools. sshd hands the command
                    // to the account's login shell, which need not be a
                    // POSIX one, so all that shell is asked to do is start
                    // `sh` with one quoted argument.
                    .arg(
                        "sh -c 'PATH=\"$HOME/.local/share/mise/shims:$HOME/.local/bin:$HOME/.cargo/bin:$PATH\" \
                         exec mbx build-server'",
                    );
                command
            }
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(errors())
            .spawn()
            .wrap_err("failed to start the connection")?;
        let watch = Watch::new();
        let reader = BufReader::new(Watched {
            inner: child.stdout.take().expect("stdout is piped"),
            watch: watch.clone(),
        });
        let writer = BufWriter::new(Watched {
            inner: never_waiting(child.stdin.take().expect("stdin is piped"))?,
            watch: watch.clone(),
        });
        Ok(Some(Self {
            child,
            reader,
            writer,
            watch,
        }))
    }

    fn propose(&mut self, offer: &Offer) -> Result<Answer> {
        self.watch.within(ANSWER_WITHIN);
        let answer = self.handshake(offer);
        // The limit stays as it is: an accepted offer is given another when
        // its work starts, and anything else is dropped, which must not wait
        // either.
        if self.watch.expired() && answer.is_err() {
            bail!(
                "it did not answer within {} seconds",
                ANSWER_WITHIN.as_secs()
            );
        }
        answer
    }

    fn handshake(&mut self, offer: &Offer) -> Result<Answer> {
        // Both at once: the answer to the offer is the only thing waited for.
        write_message(
            &mut self.writer,
            &Message::Hello {
                protocol: PROTOCOL,
                version: env!("CARGO_PKG_VERSION").into(),
            },
            &[],
        )?;
        write_message(&mut self.writer, &Message::Offer(offer.clone()), &[])?;
        let (Message::Hello { protocol, version }, _) = read_message(&mut self.reader)
            .wrap_err("no answer; is mbx installed there and on the PATH of an SSH command?")?
        else {
            bail!("the server did not answer with a hello");
        };
        if protocol != PROTOCOL {
            return Ok(Answer::Refused(
                format!(
                    "mbx {version} there speaks build-server protocol {protocol} and this mbx speaks {PROTOCOL}; install the same mbx on both"
                ),
                false,
            ));
        }
        match read_message(&mut self.reader)?.0 {
            Message::Accepted => Ok(Answer::Accepted),
            Message::Busy => Ok(Answer::Busy),
            Message::Refused { reason, target } => Ok(Answer::Refused(reason, target)),
            _ => bail!("the server answered an offer with something else"),
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Whatever is still buffered for the server is not worth a wait: the
        // writer's own drop would try to send it.
        self.watch.within(Duration::ZERO);
        let child = &mut self.child;
        // Finished servers have already exited. Anything else is abandoned,
        // and closing its input is what tells the server so.
        if !matches!(child.try_wait(), Ok(Some(_))) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// What a compilation reads and writes, as the wrapper knows it.
pub(crate) struct Request<'a> {
    pub(crate) working_dir: &'a Path,
    /// The files named on the command line.
    pub(crate) required_inputs: &'a [PathBuf],
    /// Every file the compiler is expected to write, dep-info included.
    pub(crate) outputs: Vec<PathBuf>,
    pub(crate) dep_info: &'a Path,
    /// Whether artifact notifications may go to Cargo as they arrive.
    pub(crate) forward: bool,
}

/// A compilation that ran on a server and whose outputs are now in place.
pub(crate) struct Completed {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    /// CPU time of the compiler on the server.
    pub(crate) cpu_ns: u64,
}

/// A compilation the server did not finish. It must now run here.
pub(crate) struct Failure {
    /// Cargo has been told this unit's metadata exists, and must not be told
    /// a second time.
    pub(crate) announced: bool,
    pub(crate) error: jdx_err::Report,
}

/// A server holding capacity for one compilation.
pub(crate) struct Accepted {
    server: String,
    connection: Connection,
    _slot: fslock::LockFile,
    offer: Offer,
    state: PathBuf,
    waited: Duration,
    asking: Duration,
}

impl Accepted {
    /// Send the compilation's inputs, run it, and put its outputs in place.
    ///
    /// `capture` is given the compiler's standard error as it arrives and
    /// returns what it read; it decides what Cargo sees meanwhile.
    pub(crate) fn run(
        mut self,
        request: &Request<'_>,
        capture: &mut dyn FnMut(&mut dyn Read) -> std::io::Result<Vec<u8>>,
    ) -> Result<Completed, Failure> {
        let started = Instant::now();
        let mut record = Record {
            server: self.server.clone(),
            crate_name: self.offer.crate_name.clone(),
            waited_ms: millis(self.waited),
            asking_ms: millis(self.asking),
            ..Record::default()
        };
        let mut announced = false;
        let outcome = self
            .exchange(request, capture, &mut announced, &mut record)
            .map_err(|error| {
                if self.connection.watch.expired() {
                    err!(
                        "the server said nothing for {} seconds",
                        QUIET_FOR.as_secs()
                    )
                } else {
                    error
                }
            });
        record.total_ms = millis(started.elapsed());
        record.outcome = match &outcome {
            Ok(_) => "remote".into(),
            Err(error) => format!("{error:#}"),
        };
        record.append(&self.state);
        outcome.map_err(|error| Failure { announced, error })
    }

    fn exchange(
        &mut self,
        request: &Request<'_>,
        capture: &mut dyn FnMut(&mut dyn Read) -> std::io::Result<Vec<u8>>,
        announced: &mut bool,
        record: &mut Record,
    ) -> Result<Completed> {
        // The server is holding a slot for this, and gives it up if it
        // hears nothing for a while. Listing and hashing inputs is quick,
        // but not on every machine every time, so say so meanwhile. Saying
        // so is itself held to the limit for a server that takes nothing.
        self.connection.watch.quiet_for(QUIET_FOR);
        let planning = Instant::now();
        let plan = with_heartbeat(&mut self.connection.writer, |_| plan(request, &self.offer))?;
        ensure!(
            !self.connection.watch.expired(),
            "the server stopped taking what it was sent"
        );
        record.plan_ms = millis(planning.elapsed());
        record.inputs = plan.execute.files.len() as u64;
        // From here every wait is for the server.
        self.connection.watch.quiet_for(QUIET_FOR);
        let Connection { reader, writer, .. } = &mut self.connection;

        let sending = Instant::now();
        let by_digest: HashMap<&str, &Path> = plan
            .execute
            .files
            .iter()
            .map(|file| (file.digest.hash.as_str(), file.path.as_path()))
            .collect();
        write_message(
            writer,
            &Message::Execute(Box::new(plan.execute.clone())),
            &[],
        )?;
        let digests = loop {
            match read_message(reader)? {
                // Still looking through what it holds.
                (Message::Alive, _) => {}
                (Message::Missing { digests }, _) => break digests,
                _ => bail!("the server did not say which inputs it lacks"),
            }
        };
        for digest in digests {
            let path = by_digest
                .get(digest.hash.as_str())
                .ok_or_else(|| err!("the server asked for an input that was not offered"))?;
            let mut file = open_planned_input(path, &plan.execute.roots)?;
            ensure!(
                file.metadata()?.len() == digest.size,
                "{} changed while it was being sent",
                path.display()
            );
            // The bytes sent are a snapshot of the handle that was checked.
            // Hashing the live file and then reading it again would disclose a
            // concurrent write the server later rejects.
            let mut snapshot = snapshot_planned_input(&mut file, path, &digest)?;
            record.sent += 1;
            record.sent_bytes += digest.size;
            write_message_from(
                writer,
                &Message::Blob {
                    digest: digest.clone(),
                },
                &mut snapshot,
                digest.size,
            )?;
        }
        record.send_ms = millis(sending.elapsed());

        let outputs: HashSet<&Path> = request.outputs.iter().map(PathBuf::as_path).collect();
        let mut diagnostics = Diagnostics {
            reader,
            outputs: &outputs,
            dep_info: request.working_dir.join(request.dep_info),
            withheld: &plan.withheld,
            received: HashSet::new(),
            checked: false,
            pending: Vec::new(),
            position: 0,
            finished: None,
            announced: false,
            received_bytes: 0,
        };
        let stderr = capture(&mut diagnostics);
        *announced = request.forward && diagnostics.announced;
        record.received_bytes = diagnostics.received_bytes;
        let stderr = stderr?;
        let (finished, stdout) = diagnostics
            .finished
            .take()
            .ok_or_else(|| err!("the connection closed before the compiler finished"))?;
        record.server_receive_ms = finished.receive_ns / 1_000_000;
        record.server_prepare_ms = finished.prepare_ns / 1_000_000;
        record.compile_ms = finished.compile_ns / 1_000_000;
        // A compiler error and a file this client failed to send look the
        // same from here, so neither is reported: the compilation runs again
        // locally and that run's diagnostics are the ones shown. The log keeps
        // the server's first error, so that a server failing what this
        // machine compiles is found from it afterwards.
        if finished.code != Some(0) {
            record.server_error = first_error(&stderr);
        }
        ensure!(
            finished.code == Some(0),
            "the compiler failed on the server ({})",
            finished
                .code
                .map_or("killed by a signal".into(), |code| format!(
                    "exit code {code}"
                ))
        );
        reads_nothing_withheld(request.dep_info, &plan.withheld)?;
        reads_no_withheld_files(request.dep_info)?;
        // A server that could not find an output leaves it out, and says the
        // compiler succeeded all the same. What is at that path here is then
        // whatever an earlier build left, or nothing.
        if let Some(absent) = request
            .outputs
            .iter()
            .find(|output| !diagnostics.received.contains(*output))
        {
            bail!("the server did not send {}", absent.display());
        }
        Ok(Completed {
            stdout,
            stderr,
            cpu_ns: finished.cpu_ns,
        })
    }
}

/// The server's messages after the inputs are sent, read as the compiler's
/// standard error. Output files are put in place as they arrive, which is
/// before the announcement that follows each of them.
///
/// Nothing the compiler announces is passed on until the crate is known to
/// have read no variable the server was not given. Cargo starts the crates
/// that depend on this one the moment it hears of the metadata, and what they
/// take from metadata compiled without such a variable cannot be taken back
/// by compiling this crate again here. The compiler writes the dependency
/// information that says what was read before it writes metadata, and the
/// server sends it first.
struct Diagnostics<'a, R> {
    reader: &'a mut R,
    outputs: &'a HashSet<&'a Path>,
    dep_info: PathBuf,
    withheld: &'a BTreeSet<String>,
    received: HashSet<PathBuf>,
    checked: bool,
    pending: Vec<u8>,
    position: usize,
    finished: Option<(Finished, Vec<u8>)>,
    announced: bool,
    received_bytes: u64,
}

impl<R: Read> Read for Diagnostics<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while self.position == self.pending.len() {
            if self.finished.is_some() {
                return Ok(0);
            }
            let (message, length) = read_message(self.reader)?;
            match message {
                Message::Stderr => {
                    self.pending = read_payload(self.reader, length)?;
                    self.position = 0;
                    if let Some(artifact) = artifact_path(self.pending.trim_ascii_end()) {
                        if !self.checked {
                            if !self.received.contains(&self.dep_info) {
                                return Err(std::io::Error::other(
                                    "the server announced an output before sending what the crate read",
                                ));
                            }
                            reads_nothing_withheld(&self.dep_info, self.withheld)
                                .map_err(std::io::Error::other)?;
                            reads_no_withheld_files(&self.dep_info)
                                .map_err(std::io::Error::other)?;
                            self.checked = true;
                        }
                        // Metadata is the announcement Cargo acts on and
                        // must not hear twice. Any other may be repeated by
                        // a compilation that starts over here.
                        if artifact.extension().is_some_and(|kind| kind == "rmeta") {
                            self.announced = true;
                        }
                    }
                }
                Message::File { path, digest, mode } => {
                    if !self.outputs.contains(path.as_path()) {
                        return Err(std::io::Error::other(
                            "the server sent a file this compilation does not write",
                        ));
                    }
                    receive_output(self.reader, length, &path, &digest, mode)
                        .map_err(std::io::Error::other)?;
                    self.received_bytes += length;
                    self.received.insert(path);
                }
                Message::Alive => {}
                Message::Exit(finished) => {
                    let stdout = read_payload(self.reader, length)?;
                    self.finished = Some((finished, stdout));
                }
                Message::Failed { reason } => {
                    return Err(std::io::Error::other(format!(
                        "the server reported: {reason}"
                    )));
                }
                _ => return Err(std::io::Error::other("unexpected message from the server")),
            }
        }
        let available = &self.pending[self.position..];
        let count = available.len().min(buffer.len());
        buffer[..count].copy_from_slice(&available[..count]);
        self.position += count;
        Ok(count)
    }
}

/// What the wrapper's capture is handed of a server's `answer` before the
/// answer ends or is rejected, the rejection if there was one, and whether
/// Cargo would by then have heard of metadata. For tests.
#[cfg(test)]
pub(super) fn captured(
    mut answer: &[u8],
    outputs: &[PathBuf],
    dep_info: &Path,
    withheld: &BTreeSet<String>,
) -> (Vec<u8>, Option<String>, bool) {
    let outputs: HashSet<&Path> = outputs.iter().map(PathBuf::as_path).collect();
    let mut diagnostics = Diagnostics {
        reader: &mut answer,
        outputs: &outputs,
        dep_info: dep_info.to_path_buf(),
        withheld,
        received: HashSet::new(),
        checked: false,
        pending: Vec::new(),
        position: 0,
        finished: None,
        announced: false,
        received_bytes: 0,
    };
    let mut handed = Vec::new();
    let rejection = diagnostics
        .read_to_end(&mut handed)
        .err()
        .map(|error| error.to_string());
    (handed, rejection, diagnostics.announced)
}

/// Write an output beside its destination and move it into place, so a crate
/// that Cargo starts on its announcement never reads part of it.
fn receive_output(
    reader: &mut impl Read,
    length: u64,
    path: &Path,
    digest: &CacheDigest,
    mode: u32,
) -> Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| err!("output has no directory"))?;
    std::fs::create_dir_all(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    let mut hashing = Hashing {
        sink: temporary.as_file_mut(),
        hasher: blake3::Hasher::new(),
    };
    read_payload_into(reader, length, &mut hashing)?;
    ensure!(
        length == digest.size && hashing.hasher.finalize().to_hex().as_str() == digest.hash,
        "{} arrived damaged",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    temporary.persist(path)?;
    Ok(())
}

struct Hashing<'a> {
    sink: &'a mut std::fs::File,
    hasher: blake3::Hasher,
}

impl Write for Hashing<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.sink.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.sink.flush()
    }
}

struct Plan {
    execute: Execute,
    /// Variables set here that the server's compiler does not see.
    withheld: BTreeSet<String>,
}

/// Decide what a server needs to run this compilation as it would run here.
fn plan(request: &Request<'_>, offer: &Offer) -> Result<Plan> {
    let working_dir = request.working_dir;
    let absolute = |path: &Path| working_dir.join(path);
    let toolchain = offer
        .rustc
        .parent()
        .and_then(Path::parent)
        .expect("a candidate's compiler is inside a toolchain");
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| err!("Cargo did not say where the package is"))?;
    let (source_root, workspace) = compilation_sources(&manifest_dir)?;
    let out_dir = std::env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_dir());
    let searched = search_directories(&offer.arguments);
    let outputs: HashSet<&Path> = request.outputs.iter().map(PathBuf::as_path).collect();

    let mut inputs = Inputs::default();
    // The managed target is a symlink out of the checkout. Walking it would
    // record that link, and the sandbox would then follow it to a directory
    // it does not show. The artifacts a compilation reads are listed from
    // the search directories Cargo names, at the paths the compiler uses.
    let skip_target = workspace.then(|| source_root.join("target"));
    inputs.tree(&source_root, true, skip_target.as_deref())?;
    if let Some(out_dir) = &out_dir {
        inputs.tree(out_dir, true, None)?;
    }
    let library = std::env::consts::DLL_EXTENSION;
    for directory in &searched.dependencies {
        // Every crate this build has compiled into the directory. A
        // compilation reads those it depends on, directly or not, and the
        // command line names only the direct ones.
        inputs.listing(&absolute(directory), |path| {
            path.extension()
                .is_some_and(|extension| extension == "rmeta" || extension == library)
        })?;
    }
    // A compiler reads the sources of the crates it depends on, to resolve
    // code that their macros expand to, and what it writes differs when they
    // are missing. Each dependency's dep-info, beside its metadata, lists them.
    //
    // Cargo gives every crate a directory of its own and names the ones a
    // compilation depends on, directly or not. So each dep-info found there
    // is a dependency's, and all of them must be crates Cargo downloaded:
    // one that is not has sources that are not this compilation's to send
    // anywhere, and without them the output could differ. Cargo before 1.100
    // puts every crate in one directory, where the dep-info of a workspace's
    // own crates cannot be told from a dependency's and has the same effect.
    let downloaded: Vec<PathBuf> = cargo_home()
        .map(|home| vec![home.join("registry/src"), home.join("git/checkouts")])
        .unwrap_or_default();
    let workspace_root = workspace.then(|| source_root.clone());
    let mut beside: BTreeSet<PathBuf> = searched
        .dependencies
        .iter()
        .map(|path| absolute(path))
        .collect();
    beside.extend(
        request
            .required_inputs
            .iter()
            .filter_map(|path| absolute(path).parent().map(Path::to_path_buf)),
    );
    let mut described = BTreeSet::new();
    let mut resolved = Resolved::default();
    for directory in &beside {
        for dependency in dependency_sources(directory, working_dir)? {
            let local = workspace_root
                .as_ref()
                .is_some_and(|root| dependency.is_in_workspace(root, &downloaded));
            ensure!(
                dependency.is_downloaded(&downloaded) || local,
                "it depends on a crate Cargo did not download ({})",
                dependency.dep_info.display()
            );
            let Described {
                dep_info,
                sources,
                out_dir,
            } = dependency;
            for source in sources {
                if !source.starts_with(toolchain)
                    && !is_system(&source)
                    && let Ok(metadata) = std::fs::metadata(&source)
                    && metadata.is_file()
                {
                    // What is sent is the file the name leads to, which a
                    // link can put anywhere. A downloaded crate may read
                    // only what Cargo downloaded. A workspace crate may
                    // also read the checkout.
                    let mut roots: Vec<&PathBuf> = downloaded.iter().chain(&out_dir).collect();
                    if local && let Some(root) = &workspace_root {
                        roots.push(root);
                    }
                    ensure!(
                        resolved.is_inside(&source, roots.iter().copied()),
                        "a crate it depends on reads a file through a link out of what may be \
                         sent ({})",
                        source.display()
                    );
                    inputs.file(source, &metadata)?;
                }
            }
            described.insert(dep_info);
        }
    }
    if workspace {
        let mut roots: Vec<&PathBuf> = downloaded.iter().collect();
        roots.push(&source_root);
        if let Some(out_dir) = &out_dir {
            roots.push(out_dir);
        }
        for (path, target) in &inputs.symlinks {
            // The worker recreates this target. Approving whatever the path
            // resolves to now would send a target this check never read.
            ensure!(
                std::fs::read_link(path).is_ok_and(|current| current == *target),
                "the workspace link changed while it was being planned ({})",
                path.display()
            );
            let named = if target.is_absolute() {
                target.clone()
            } else {
                path.parent().unwrap_or(path).join(target)
            };
            ensure!(
                std::fs::canonicalize(&named).is_ok(),
                "the workspace reads a link that does not resolve here ({})",
                path.display()
            );
            ensure!(
                resolved.is_inside(path, roots.iter().copied())
                    && resolved.is_inside(&named, roots.iter().copied()),
                "the workspace reads a file through a link out of the checkout ({})",
                path.display()
            );
        }
    }
    for directory in &searched.any_kind {
        // A crate found here would be read with nothing known about where
        // its sources came from, and without them. Nothing Cargo builds is
        // put in such a directory, so one that holds a crate is unusual
        // enough to compile here.
        let directory = absolute(directory);
        ensure!(
            !holds_a_crate(&directory),
            "it searches a directory of crates Cargo did not lay out ({})",
            directory.display()
        );
    }
    for directory in &searched.native {
        let directory = absolute(directory);
        // A system directory is the server's own. One of the build's holds
        // libraries a build script made, which an rlib may bundle.
        if !is_system(&directory) {
            inputs.listing(&directory, |_| true)?;
        }
    }
    for path in request.required_inputs {
        let path = absolute(path);
        if !path.starts_with(toolchain) {
            let metadata = std::fs::metadata(&path)?;
            inputs.file(path, &metadata)?;
        }
    }
    for output in &outputs {
        inputs.files.remove(*output);
    }
    // A library with no dep-info beside it is a crate nothing above could
    // vouch for, whose sources were not sent.
    for path in inputs.files.keys() {
        let is_library = path.extension().is_some_and(|extension| {
            extension == "rmeta" || extension == "rlib" || extension == library
        });
        if is_library && path.parent().is_some_and(|parent| beside.contains(parent)) {
            ensure!(
                dep_info_beside(path).is_some_and(|dep_info| described.contains(&dep_info)),
                "it depends on a crate with no dependency information ({})",
                path.display()
            );
        }
    }

    let mut directories = BTreeSet::from([working_dir.to_path_buf()]);
    directories.extend(searched.dependencies.iter().map(|path| absolute(path)));
    directories.extend(searched.out_dir.iter().map(|path| absolute(path)));
    directories.extend(out_dir.iter().cloned());
    directories.extend(
        request
            .outputs
            .iter()
            .filter_map(|path| path.parent().map(Path::to_path_buf)),
    );

    // The sandbox replaces whole directories. Each is as narrow as what the
    // compilation names: the source tree, and the directory of anything else.
    let mut roots = BTreeSet::from([source_root.clone()]);
    roots.extend(directories.iter().cloned());
    roots.extend(
        inputs
            .files
            .keys()
            .filter_map(|path| path.parent().map(Path::to_path_buf)),
    );
    let all = roots.clone();
    roots.retain(|root| {
        !all.iter()
            .any(|other| other != root && root.starts_with(other))
    });
    ensure!(
        roots
            .iter()
            .all(|root| is_plain(root) && root.parent().is_some()),
        "the compilation names a directory that cannot be recreated elsewhere"
    );

    let digests = digests(&inputs.files)?;
    let files = inputs
        .files
        .iter()
        .zip(digests)
        .map(|((path, (_, executable)), digest)| InputFile {
            path: path.clone(),
            digest,
            executable: *executable,
        })
        .collect();
    let (environment, withheld) = environment();
    Ok(Plan {
        execute: Execute {
            working_dir: working_dir.to_path_buf(),
            environment,
            roots: roots.into_iter().collect(),
            directories: directories.into_iter().collect(),
            files,
            symlinks: inputs.symlinks.into_iter().collect(),
            outputs: request.outputs.clone(),
        },
        withheld,
    })
}

/// Whether the package being compiled may be described to a server: one
/// Cargo downloaded, or one whose sources are in this workspace.
fn is_sendable_package() -> bool {
    let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from) else {
        return false;
    };
    is_downloaded_manifest(&manifest_dir) || workspace_containing(&manifest_dir).is_some()
}

/// Whether `manifest_dir` is a package Cargo downloaded: from a registry or
/// a git repository.
fn is_downloaded_manifest(manifest_dir: &Path) -> bool {
    cargo_home().is_some_and(|home| {
        manifest_dir.starts_with(home.join("registry/src"))
            || manifest_dir.starts_with(home.join("git/checkouts"))
    })
}

/// The workspace root, when this package is one of its members.
///
/// Compared both as spelled and after resolving links, because Cargo and the
/// session do not always name the same path the same way.
fn workspace_containing(manifest_dir: &Path) -> Option<PathBuf> {
    let root = std::env::var_os(crate::session::WORKSPACE_ROOT_ENV).map(PathBuf::from)?;
    if !root.is_absolute() || !manifest_dir.is_absolute() {
        return None;
    }
    if manifest_dir.starts_with(&root) {
        return Some(root);
    }
    let real_root = std::fs::canonicalize(&root).ok()?;
    let real_manifest = std::fs::canonicalize(manifest_dir).ok()?;
    real_manifest.starts_with(&real_root).then_some(root)
}

/// Where this compilation's sources are read from, and whether that is the
/// workspace rather than a package Cargo downloaded.
fn compilation_sources(manifest_dir: &Path) -> Result<(PathBuf, bool)> {
    if is_downloaded_manifest(manifest_dir) {
        return Ok((source_root(manifest_dir), false));
    }
    let root = workspace_containing(manifest_dir)
        .ok_or_else(|| err!("the package is neither downloaded nor in the workspace"))?;
    Ok((root, true))
}

fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".cargo")))
}

/// Where paths really are, remembered by directory: the sources of a crate
/// are many files in few directories.
#[derive(Default)]
pub(super) struct Resolved(HashMap<PathBuf, Option<PathBuf>>);

impl Resolved {
    fn directory(&mut self, directory: &Path) -> Option<PathBuf> {
        self.0
            .entry(directory.to_path_buf())
            .or_insert_with(|| std::fs::canonicalize(directory).ok())
            .clone()
    }

    /// Whether the file `path` names is really inside one of `roots`, with
    /// every symbolic link on the way followed.
    pub(super) fn is_inside<'a>(
        &mut self,
        path: &Path,
        roots: impl IntoIterator<Item = &'a PathBuf>,
    ) -> bool {
        let real = match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => std::fs::canonicalize(path).ok(),
            Ok(_) => path
                .parent()
                .and_then(|parent| self.directory(parent))
                .zip(path.file_name())
                .map(|(parent, name)| parent.join(name)),
            Err(_) => None,
        };
        real.is_some_and(|real| {
            roots.into_iter().any(|root| {
                self.directory(root)
                    .is_some_and(|root| real.starts_with(root))
            })
        })
    }
}

/// Where Cargo writes the dep-info of the crate in `library`: beside it,
/// under the same name without the `lib`.
fn dep_info_beside(library: &Path) -> Option<PathBuf> {
    let stem = library.file_stem()?.to_str()?;
    Some(library.with_file_name(format!("{}.d", stem.strip_prefix("lib").unwrap_or(stem))))
}

/// What a crate's dep-info says it was compiled from.
pub(super) struct Described {
    pub(super) dep_info: PathBuf,
    /// The files its compilation read.
    pub(super) sources: BTreeSet<PathBuf>,
    /// The directory its build script wrote to, when the crate read
    /// anything from there.
    pub(super) out_dir: Option<PathBuf>,
}

impl Described {
    /// Whether this is a crate Cargo downloaded: it has sources under one of
    /// the `downloaded` directories, and the only others are files its own
    /// build script generated. A crate that mixes in anything else, as one
    /// patched to a local path can, is not, and none of its files are sent.
    pub(super) fn is_downloaded(&self, downloaded: &[PathBuf]) -> bool {
        let fetched = |source: &Path| downloaded.iter().any(|root| source.starts_with(root));
        let generated = |source: &Path| {
            self.out_dir
                .as_deref()
                .is_some_and(|out_dir| source.starts_with(out_dir))
        };
        self.sources.iter().any(|source| fetched(source))
            && self
                .sources
                .iter()
                .all(|source| fetched(source) || generated(source))
    }

    /// Whether this is a crate of the workspace: it has sources under
    /// `workspace`, and the only others are downloaded sources or files its
    /// own build script generated. A crate that also reads a path outside
    /// both is not, and none of its files are sent.
    pub(super) fn is_in_workspace(&self, workspace: &Path, downloaded: &[PathBuf]) -> bool {
        let fetched = |source: &Path| downloaded.iter().any(|root| source.starts_with(root));
        let local = |source: &Path| source.starts_with(workspace);
        let generated = |source: &Path| {
            self.out_dir
                .as_deref()
                .is_some_and(|out_dir| source.starts_with(out_dir))
        };
        self.sources.iter().any(|source| local(source))
            && self
                .sources
                .iter()
                .all(|source| local(source) || fetched(source) || generated(source))
    }
}

/// Each dep-info file directly in `directory`. Cargo writes a workspace
/// member's sources relative to the directory it runs the compiler in, which
/// is `working_dir`. One that cannot be read is an error: it would have said
/// whether its crate may be sent.
pub(super) fn dependency_sources(directory: &Path, working_dir: &Path) -> Result<Vec<Described>> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Ok(Vec::new());
    };
    let mut described = Vec::new();
    for entry in entries {
        let dep_info = entry?.path();
        if dep_info
            .extension()
            .is_none_or(|extension| extension != "d")
        {
            continue;
        }
        let text = std::fs::read(&dep_info)
            .wrap_err_with(|| format!("{} could not be read", dep_info.display()))?;
        let text = String::from_utf8_lossy(&text);
        described.push(Described {
            // `src/../README.md` is under `src` only by its spelling.
            sources: dep_info_sources(&text)
                .into_iter()
                .map(|source| normalized(&working_dir.join(source)))
                .collect(),
            out_dir: dep_info_out_dir(&text),
            dep_info,
        });
    }
    Ok(described)
}

/// The `OUT_DIR` a crate was compiled with, which its dep-info records when
/// the crate read it, as `include!(concat!(env!("OUT_DIR"), ...))` does.
fn dep_info_out_dir(text: &str) -> Option<PathBuf> {
    text.lines()
        .find_map(|line| line.strip_prefix("# env-dep:OUT_DIR="))
        // rustc escapes a backslash or a line break, which no path Cargo
        // makes has.
        .filter(|value| !value.contains('\\'))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// The prerequisites in a Makefile-style dep-info file. A space inside a
/// path is written `\ `.
pub(super) fn dep_info_sources(text: &str) -> BTreeSet<PathBuf> {
    let mut sources = BTreeSet::new();
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let Some((_, prerequisites)) = line.split_once(": ") else {
            continue;
        };
        let mut current = String::new();
        let mut characters = prerequisites.chars().peekable();
        while let Some(character) = characters.next() {
            match character {
                '\\' if characters.peek() == Some(&' ') => {
                    current.push(' ');
                    characters.next();
                }
                ' ' => {
                    if !current.is_empty() {
                        sources.insert(PathBuf::from(std::mem::take(&mut current)));
                    }
                }
                other => current.push(other),
            }
        }
        if !current.is_empty() {
            sources.insert(PathBuf::from(current));
        }
    }
    sources
}

/// The tree a package's sources may be read from: its repository when it is
/// a git dependency, since crates there include files from beside
/// themselves, and otherwise its own directory.
fn source_root(manifest_dir: &Path) -> PathBuf {
    if let Some(checkouts) = cargo_home().map(|home| home.join("git/checkouts"))
        && let Ok(inside) = manifest_dir.strip_prefix(&checkouts)
    {
        // `<repository>-<hash>/<revision>/...`
        let repository: PathBuf = inside.components().take(2).collect();
        if repository.components().count() == 2 {
            return checkouts.join(repository);
        }
    }
    manifest_dir.to_path_buf()
}

#[derive(Default)]
struct Searched {
    dependencies: Vec<PathBuf>,
    native: Vec<PathBuf>,
    /// Those of `native` the compiler also searches for crates.
    any_kind: Vec<PathBuf>,
    out_dir: Option<PathBuf>,
}

/// The directories a command line searches for crates, for native
/// libraries, and (among the second) for both, for tests.
#[cfg(test)]
pub(super) fn searched(arguments: &[String]) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    let searched = search_directories(arguments);
    (searched.dependencies, searched.native, searched.any_kind)
}

/// The directories a rustc command line searches and writes.
fn search_directories(arguments: &[String]) -> Searched {
    let mut searched = Searched::default();
    let mut arguments = arguments.iter().map(String::as_str);
    while let Some(argument) = arguments.next() {
        let search = if argument == "-L" {
            arguments.next()
        } else if let Some(value) = argument.strip_prefix("-L") {
            Some(value)
        } else if argument == "--out-dir" {
            searched.out_dir = arguments.next().map(PathBuf::from);
            None
        } else if let Some(value) = argument.strip_prefix("--out-dir=") {
            searched.out_dir = Some(PathBuf::from(value));
            None
        } else {
            None
        };
        match search.map(|value| value.split_once('=').unwrap_or(("all", value))) {
            Some(("dependency" | "crate", path)) => searched.dependencies.push(path.into()),
            // `-L` with no kind, or `all`, is what a build script's bare
            // `rustc-link-search` becomes. Cargo names the directories of
            // crates with `dependency`, so this one holds native libraries,
            // and everything in it is sent without being taken for a crate.
            // The compiler looks there for crates all the same, which
            // `plan` therefore makes sure it has none of.
            Some(("all", path)) => {
                searched.native.push(path.into());
                searched.any_kind.push(path.into());
            }
            Some((_, path)) => searched.native.push(path.into()),
            None => {}
        }
    }
    searched
}

/// Whether `directory` holds a file only a Rust crate is compiled to. A
/// dynamic library is not one: a crate's and a C library's look alike, and
/// a compilation that names one has its dependency information checked.
pub(super) fn holds_a_crate(directory: &Path) -> bool {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|kind| kind == "rmeta" || kind == "rlib")
        })
}

fn is_system(path: &Path) -> bool {
    [
        "/usr", "/lib", "/lib64", "/lib32", "/bin", "/sbin", "/etc", "/opt", "/nix",
    ]
    .iter()
    .any(|system| path.starts_with(system))
}

/// `path` without `.` and `..`, resolved by name alone. Right wherever no
/// directory on the way is a symbolic link, as in a package Cargo unpacked.
pub(super) fn normalized(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other),
        }
    }
    result
}

fn is_plain(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

/// The files and links a compilation may read, by path.
#[derive(Default)]
struct Inputs {
    /// Size and whether the file is executable.
    files: BTreeMap<PathBuf, (u64, bool)>,
    symlinks: BTreeMap<PathBuf, PathBuf>,
    bytes: u64,
}

impl Inputs {
    fn file(&mut self, path: PathBuf, metadata: &std::fs::Metadata) -> Result<()> {
        // `src/../README.md` is how rustc records an `include_str!` of a
        // file beside `src`. The sandbox holds it where that leads.
        let path = normalized(&path);
        if withheld_input(&path) {
            return Ok(());
        }
        ensure!(is_plain(&path), "{} is not a plain path", path.display());
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        if self
            .files
            .insert(path, (metadata.len(), executable))
            .is_none()
        {
            self.bytes += metadata.len();
        }
        ensure!(
            self.files.len() <= MAX_INPUT_FILES && self.bytes <= MAX_INPUT_BYTES,
            "the compilation may read too much to send"
        );
        Ok(())
    }

    /// Everything under `directory`, except version-control data, other
    /// checkouts nested in it, build output, and `skip` when that path is
    /// inside it.
    fn tree(&mut self, directory: &Path, top: bool, skip: Option<&Path>) -> Result<()> {
        if !top && (directory.join("CACHEDIR.TAG").exists() || directory.join(".git").exists()) {
            return Ok(());
        }
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if skip.is_some_and(|skip| path == skip) {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                let skipped = entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| SKIPPED_DIRECTORIES.contains(&name));
                if !skipped {
                    self.tree(&path, false, skip)?;
                }
            } else if kind.is_symlink() {
                if !withheld_input(&path) {
                    self.symlinks
                        .insert(path.clone(), std::fs::read_link(&path)?);
                }
            } else if kind.is_file() {
                self.file(path, &entry.metadata()?)?;
            }
        }
        Ok(())
    }

    /// The files directly in `directory` that `keep` accepts.
    fn listing(&mut self, directory: &Path, keep: impl Fn(&Path) -> bool) -> Result<()> {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return Ok(());
        };
        for entry in entries {
            let path = entry?.path();
            // Followed: a search directory may hold links to the real files.
            if keep(&path)
                && let Ok(metadata) = std::fs::metadata(&path)
                && metadata.is_file()
            {
                self.file(path, &metadata)?;
            }
        }
        Ok(())
    }
}

/// Content digests for these files, from the session's ledger where it has
/// them, so a file is hashed once per build and not once per compilation.
fn digests(files: &BTreeMap<PathBuf, (u64, bool)>) -> Result<Vec<CacheDigest>> {
    let cache = crate::session::file_digest_cache();
    let scope = FileDigestScope::Content;
    let identities: Vec<Option<FileIdentity>> = files
        .keys()
        .map(|path| {
            let metadata = std::fs::metadata(path).ok()?;
            FileIdentity::for_digest_cache(path, &metadata)
                .ok()
                .flatten()
        })
        .collect();
    let known: Vec<FileIdentity> = identities.iter().flatten().cloned().collect();
    let mut resolved = cache.resolve(scope, &known).into_iter();
    let mut learned = Vec::new();
    let mut digests = Vec::with_capacity(files.len());
    for (path, identity) in files.keys().zip(identities) {
        let resolution = identity.as_ref().and_then(|_| resolved.next());
        let digest = match resolution {
            Some(FileDigestResolution::Digest(digest)) => digest,
            _ => {
                let FileDigestResolution::Digest(digest) = digest_file(scope, path)
                    .wrap_err_with(|| format!("failed to read {}", path.display()))?
                else {
                    bail!("{} has no content digest", path.display());
                };
                if let Some(file) = identity {
                    learned.push(RecordedFileDigest {
                        file,
                        digest: digest.clone(),
                    });
                }
                digest
            }
        };
        ensure!(
            digest.algorithm == "blake3",
            "{} was hashed with something other than BLAKE3",
            path.display()
        );
        digests.push(digest);
    }
    cache.record(scope, learned);
    Ok(digests)
}

/// The environment for the server's compiler, and the names left out of it.
///
/// Left out are variables about this machine and process, and ones that look
/// like credentials. Leaving one out is safe because of
/// [`reads_nothing_withheld`]: rustc records every variable a crate reads.
fn environment() -> (Vec<(String, String)>, BTreeSet<String>) {
    let mut sent = Vec::new();
    let mut withheld = BTreeSet::new();
    for (name, value) in std::env::vars_os() {
        let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else {
            withheld.extend(name.to_str().map(str::to_owned));
            continue;
        };
        if is_withheld(name) {
            withheld.insert(name.to_owned());
        } else {
            sent.push((name.to_owned(), value.to_owned()));
        }
    }
    // The sandbox sets this one itself, to the directory the compiler runs
    // in, whether or not it is set here.
    withheld.insert("PWD".to_owned());
    (sent, withheld)
}

/// Whether this path, or the file a link leads to, has a credential-like name.
/// A link named as an ordinary file can still lead to a withheld file, and
/// following it would send that file's bytes.
pub(super) fn withheld_input(path: &Path) -> bool {
    is_withheld_file(path)
        || (std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
            && std::fs::canonicalize(path).is_ok_and(|target| is_withheld_file(&target)))
}

/// Whether a file name looks like a credential. The compiler may still read
/// it; that compilation then stays on the building machine.
pub(super) fn is_withheld_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower == ".env" || lower.starts_with(".env.") {
        return true;
    }
    if matches!(
        lower.as_str(),
        "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519" | ".netrc" | ".npmrc"
    ) {
        return true;
    }
    // A Rust source file's name is a module name, not a place a secret is
    // kept: `syn/src/token.rs`, `quote/src/to_tokens.rs` and
    // `tokio-util/src/sync/cancellation_token.rs` are code. Withholding one
    // makes the server's compiler fail on `mod token;` and the compilation
    // run here after all, so those crates would never be sent.
    if lower.ends_with(".rs") {
        return false;
    }
    let upper = name.to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "API_KEY",
        "PRIVATE_KEY",
    ]
    .iter()
    .any(|mark| upper.contains(mark))
        || upper.ends_with("_KEY")
        || upper.ends_with(".PEM")
        || upper.ends_with(".KEY")
}

/// Open a planned input only while its content is still a regular file inside
/// the directories this compilation may send.
///
/// Planning records the path Cargo named. A search directory or a dependency
/// source may name that file through a link, and the digest is the target's.
pub(super) fn open_planned_input(path: &Path, roots: &[PathBuf]) -> Result<std::fs::File> {
    let metadata = std::fs::symlink_metadata(path)
        .wrap_err_with(|| format!("failed to read {}", path.display()))?;
    let kind = metadata.file_type();
    ensure!(
        kind.is_file() || kind.is_symlink(),
        "{} is no longer a regular file",
        path.display()
    );
    let mut resolved = Resolved::default();
    ensure!(
        resolved.is_inside(path, roots),
        "{} is no longer inside what may be sent",
        path.display()
    );
    if kind.is_symlink() {
        let target = std::fs::canonicalize(path)
            .wrap_err_with(|| format!("failed to read {}", path.display()))?;
        ensure!(
            !is_withheld_file(&target),
            "{} leads to a file that is not sent to build servers",
            path.display()
        );
        ensure!(
            std::fs::symlink_metadata(&target)
                .wrap_err_with(|| format!("failed to read {}", path.display()))?
                .file_type()
                .is_file(),
            "{} is no longer a regular file",
            path.display()
        );
        ensure!(
            resolved.is_inside(&target, roots),
            "{} is no longer inside what may be sent",
            path.display()
        );
    }
    std::fs::File::open(path).wrap_err_with(|| format!("failed to read {}", path.display()))
}

/// Copy the opened input and accept it only when the copy still has the
/// digest that was offered. The copy is what gets sent.
fn snapshot_planned_input(
    file: &mut std::fs::File,
    path: &Path,
    expected: &CacheDigest,
) -> Result<std::fs::File> {
    let mut snapshot = tempfile::tempfile()
        .wrap_err_with(|| format!("failed to hold {} while it is sent", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut size = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        snapshot.write_all(&buffer[..read])?;
        size += read as u64;
        ensure!(
            size <= expected.size,
            "{} changed while it was being sent",
            path.display()
        );
    }
    ensure!(
        size == expected.size && hasher.finalize().to_hex().as_str() == expected.hash,
        "{} changed while it was being sent",
        path.display()
    );
    snapshot.seek(SeekFrom::Start(0))?;
    Ok(snapshot)
}

fn is_withheld(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    LOCAL_VARIABLES.contains(&name)
        || name.starts_with("MBX_")
        || [
            "TOKEN",
            "SECRET",
            "PASSWORD",
            "PASSWD",
            "CREDENTIAL",
            "API_KEY",
            "PRIVATE_KEY",
        ]
        .iter()
        .any(|mark| upper.contains(mark))
        || upper.ends_with("_KEY")
}

/// Fail if the crate read a variable the server's compiler was not given.
/// What it compiled then is not what this machine would have.
///
/// A file that cannot be read says nothing about what the crate read, and
/// that is a failure too.
/// Fail if the crate read a file whose name looks like a credential.
fn reads_no_withheld_files(dep_info: &Path) -> Result<()> {
    let text = std::fs::read(dep_info)
        .wrap_err_with(|| format!("{} could not be read", dep_info.display()))?;
    let text = String::from_utf8_lossy(&text);
    for source in dep_info_sources(&text) {
        ensure!(
            !withheld_input(&source),
            "the crate reads {}, which is not sent to build servers",
            source.display()
        );
    }
    Ok(())
}

fn reads_nothing_withheld(dep_info: &Path, withheld: &BTreeSet<String>) -> Result<()> {
    let text = std::fs::read(dep_info)
        .wrap_err_with(|| format!("{} could not be read", dep_info.display()))?;
    // A path in it need not be UTF-8. A variable's name is kept as it is.
    let text = String::from_utf8_lossy(&text);
    for line in text.lines() {
        if let Some(variable) = line.strip_prefix("# env-dep:") {
            let name = variable.split_once('=').map_or(variable, |(name, _)| name);
            ensure!(
                !withheld.contains(name),
                "the crate reads {name}, which is not sent to build servers"
            );
        }
    }
    Ok(())
}

/// Until when the note left at `path` applies, in milliseconds.
fn hint_until(path: &Path) -> Option<u128> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse::<u128>().ok())
}

/// Whether a note left at `path` still applies.
pub(super) fn hint_active(path: &Path) -> bool {
    hint_until(path).is_some_and(|until| now_ms() < until)
}

/// Leave a note at `path` for every build on this machine. Returns whether
/// none was in force, which is when to say something about it.
///
/// A note is never cut short. Offers overlap, so the answer that says a
/// server is busy for half a second can come after the one that found it too
/// slow to ask for a minute, and the longer of the two has to stand.
pub(super) fn set_hint(path: &Path, lasts: Duration, reason: &str) -> bool {
    let now = now_ms();
    let until = now + lasts.as_millis();
    let standing = hint_until(path).filter(|standing| now < *standing);
    if standing.is_some_and(|standing| standing >= until) {
        return false;
    }
    let written = (|| -> std::io::Result<()> {
        let directory = path.parent().expect("a hint has a directory");
        std::fs::create_dir_all(directory)?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        write!(temporary, "{until} {reason}")?;
        temporary.persist(path)?;
        Ok(())
    })();
    standing.is_none() && written.is_ok()
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis())
}

/// One line of `build-server/client/log/compilations.jsonl`.
#[derive(Serialize, Default)]
struct Record {
    time_ms: u64,
    server: String,
    crate_name: String,
    /// `remote`, or why the compilation ran here after all.
    outcome: String,
    /// Waiting in the local queue before a server accepted.
    waited_ms: u64,
    asking_ms: u64,
    plan_ms: u64,
    send_ms: u64,
    inputs: u64,
    sent: u64,
    sent_bytes: u64,
    server_receive_ms: u64,
    server_prepare_ms: u64,
    compile_ms: u64,
    received_bytes: u64,
    total_ms: u64,
    /// The first error the compiler reported on the server, when it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    server_error: Option<String>,
}

/// `text` without the escape sequences a terminal colors it with.
fn strip_ansi(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character != '\u{1b}' {
            plain.push(character);
            continue;
        }
        // CSI: `ESC [`, parameters, and a final byte from `@` to `~`.
        if characters.next() == Some('[') {
            for code in characters.by_ref() {
                if ('@'..='~').contains(&code) {
                    break;
                }
            }
        }
    }
    plain
}

/// The longest error [`Record`] keeps.
const SERVER_ERROR_CHARS: usize = 500;

/// The first error in a compiler's standard error, which holds JSON
/// diagnostics when Cargo asked for them and plain text otherwise.
pub(super) fn first_error(stderr: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Diagnostic {
        level: String,
        message: String,
    }
    let text = strip_ansi(&String::from_utf8_lossy(stderr));
    let error = text
        .lines()
        .find_map(|line| {
            serde_json::from_str::<Diagnostic>(line)
                .ok()
                .filter(|diagnostic| diagnostic.level.starts_with("error"))
                .map(|diagnostic| diagnostic.message)
        })
        .or_else(|| {
            text.lines()
                .find(|line| line.starts_with("error"))
                .or_else(|| text.lines().find(|line| !line.trim().is_empty()))
                .map(str::to_owned)
        })?;
    // A JSON message can carry color codes of its own, escaped until decoded.
    Some(
        strip_ansi(&error)
            .chars()
            .take(SERVER_ERROR_CHARS)
            .collect(),
    )
}

impl Record {
    fn append(mut self, state: &Path) {
        self.time_ms = u64::try_from(now_ms()).unwrap_or(u64::MAX);
        let path = state.join("log").join("compilations.jsonl");
        if std::fs::metadata(&path).is_ok_and(|metadata| metadata.len() > LOG_BYTES) {
            let _ = std::fs::rename(&path, path.with_extension("jsonl.1"));
        }
        let Ok(mut line) = serde_json::to_vec(&self) else {
            return;
        };
        line.push(b'\n');
        // One write of one line, so concurrent compilations do not interleave.
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = file.write_all(&line);
        }
    }
}
