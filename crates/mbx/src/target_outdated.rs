//! Units of dependency versions a checkout's `Cargo.lock` no longer lists.
//!
//! Bumping a dependency leaves the old version's units behind, along with the
//! units of everything built on it. [`crate::target_units`] removes them once
//! they reach `target.max_age`; the lockfile says much sooner that no build of
//! the checkout as it is now can use them.
//!
//! Nothing is judged against a lockfile until a build has succeeded with it
//! and it has stayed the one built for a while, which a stamp in the managed
//! target records. So a checkout that moves between two lockfiles during a
//! day keeps both. The unit must also have gone untouched for a while. Where
//! the filesystem records access times, that keeps whatever something else
//! building into the directory still reads; elsewhere only writes count, and
//! such a unit is compiled or restored again. Neither depends on access times
//! being recorded, because it is the lockfile that says what is unused.

use mbx_cache_core::CacheDigest;
use mbx_cache_store::checkout_reads;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Records, in a managed target directory, which `Cargo.lock` the last build
/// that succeeded there used. Its modification time is when builds there
/// started using that lockfile, since it is only rewritten for another one.
const STAMP: &str = ".mbx-built-lockfile";

/// Whether any build into `view` has recorded its lockfile.
pub(crate) fn recorded(view: &Path) -> bool {
    view.join(STAMP).is_file()
}

/// Identifies the `Cargo.lock` of `workspace_root` as it is now.
pub(crate) fn lockfile_digest(workspace_root: &Path) -> std::io::Result<String> {
    let lockfile = std::fs::read(workspace_root.join("Cargo.lock"))?;
    Ok(CacheDigest::blake3(&lockfile).hash)
}

/// Note that a build into `view` succeeded with the lockfile `digest` names.
pub(crate) fn record_build(view: &Path, digest: &str) -> std::io::Result<()> {
    let stamp = view.join(STAMP);
    if std::fs::read_to_string(&stamp).is_ok_and(|recorded| recorded == digest) {
        return Ok(());
    }
    let mut staged = tempfile::NamedTempFile::new_in(view)?;
    staged.write_all(digest.as_bytes())?;
    staged.persist(&stamp).map_err(|error| error.error)?;
    Ok(())
}

/// The package versions in a lockfile that a build has succeeded with.
#[derive(Debug, Default)]
pub(crate) struct LockedPackages(HashMap<String, HashSet<String>>);

impl LockedPackages {
    /// The packages of `workspace_root`'s lockfile, if the last successful
    /// build into `view` used it as it is now, and one already had before
    /// `settled`.
    ///
    /// This runs in a collection, for every checkout with a managed target,
    /// so a lockfile that cannot be read in time counts as one that cannot be
    /// read: see [`mbx_cache_store::checkout_reads`].
    pub(crate) fn built(view: &Path, workspace_root: &Path, settled: SystemTime) -> Option<Self> {
        Self::built_within(view, workspace_root, settled, checkout_reads::LIMIT)
    }

    pub(crate) fn built_within(
        view: &Path,
        workspace_root: &Path,
        settled: SystemTime,
        limit: Duration,
    ) -> Option<Self> {
        let stamp = view.join(STAMP);
        if std::fs::metadata(&stamp).ok()?.modified().ok()? > settled {
            return None;
        }
        let recorded = std::fs::read_to_string(stamp).ok()?;
        let lockfile =
            checkout_reads::read_within(&workspace_root.join("Cargo.lock"), limit).ok()?;
        if CacheDigest::blake3(&lockfile).hash != recorded {
            return None;
        }
        Self::parse(std::str::from_utf8(&lockfile).ok()?)
    }

    pub(crate) fn parse(lockfile: &str) -> Option<Self> {
        let lock = lockfile.parse::<toml::Table>().ok()?;
        let mut packages = HashMap::<String, HashSet<String>>::new();
        for package in lock.get("package")?.as_array()? {
            let name = package.get("name")?.as_str()?;
            let version = package.get("version")?.as_str()?;
            packages
                .entry(name.to_owned())
                .or_default()
                .insert(version.to_owned());
        }
        Some(Self(packages))
    }

    /// Whether `dep_info` shows a unit of `package` built from registry
    /// versions the lockfile has replaced with others. A package the lockfile
    /// does not name at all says nothing: a crate with a lockfile of its own
    /// may build into this directory.
    fn replaces(&self, package: &str, dep_info: &str) -> bool {
        let Some(locked) = self.0.get(package) else {
            return false;
        };
        let built = registry_versions(package, dep_info);
        !built.is_empty() && built.iter().all(|version| !locked.contains(version))
    }
}

