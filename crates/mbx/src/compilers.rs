//! Which Rust compilers this machine no longer has, for target cleanup.
//!
//! A unit, or a crate's incremental state, can only be used by the compiler
//! that built it. Once that compiler is gone, as the previous stable is after
//! `rustup update`, nothing can use what it built. That is the one case where
//! target cleanup knows a unit is dead instead of inferring it from disuse.
//!
//! The record names a compiler by its version line, which carries no host or
//! place. A container or another machine sharing a target can still run a
//! version this one no longer has, and nothing here can see it. So what a
//! build used after a collection first found its compiler missing is
//! evidence that the compiler is still somewhere, and is not judged by this
//! record: see [`Compilers::outlived`].
//!
//! Getting it wrong would empty a target directory, so a compiler counts as
//! gone only when all of this holds:
//!
//! - a collection once found it installed, at a path recorded here. A compiler
//!   mbx never saw is never judged, so one that lives where mbx does not look
//!   costs nothing but the space its units take;
//! - the collection that removes what it built saw for itself that it left
//!   every one of those paths. Every path a compiler was ever found at is
//!   asked again, whatever the environment of the collection that asks, so a
//!   collection started from a shell with another `RUSTUP_HOME` or `PATH`
//!   adds compilers and never loses one. A path counts as left when the
//!   compiler there now reports another version, as after `rustup update`,
//!   or when its toolchain directory is gone while a toolchain beside it
//!   still answers, as after `rustup toolchain uninstall`. A path that runs
//!   through a link, such as `/opt/rust/current/bin/rustc`, says so only
//!   for the link: the compiler it led to is recorded and asked as well, so
//!   switching the link does not make a version that is still installed
//!   look gone;
//! - an earlier collection, at least [`GONE_AFTER`] before, saw the same, and
//!   none in between found the compiler, so a toolchain being reinstalled is
//!   not mistaken for one that left.
//!
//! Anything else is not knowing, and not knowing removes nothing. A path
//! that is missing with nothing beside it to say its directory is there, as
//! every path is while a home or a volume is not mounted, a file that is
//! there and does not answer, a link whose destination is missing: each
//! leaves its compiler unjudged by that collection. When no compiler answers
//! at all, nothing is learned and nothing changes.
//!
//! The day is counted on the wall clock, the only clock two collections
//! share. One that was behind when a compiler was first found missing, and
//! is set right afterwards, lets the next collection judge at once. Both
//! collections still saw the compiler gone from every path, so the price is
//! what the day guards against: a rebuild after a toolchain is reinstalled.
//!
//! The record alone never says a compiler is gone. It holds when each was
//! first found missing; the verdict is [`refresh`]'s, for the collection it
//! ran in.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

const STATE_FILE: &str = "compilers/v1.json";
const STATE_VERSION: u8 = 2;
/// How long a compiler stays missing before what it built is removed.
pub(crate) const GONE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a compiler no collection has found is remembered. Anything it
/// built has aged out of every target by then, and the record must not grow
/// without bound.
const FORGET_AFTER: Duration = Duration::from_secs(90 * 24 * 60 * 60);

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    version: u8,
    /// Every version line a compiler reported, such as
    /// `rustc 1.100.1 (20ddd0171 2026-11-25)`.
    #[serde(default)]
    versions: BTreeMap<String, Seen>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Seen {
    /// When a collection last found a compiler reporting this version.
    seen_secs: u64,
    /// When a collection first saw that it had left every path, since it was
    /// last found.
    #[serde(default)]
    missing_since: Option<u64>,
    /// Every path a compiler reporting this version was found at. Each is
    /// asked again by every collection, and the version is judged only by
    /// what all of them say.
    #[serde(default)]
    paths: BTreeSet<String>,
}

