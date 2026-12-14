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
use std::path::PathBuf;

pub(crate) mod client;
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
}

/// Where a toolchain keeps the standard library's sources, when it has them.
pub(crate) const RUST_SRC: &str = "lib/rustlib/src/rust/library";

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
    Refused { reason: String },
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
    /// Server: the compiler is still running. Sent every few seconds while
    /// there is nothing else to say, so that silence means something is wrong.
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

/// Run `mbx build-server`: serve one compilation on standard input and output.
pub(crate) fn serve(config: &crate::config::Config) -> eyre::Result<std::process::ExitCode> {
    #[cfg(target_os = "linux")]
    {
        worker::serve(config)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = config;
        eyre::bail!("a build server must run Linux; this machine can still send work to one")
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
