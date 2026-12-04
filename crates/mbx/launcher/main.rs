//! The program mbx leaves at a build script's path on Windows.
//!
//! Cargo needs an executable at that path, and one file per build script,
//! because it reads each one's modification time to decide freshness. A copy
//! of mbx itself works but is expensive: Windows scans every new executable
//! before its first run, and the cost grows with the file. This launcher is
//! the small file that sits there instead. It starts the mbx pinned under the
//! Cargo profile, tells it which build script it stands in for, and exits
//! with its status.
//!
//! The launcher finds that mbx by a path relative to itself, so a target
//! directory that moves keeps working. When the pinned mbx is gone it runs the
//! preserved build script directly, which is what a build without mbx does.
//!
//! This file is compiled on its own with nothing but the standard library, so
//! it cannot use anything from the mbx crate. The names it shares with mbx are
//! repeated here and a test holds the two copies together.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The variable that tells mbx which build script it was started for.
pub(crate) const SHIM_PATH_ENV: &str = "MBX_BUILD_SCRIPT_SHIM_PATH";
/// What mbx appends to a build script's name when it preserves the real one.
pub(crate) const REAL_SUFFIX: &str = ".mbx-real";
/// The directory under a Cargo profile that holds the pinned mbx binaries.
pub(crate) const SHIMS_DIRECTORY: &str = ".mbx-build-script-shims";

/// The length of the name of a pinned mbx's directory.
pub(crate) const IDENTITY_LENGTH: usize = 16;
const TRAILER_MAGIC: &[u8; 8] = b"MBXLNCH1";
/// The bytes mbx appends to each installed launcher: the pinned mbx's
/// directory name, then the magic.
pub(crate) const TRAILER_LENGTH: usize = IDENTITY_LENGTH + TRAILER_MAGIC.len();

/// A build-script executable sits at most this many directories below its
/// Cargo profile: `<profile>/build/<package>/<hash>/out/<name>` from Cargo
/// 1.100, `<profile>/build/<unit>/<name>` before.
const PROFILE_SEARCH_DEPTH: usize = 5;

/// What the launcher runs in place of itself.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// The pinned mbx, which consults the cache and runs the build script on
    /// a miss.
    Mbx(PathBuf),
    /// The preserved build script itself, because no pinned mbx was found.
    Real(PathBuf),
}

// Unused where mbx includes this file as a module.
#[allow(dead_code)]
fn main() {
    let launcher = match std::env::current_exe() {
        Ok(launcher) => launcher,
        Err(error) => fail(&format!(
            "the build-script launcher cannot find itself: {error}"
        )),
    };
    let Some(plan) = plan(&launcher) else {
        fail("the preserved build script is missing");
    };
    let mut command = match &plan {
        Plan::Mbx(mbx) => {
            let mut command = Command::new(mbx);
            command.env(SHIM_PATH_ENV, &launcher);
            command
        }
        Plan::Real(real) => {
            let mut command = Command::new(real);
            command.env_remove(SHIM_PATH_ENV);
            command
        }
    };
    command.args(std::env::args_os().skip(1));
    match command.status() {
        // A process killed by a signal has no code. That happens only off
        // Windows, where this launcher is not installed.
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => {
            let program = match &plan {
                Plan::Mbx(path) | Plan::Real(path) => path.display(),
            };
            fail(&format!("failed to execute {program}: {error}"))
        }
    }
}

#[allow(dead_code)]
fn fail(message: &str) -> ! {
    eprintln!("mbx[error]: {message}");
    std::process::exit(1)
}

/// Decide what the launcher at `launcher` runs, or `None` when neither a
/// pinned mbx nor the preserved build script is there.
pub(crate) fn plan(launcher: &Path) -> Option<Plan> {
    let real = real_build_script(launcher);
    // Without the preserved build script mbx could do nothing but fail, so
    // look for mbx only once it is known to be there.
    if real.is_some()
        && let Some(identity) = installed_identity(launcher)
        && let Some(mbx) = pinned_mbx(launcher, &identity)
    {
        return Some(Plan::Mbx(mbx));
    }
    real.map(Plan::Real)
}

/// The trailer mbx appends to the launcher's bytes when it installs one for
/// the mbx pinned in the directory named `identity`. `None` when the name is
/// not one a launcher can carry.
// Unused in the launcher itself, which only reads trailers.
#[allow(dead_code)]
pub(crate) fn trailer(identity: &str) -> Option<[u8; TRAILER_LENGTH]> {
    if !is_identity(identity.as_bytes()) {
        return None;
    }
    let mut trailer = [0; TRAILER_LENGTH];
    trailer[..IDENTITY_LENGTH].copy_from_slice(identity.as_bytes());
    trailer[IDENTITY_LENGTH..].copy_from_slice(TRAILER_MAGIC);
    Some(trailer)
}

/// The pinned mbx directory named at the end of a launcher's bytes.
pub(crate) fn trailer_identity(bytes: &[u8]) -> Option<&str> {
    let trailer = bytes.len().checked_sub(TRAILER_LENGTH)?;
    let (identity, magic) = bytes[trailer..].split_at(IDENTITY_LENGTH);
    if magic != TRAILER_MAGIC || !is_identity(identity) {
        return None;
    }
    std::str::from_utf8(identity).ok()
}

/// A pinned directory's name is lowercase hexadecimal, so a damaged trailer
/// cannot name a path outside the shims directory.
fn is_identity(identity: &[u8]) -> bool {
    identity.len() == IDENTITY_LENGTH
        && identity
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

/// Read the pinned mbx directory's name from the end of the installed
/// launcher file.
fn installed_identity(launcher: &Path) -> Option<String> {
    let mut file = std::fs::File::open(launcher).ok()?;
    file.seek(SeekFrom::End(-(TRAILER_LENGTH as i64))).ok()?;
    let mut trailer = [0; TRAILER_LENGTH];
    file.read_exact(&mut trailer).ok()?;
    trailer_identity(&trailer).map(str::to_owned)
}

/// The mbx pinned for this launcher, in the nearest directory above it that
/// has one.
pub(crate) fn pinned_mbx(launcher: &Path, identity: &str) -> Option<PathBuf> {
    let name = format!("mbx{}", std::env::consts::EXE_SUFFIX);
    launcher
        .ancestors()
        .skip(1)
        .take(PROFILE_SEARCH_DEPTH)
        .map(|directory| directory.join(SHIMS_DIRECTORY).join(identity).join(&name))
        .find(|candidate| candidate.is_file())
}

/// The build script mbx preserved when it installed this launcher.
///
/// Cargo runs an un-hashed hard link named `build-script-build`, while rustc
/// produced, and mbx preserved, the hashed `build_script_build-<unit>` beside
/// it. mbx's `find_build_script_real_path` applies the same rule.
pub(crate) fn real_build_script(launcher: &Path) -> Option<PathBuf> {
    let mut direct = OsString::from(launcher);
    direct.push(REAL_SUFFIX);
    let direct = PathBuf::from(direct);
    if direct.is_file() {
        return Some(direct);
    }
    let stem = launcher.file_stem()?.to_str()?;
    let target = stem
        .strip_prefix("build-script-")
        .or_else(|| stem.strip_prefix("build_script_"))
        .filter(|target| !target.is_empty())?;
    let prefix = format!("build_script_{}-", target.replace('-', "_"));
    let mut matches = std::fs::read_dir(launcher.parent()?)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(REAL_SUFFIX))
        });
    let found = matches.next()?;
    // Two preserved scripts of one name cannot be told apart from here.
    matches.next().is_none().then_some(found)
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