/// The compiler versions that are gone, as [`refresh`] judged them for one
/// collection.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Compilers {
    /// Version lines without their `rustc ` prefix, which is how incremental
    /// state names its compiler, each with when a collection first found it
    /// missing from every path, in seconds since the epoch.
    gone: BTreeMap<String, u64>,
    /// When the collection that judged them ran, on the same clock.
    judged: u64,
}

impl Compilers {
    /// No compiler is known to be gone, so nothing is removed on that ground.
    pub(crate) fn none() -> Self {
        Self::default()
    }

    /// `versions` gone since after anything a test builds was last used,
    /// judged long enough after that for any rule to apply.
    #[cfg(test)]
    pub(crate) fn gone<'a>(versions: impl IntoIterator<Item = &'a str>) -> Self {
        const LATER: u64 = 4_000_000_000;
        Self::gone_since(versions, LATER, LATER + 30 * 24 * 60 * 60)
    }

    /// `versions` first found missing at `since` and judged gone at
    /// `judged`, both in seconds since the epoch.
    #[cfg(test)]
    pub(crate) fn gone_since<'a>(
        versions: impl IntoIterator<Item = &'a str>,
        since: u64,
        judged: u64,
    ) -> Self {
        Self {
            gone: versions
                .into_iter()
                .map(|version| (release(version).to_string(), since))
                .collect(),
            judged,
        }
    }

    pub(crate) fn any_gone(&self) -> bool {
        !self.gone.is_empty()
    }

    /// Whether the compiler reporting `version` is gone. Takes the line with
    /// or without its `rustc ` prefix.
    #[cfg(test)]
    pub(crate) fn is_gone(&self, version: &str) -> bool {
        self.gone.contains_key(release(version))
    }

    /// Whether what the compiler reporting `version` built, last used at
    /// `used`, is dead: that compiler is gone, and no build used it after a
    /// collection first found the compiler missing, at least `settle` more
    /// than [`GONE_AFTER`] before this verdict. Takes the line with or
    /// without its `rustc ` prefix.
    ///
    /// A use after the compiler went missing here was made by a compiler of
    /// that version somewhere else, such as a container sharing the target,
    /// so it keeps what that compiler built. `settle` is for a `used` that
    /// trails the real last use, as an access time under `relatime` does by
    /// up to a day: once that much more has passed, anything used since the
    /// compiler went missing shows a later `used`, or was last used at least
    /// that long ago.
    pub(crate) fn outlived(&self, version: &str, used: SystemTime, settle: Duration) -> bool {
        let Some(&since) = self.gone.get(release(version)) else {
            return false;
        };
        let used = used
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |used| used.as_secs());
        used <= since
            && self.judged.saturating_sub(since)
                >= GONE_AFTER.as_secs().saturating_add(settle.as_secs())
    }
}

fn release(version: &str) -> &str {
    version.strip_prefix("rustc ").unwrap_or(version).trim()
}

fn state_path(root: &Path) -> PathBuf {
    root.join(STATE_FILE)
}

fn read(root: &Path) -> State {
    std::fs::read(state_path(root))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<State>(&bytes).ok())
        .filter(|state| state.version == STATE_VERSION)
        .unwrap_or_default()
}

#[cfg(test)]
thread_local! {
    /// The compilers a test's machine has, by path, with what each answers.
    /// `None` is a machine [`refresh`] does not look at.
    static MACHINE: std::cell::RefCell<Option<BTreeMap<PathBuf, Option<String>>>> =
        const { std::cell::RefCell::new(None) };
}

/// Have [`refresh`] find `machine`'s compilers on this thread, for a test
/// that collects through [`crate::target::collect`].
#[cfg(test)]
pub(crate) fn pretend_installed(machine: BTreeMap<PathBuf, Option<String>>) {
    MACHINE.set(Some(machine));
}