/// The versions of `package` whose registry sources `dep_info` names, as in
/// `<cargo home>/registry/src/<index>/<package>-<version>/src/lib.rs`.
fn registry_versions(package: &str, dep_info: &str) -> HashSet<String> {
    // Windows writes the separators as backslashes.
    dep_info
        .replace('\\', "/")
        .split("/registry/src/")
        .skip(1)
        .filter_map(|rest| {
            let version = rest
                .split('/')
                .nth(1)?
                .strip_prefix(package)?
                .strip_prefix('-')?;
            // `foo-bar-1.0.0` is not version `bar-1.0.0` of `foo`.
            let mut parts = version.splitn(3, '.');
            (0..3)
                .all(|_| {
                    parts
                        .next()
                        .is_some_and(|part| part.starts_with(|c: char| c.is_ascii_digit()))
                })
                .then(|| version.to_owned())
        })
        .collect()
}

/// A unit nothing has used lately, as far as this judgement needs it.
struct Candidate {
    path: PathBuf,
    /// The fingerprint hashes this unit holds.
    hashes: Vec<u64>,
    /// The fingerprint hashes of what it was built against.
    dependencies: Vec<u64>,
    outdated: bool,
}

/// The units in `profile`, last used before `cutoff`, that `locked` has left
/// behind: those built from a replaced version, and those built against one,
/// directly or through other such units.
pub(crate) fn units(profile: &Path, locked: &LockedPackages, cutoff: SystemTime) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for package in subdirectories(&profile.join("build")) {
        let Some(name) = package.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        for path in subdirectories(&package) {
            let fingerprint = path.join("fingerprint");
            // Asked before anything below reads the fingerprint.
            if !fingerprint.is_dir() || crate::target_units::last_use(&fingerprint) >= cutoff {
                continue;
            }
            let outdated = files(&path.join("out"))
                .filter(|file| file.extension().is_some_and(|extension| extension == "d"))
                .filter_map(|file| read_without_use(&file))
                .any(|dep_info| locked.replaces(name, &dep_info));
            candidates.push(Candidate {
                path,
                hashes: Vec::new(),
                dependencies: Vec::new(),
                outdated,
            });
        }
    }
    // A profile with nothing replaced ends here, without reading a fingerprint.
    if !candidates.iter().any(|candidate| candidate.outdated) {
        return Vec::new();
    }
    for candidate in &mut candidates {
        for file in files(&candidate.path.join("fingerprint")) {
            if file.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            if let Some(hash) =
                read_without_use(&file.with_extension("")).and_then(|text| fingerprint_hash(&text))
            {
                candidate.hashes.push(hash);
            }
            if let Some(json) = read_without_use(&file) {
                candidate.dependencies.extend(dependency_hashes(&json));
            }
        }
    }
    let mut gone = candidates
        .iter()
        .filter(|candidate| candidate.outdated)
        .flat_map(|candidate| candidate.hashes.iter().copied())
        .collect::<HashSet<_>>();
    let mut grew = true;
    while grew {
        grew = false;
        for candidate in candidates
            .iter_mut()
            .filter(|candidate| !candidate.outdated)
        {
            if candidate
                .dependencies
                .iter()
                .any(|hash| gone.contains(hash))
            {
                candidate.outdated = true;
                gone.extend(candidate.hashes.iter().copied());
                grew = true;
            }
        }
    }
    candidates
        .into_iter()
        .filter(|candidate| candidate.outdated)
        .map(|candidate| candidate.path)
        .collect()
}

/// Cargo writes a fingerprint's hash as the hex of its little-endian bytes.
fn fingerprint_hash(text: &str) -> Option<u64> {
    let text = text.trim();
    (text.len() == 16)
        .then(|| u64::from_str_radix(text, 16).ok())
        .flatten()
        .map(u64::swap_bytes)
}

/// The hashes in a fingerprint's `deps`, each recorded as
/// `[package, name, public, hash]`.
fn dependency_hashes(json: &str) -> Vec<u64> {
    let Ok(fingerprint) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    fingerprint["deps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|dependency| dependency.get(3)?.as_u64())
        .collect()
}

/// Read `file` and put its access time back. Collection reads a unit to judge
/// it, which must not look like a build using it: the access time of a
/// fingerprint is what ages a unit out, and dep-info may be shared with the
/// store, whose eviction goes by access time too.
fn read_without_use(file: &Path) -> Option<String> {
    let accessed = std::fs::metadata(file).ok()?.accessed().ok()?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_READ, FILE_WRITE_ATTRIBUTES};
        options.access_mode(FILE_GENERIC_READ | FILE_WRITE_ATTRIBUTES);
    }
    let mut handle = options.open(file).ok()?;
    let mut text = String::new();
    let read = handle.read_to_string(&mut text);
    if let Err(error) = handle.set_times(std::fs::FileTimes::new().set_accessed(accessed)) {
        log::debug!(
            "could not preserve the access time of {}: {error}",
            file.display()
        );
    }
    read.ok()?;
    Some(text)
}

fn files(directory: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
}

fn subdirectories(directory: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

#[cfg(test)]
#[path = "target_outdated_tests.rs"]
mod tests;