/// Ask every compiler mbx can find for its version, and say which of the
/// versions recorded under `root` are gone for the collection at `now`.
///
/// `record` writes what was learned, for later collections to count their
/// day from. A preview passes `false` and judges the same way without it.
///
/// Costs one `rustc -V` for each compiler, a few milliseconds apiece, so it
/// runs in the collector and never in a build.
pub(crate) fn refresh(root: &Path, now: u64, record: bool) -> Compilers {
    // Unit tests collect in scratch roots and must not depend on, or wait
    // for, the toolchains of the machine that runs them.
    #[cfg(test)]
    {
        MACHINE.with_borrow(|machine| match machine {
            Some(machine) => refresh_with(
                root,
                machine.keys().cloned(),
                |path| machine.get(path).cloned().flatten(),
                now,
                record,
            ),
            None => Compilers::none(),
        })
    }
    #[cfg(not(test))]
    refresh_with(root, installed(), version_line, now, record)
}

/// What asking a path a version was found at says about that version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sighting {
    /// A compiler there reports the version.
    Present,
    /// The version is no longer there: the compiler reports another, or its
    /// toolchain was removed from among others that are still there.
    Left,
    /// Nothing answered, and nothing shows that a compiler was removed.
    Unknown,
}

/// The directory a compiler's toolchain is one of several in:
/// `~/.rustup/toolchains` for `~/.rustup/toolchains/<name>/bin/rustc`. The
/// top of a filesystem holds mount points and unrelated trees, so it is
/// never one.
fn toolchains_directory(compiler: &Path) -> Option<&Path> {
    let directory = compiler.parent()?.parent()?.parent()?;
    directory.parent().map(|_| directory)
}

/// Whether the toolchain `compiler` was in has been removed: nothing is left
/// at its directory, not even a link, and a compiler of another toolchain in
/// the same directory answered, so that directory is there to be looked in.
fn toolchain_removed(compiler: &Path, answers: &BTreeMap<PathBuf, Option<String>>) -> bool {
    let (Some(toolchain), Some(toolchains)) = (
        compiler.parent().and_then(Path::parent),
        toolchains_directory(compiler),
    ) else {
        return false;
    };
    let absent = std::fs::symlink_metadata(toolchain)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    absent
        && answers.iter().any(|(other, answer)| {
            answer.is_some() && other != compiler && toolchains_directory(other) == Some(toolchains)
        })
}

/// The file `compiler` leads to, where a link on the way makes that another
/// path than its own.
fn destination(compiler: &Path) -> Option<PathBuf> {
    let resolved =
        crate::target_plain::without_verbatim_prefix(std::fs::canonicalize(compiler).ok()?);
    (resolved != compiler && resolved.to_str().is_some()).then_some(resolved)
}

/// [`refresh`] with the places to look and the way to ask supplied.
pub(crate) fn refresh_with(
    root: &Path,
    found: impl IntoIterator<Item = PathBuf>,
    mut ask: impl FnMut(&Path) -> Option<String>,
    now: u64,
    record: bool,
) -> Compilers {
    let mut state = read(root);
    state.version = STATE_VERSION;
    let mut paths = state
        .versions
        .values()
        .flat_map(|seen| seen.paths.iter().map(PathBuf::from))
        .collect::<BTreeSet<_>>();
    // A path that is not UTF-8 cannot be recorded, and a compiler mbx could
    // not find again later must not be learned in the first place.
    paths.extend(found.into_iter().filter(|path| path.to_str().is_some()));
    // A link can be switched to another compiler while the one it led to
    // stays installed. That one is asked under its own path too, and so
    // recorded for the version it reports.
    let destinations = paths
        .iter()
        .filter_map(|path| destination(path))
        .collect::<Vec<_>>();
    paths.extend(destinations);
    let answers = paths
        .into_iter()
        .map(|path| {
            let answer = ask(&path);
            (path, answer)
        })
        .collect::<BTreeMap<_, _>>();
    // Nothing answered: an unmounted home or a broken environment looks
    // exactly like every compiler having left.
    if answers.values().all(Option::is_none) {
        return Compilers::none();
    }
    for (path, version) in &answers {
        if let (Some(version), Some(path)) = (version, path.to_str()) {
            let seen = state.versions.entry(version.clone()).or_default();
            seen.seen_secs = now;
            seen.missing_since = None;
            seen.paths.insert(path.to_string());
        }
    }
    let sighting = |path: &str, version: &str| match answers.get(Path::new(path)) {
        Some(Some(reported)) if reported == version => Sighting::Present,
        Some(Some(_)) => Sighting::Left,
        Some(None) if toolchain_removed(Path::new(path), &answers) => Sighting::Left,
        _ => Sighting::Unknown,
    };
    let mut gone = BTreeMap::new();
    for (version, seen) in &mut state.versions {
        let sightings = seen
            .paths
            .iter()
            .map(|path| sighting(path, version))
            .collect::<Vec<_>>();
        if sightings.contains(&Sighting::Present) {
            // Where the version is found, a path whose compiler reports
            // another now has nothing more to say about it.
            seen.paths
                .retain(|path| !matches!(answers.get(Path::new(path)), Some(Some(reported)) if reported != version));
            continue;
        }
        // One path that cannot be told leaves the whole version unjudged,
        // and the record as it was.
        if sightings.is_empty() || sightings.contains(&Sighting::Unknown) {
            continue;
        }
        let since = *seen.missing_since.get_or_insert(now);
        if now.saturating_sub(since) >= GONE_AFTER.as_secs() {
            gone.insert(release(version).to_string(), since);
        }
    }
    state
        .versions
        .retain(|_, seen| now.saturating_sub(seen.seen_secs) < FORGET_AFTER.as_secs());
    if record {
        match serde_json::to_vec_pretty(&state) {
            Ok(bytes) => {
                if let Err(error) = crate::util::write_advisory(&state_path(root), &bytes) {
                    log::debug!("the installed compilers were not recorded: {error:#}");
                }
            }
            Err(error) => log::debug!("the installed compilers were not recorded: {error}"),
        }
    }
    Compilers { gone, judged: now }
}

/// Where compilers are looked for: every rustup toolchain, the compiler
/// `RUSTC` names, and those on `PATH`.
#[cfg_attr(test, allow(dead_code))]
fn installed() -> Vec<PathBuf> {
    let executable = format!("rustc{}", std::env::consts::EXE_SUFFIX);
    let mut found = Vec::new();
    let homes = [
        std::env::var_os("RUSTUP_HOME").map(PathBuf::from),
        dirs::home_dir().map(|home| home.join(".rustup")),
    ];
    for home in homes.into_iter().flatten() {
        let Ok(toolchains) = std::fs::read_dir(home.join("toolchains")) else {
            continue;
        };
        found.extend(
            toolchains
                .flatten()
                .map(|toolchain| toolchain.path().join("bin").join(&executable))
                .filter(|compiler| compiler.is_file()),
        );
    }
    if let Some(compiler) = std::env::var_os("RUSTC")
        .map(PathBuf::from)
        .filter(|compiler| compiler.is_absolute())
    {
        found.push(compiler);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        found.extend(
            std::env::split_paths(&paths)
                .map(|directory| directory.join(&executable))
                .filter(|compiler| compiler.is_absolute() && compiler.is_file()),
        );
    }
    // A rustup proxy or a version manager's shim picks a compiler when it
    // runs, and a proxy asked for its version can install the toolchain a
    // checkout names. Only a toolchain's own compiler is asked.
    found.retain(|compiler| crate::rustc::compiler_driver_library(compiler).is_some());
    found
}

/// The first line `rustc -V` prints, which is what the compiler writes into
/// the metadata and the incremental state it produces.
#[cfg_attr(test, allow(dead_code))]
fn version_line(compiler: &Path) -> Option<String> {
    let output = Command::new(compiler)
        .arg("-V")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8(output.stdout).ok()?;
    let line = line.lines().next()?.trim();
    line.starts_with("rustc ").then(|| line.to_string())
}

#[cfg(test)]
#[path = "compilers_tests.rs"]
mod tests;
