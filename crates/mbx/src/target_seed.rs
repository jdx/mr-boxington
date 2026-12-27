//! Registry build units copied into a profile a checkout has not built yet.
//!
//! A new checkout's first build asks the cache for every unit, which means
//! Cargo starts the mbx shim once per unit, and each one keys its inputs and
//! restores its outputs. From Cargo 1.100 a unit is one directory,
//! `<profile>/build/<package>/<hash>/`, holding its outputs, its fingerprint,
//! and a build script's run output. A registry or git package's unit hash and
//! fingerprint are the same in every checkout on a machine, so its directory
//! copied from another checkout's target directory is fresh in Cargo's eyes,
//! and Cargo skips the unit without starting rustc or the shim.
//!
//! The copy keeps what Cargo's freshness check depends on:
//!
//! - Only registry and git packages are copied. A path package's fingerprint
//!   trusts the modification times of its sources, so a unit copied from a
//!   checkout with different sources could pass as fresh.
//! - Modification times are copied, because Cargo rebuilds a unit whose
//!   dependency's outputs are newer than its own.
//! - Files are copied, which is a reflink where the filesystem supports one.
//!   Only read-only files are hard-linked: those are cache objects nothing
//!   writes in place. Fingerprints, build-script output, and `OUT_DIR` contents
//!   are rewritten in place by later builds, and sharing them would let one
//!   checkout's build change another's.
//! - Each unit is copied beside its final name and renamed into place, so an
//!   interrupted copy never leaves a fingerprint without its outputs.
//! - A copied build script is a launcher for the mbx pinned beside its
//!   profile, and Cargo reruns it without compiling it again. Each is replaced
//!   with a launcher for the running mbx, pinned in the receiving profile,
//!   before the unit is renamed into place, so no unit is ever there without
//!   it.
//!
//! A unit copied from the other checkout that this build does not use is
//! removed later by [`crate::target_units`] like any other unused unit.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Where each unit is copied before it is renamed into place.
const STAGING_SUFFIX: &str = ".mbx-seeding-";
/// How long before the most recent read in a donor's profile a unit may have
/// been read and still count as used by that profile's latest build.
/// `relatime` refreshes access times daily.
const RECENT_USE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SeedOutcome {
    pub units: u64,
    /// The checkout the units came from, when any did.
    pub donor: Option<PathBuf>,
}

/// A target directory units may be copied from.
#[derive(Debug, Clone)]
pub(crate) struct Donor {
    pub directory: PathBuf,
    pub workspace_root: PathBuf,
    /// When a build last claimed the directory, in seconds since the epoch.
    /// Donors are tried most recent first.
    pub updated_secs: u64,
}

impl Donor {
    /// Every path that reaches the donor's files. Cargo writes through the
    /// checkout's `target` link, so paths it records spell the target
    /// directory as `<checkout>/target` rather than the managed directory,
    /// and the checkout itself may be named by a build script too.
    fn spellings(&self) -> [&Path; 2] {
        [self.directory.as_path(), self.workspace_root.as_path()]
    }

    /// `path`, inside the donor's managed directory, and the same place
    /// spelled through the checkout's `target` link.
    #[cfg(unix)]
    fn respellings(&self, path: &Path) -> Vec<PathBuf> {
        let mut spellings = vec![path.to_path_buf()];
        if let Ok(inside) = path.strip_prefix(&self.directory) {
            spellings.push(self.workspace_root.join("target").join(inside));
        }
        spellings
    }
}

/// Whether `cargo -V` output names Cargo 1.100 or later, the first release
/// that keeps each unit in a directory of its own.
pub(crate) fn keeps_units_in_directories(version: &str) -> bool {
    let Some(number) = version.split_whitespace().nth(1) else {
        return false;
    };
    let mut parts = number.split(['.', '-']);
    match (
        parts.next().and_then(|part| part.parse::<u64>().ok()),
        parts.next().and_then(|part| part.parse::<u64>().ok()),
    ) {
        (Some(major), Some(minor)) => major > 1 || (major == 1 && minor >= 100),
        _ => false,
    }
}

/// The profile directories, relative to the target directory, a Cargo
/// command writes: the host profile, and the same profile below each
/// `--target` it names.
pub(crate) fn profile_directories(arguments: &[String]) -> Vec<PathBuf> {
    let profile = match crate::managed_linker::cargo_profile(arguments).as_str() {
        "dev" | "test" => "debug".to_owned(),
        "bench" => "release".to_owned(),
        other => other.to_owned(),
    };
    let mut directories = vec![PathBuf::from(&profile)];
    for target in crate::managed_linker::cargo_targets(arguments) {
        // A target given as a JSON file builds under the file's stem.
        if let Some(stem) = Path::new(target.trim()).file_stem() {
            directories.push(Path::new(stem).join(&profile));
        }
    }
    directories
}

/// The registry and git packages in a lockfile: those with a `source`, less
/// any name a path package also uses.
pub(crate) fn registry_packages(lockfile: &str) -> BTreeSet<String> {
    let Ok(lock) = lockfile.parse::<toml::Table>() else {
        return BTreeSet::new();
    };
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut registry = BTreeSet::new();
    let mut path = BTreeSet::new();
    for package in packages {
        let Some(name) = package.get("name").and_then(toml::Value::as_str) else {
            continue;
        };
        if package.get("source").is_some() {
            registry.insert(name.to_owned());
        } else {
            path.insert(name.to_owned());
        }
    }
    &registry - &path
}

/// Copy `packages`' units into each profile directory, relative to `lane`
/// in `view`, that has no `build/` directory yet. `lane` is empty for a
/// build's own profiles, or the directory a check lane or the editor writes
/// below the managed target, whose units come from the same directory in each
/// donor. `profiles` starts with the host profile; the same profile below any
/// target triple a donor has built is seeded too, since a target chosen by
/// Cargo configuration or `host-tuple` never appears as a directory name in
/// the arguments. Each directory comes from the first donor, most recent
/// first, that has usable units for it.
pub(crate) fn seed(
    view: &Path,
    lane: &Path,
    profiles: &[PathBuf],
    packages: &BTreeSet<String>,
    donors: &[Donor],
    dates: DatePolicy,
) -> SeedOutcome {
    let mut outcome = SeedOutcome::default();
    let Some(host) = profiles.first() else {
        return outcome;
    };
    if packages.is_empty() {
        return outcome;
    }
    let view = view.join(lane);
    let mut settled = BTreeSet::new();
    for donor in donors {
        let donor_lane = donor.directory.join(lane);
        let mut candidates = profiles.to_vec();
        candidates.extend(
            subdirectories(&donor_lane)
                .into_iter()
                // A directory with a compiler record is a target directory of
                // its own, such as one made by `--target-dir target/nested`,
                // not a target triple. Seeding it would create it untagged,
                // and `cargo clean --target-dir` refuses such a directory.
                // Cargo's `CACHEDIR.TAG` cannot tell them apart: it tags the
                // triple directories it creates too.
                .filter(|directory| !directory.join(COMPILER_RECORD).exists())
                .filter_map(|triple| Some(Path::new(triple.file_name()?).join(host)))
                .filter(|candidate| candidate != host),
        );
        for profile in candidates {
            if settled.contains(&profile) {
                continue;
            }
            let destination = view.join(&profile);
            if destination.join("build").exists() {
                settled.insert(profile);
                continue;
            }
            let source = donor_lane.join(&profile);
            if !has_units(&source.join("build")) {
                continue;
            }
            // A profile below a target triple, or below a directory that
            // passed for one.
            if profile.components().count() > 1
                && let Err(error) = copy_cache_tag(&source, &destination)
            {
                // Units are copied only below a tagged directory.
                log::debug!("could not tag {}: {error}", destination.display());
                continue;
            }
            match seed_profile(
                donor,
                &source,
                &destination,
                packages,
                dates.expectation(&profile),
            ) {
                Ok(Copied::Units(0) | Copied::Busy) => {}
                Ok(Copied::Units(units)) => {
                    outcome.units += units;
                    outcome
                        .donor
                        .get_or_insert_with(|| donor.workspace_root.clone());
                    settled.insert(profile);
                }
                Ok(Copied::Built) => {
                    settled.insert(profile);
                }
                Err(error) => log::debug!(
                    "could not copy build units from {}: {error}",
                    source.display()
                ),
            }
        }
    }
    outcome
}

/// Tag the directory holding the `destination` profile as the donor's is
/// tagged, if it is not yet. Cargo tags only a directory it creates, and
/// `cargo clean --target-dir` refuses one without the tag.
fn copy_cache_tag(source: &Path, destination: &Path) -> std::io::Result<()> {
    let (Some(source), Some(destination)) = (source.parent(), destination.parent()) else {
        return Ok(());
    };
    let tag = source.join("CACHEDIR.TAG");
    let copy = destination.join("CACHEDIR.TAG");
    if copy.exists() || !tag.is_file() {
        return Ok(());
    }
    let created = !destination.exists();
    std::fs::create_dir_all(destination)?;
    // Renamed into place, so an interrupted copy leaves no partial tag.
    let prefix = format!(".CACHEDIR.TAG{STAGING_SUFFIX}");
    let staging = destination.join(format!("{prefix}{}", std::process::id()));
    let copied = std::fs::copy(tag, &staging).and_then(|_| std::fs::rename(&staging, &copy));
    if copied.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    if !copy.exists() {
        // Left behind, the directory would stay untagged: Cargo builds into
        // it next and tags only one it creates.
        if created {
            let _ = std::fs::remove_dir(destination);
        }
        return copied;
    }
    // An interrupted copy leaves its staging file, which no other cleanup
    // reaches. Swept only once the tag is there, so a build whose own file
    // this takes finds the tag in place.
    if let Ok(listing) = std::fs::read_dir(destination) {
        for entry in listing.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

/// Where Cargo keeps what the compiler answered to its probes, at the top of
/// a target directory.
const COMPILER_RECORD: &str = ".rustc_info.json";

/// Copy Cargo's record of the compiler's probe answers into a target
/// directory that has none, from the first of `donors` that has one. Returns
/// whether a record was copied.
///
/// Before it compiles anything, Cargo asks rustc for its version and for what
/// its host and target look like, and keeps the answers in its target
/// directory. In a new checkout it would start rustc for each of them again,
/// to hear what another checkout's build already recorded.
///
/// Cargo decides whether to believe the record: it holds a fingerprint of the
/// compiler it describes, and each answer is filed under the probe's
/// arguments and environment. A record from a checkout on another toolchain,
/// or with other flags, is one Cargo discards or adds to, exactly as it would
/// in a single target directory that both had built into.
///
/// Only the answers of probes that succeeded are copied. Cargo replays a
/// recorded failure without asking rustc again, and a probe that failed once
/// in another checkout, for a reason that has since passed, would then fail
/// in every checkout started from it.
///
/// The directory is `lane` below `view`, and it is never created here: Cargo
/// tags a target directory only when it is the one to create it.
pub(crate) fn seed_compiler_record(view: &Path, lane: &Path, donors: &[Donor]) -> bool {
    let directory = view.join(lane);
    let destination = directory.join(COMPILER_RECORD);
    if !directory.is_dir() || destination.exists() {
        return false;
    }
    // Renamed into place, so a Cargo starting meanwhile reads all of it or
    // none of it.
    let staging = directory.join(format!(
        "{COMPILER_RECORD}{STAGING_SUFFIX}{}",
        std::process::id()
    ));
    for donor in donors {
        let source = donor.directory.join(lane).join(COMPILER_RECORD);
        let Some(record) = std::fs::read(&source)
            .ok()
            .and_then(|record| successful_probes(&record))
        else {
            continue;
        };
        match std::fs::write(&staging, record)
            .and_then(|()| std::fs::rename(&staging, &destination))
        {
            Ok(()) => return true,
            Err(error) => {
                let _ = std::fs::remove_file(&staging);
                log::debug!(
                    "could not copy the compiler record from {}: {error}",
                    source.display()
                );
            }
        }
    }
    false
}

/// Cargo's compiler record with only the probes that succeeded, or nothing
/// when it is not such a record or none of its probes did.
fn successful_probes(record: &[u8]) -> Option<Vec<u8>> {
    let succeeded = |value: &serde_json::Value| value.as_bool() == Some(true);
    let mut record: serde_json::Value = serde_json::from_slice(record).ok()?;
    let fields = record.as_object_mut()?;
    let outputs = fields.get_mut("outputs")?.as_object_mut()?;
    outputs.retain(|_, output| output.get("success").is_some_and(succeeded));
    if outputs.is_empty() {
        return None;
    }
    // Cargo leaves this map empty today; an outcome in it is held to the
    // same rule.
    if let Some(successes) = fields
        .get_mut("successes")
        .and_then(serde_json::Value::as_object_mut)
    {
        successes.retain(|_, success| succeeded(success));
    }
    serde_json::to_vec(&record).ok()
}

/// What seeding one profile directory from one donor came to.
enum Copied {
    /// Units copied; none means the donor had nothing usable, and the next
    /// donor is worth trying.
    Units(u64),
    /// A build holds one of the two profiles.
    Busy,
    /// A build in this checkout started the profile first.
    Built,
}

/// Whether `build` holds any Cargo 1.100 unit, `<package>/<hash>/fingerprint`.
fn has_units(build: &Path) -> bool {
    subdirectories(build).iter().any(|package| {
        subdirectories(package)
            .iter()
            .any(|unit| unit.join("fingerprint").is_dir())
    })
}

/// Copy one profile's units, holding both profiles' Cargo locks so neither
/// checkout builds meanwhile.
fn seed_profile(
    donor: &Donor,
    source: &Path,
    destination: &Path,
    packages: &BTreeSet<String>,
    dates: DateExpectation,
) -> std::io::Result<Copied> {
    let Some(_source_lock) = try_lock(&source.join(".cargo-lock"))? else {
        return Ok(Copied::Busy);
    };
    std::fs::create_dir_all(destination)?;
    let Some(_destination_lock) = try_lock(&destination.join(".cargo-lock"))? else {
        return Ok(Copied::Busy);
    };
    // A build that got the lock first may have started this profile.
    if destination.join("build").exists() {
        return Ok(Copied::Built);
    }
    remove_abandoned_staging(destination);
    // Only the units this profile's latest build read, when access times say
    // which those are: the ones read within a day of its most recent read. A
    // build of another profile or project in the donor does not move this.
    // Without access times every unit of the package is copied, and the ones
    // this checkout does not use are collected later.
    let used_since = if crate::target_units::access_times_tracked(source) {
        subdirectories(&source.join("build"))
            .iter()
            .flat_map(|package| subdirectories(package))
            .map(|unit| unit.join("fingerprint"))
            .filter(|fingerprint| fingerprint.is_dir())
            .map(|fingerprint| crate::target_units::last_use(&fingerprint))
            .max()
            .and_then(|latest| latest.checked_sub(RECENT_USE))
    } else {
        None
    };
    let mut units = 0;
    for package in subdirectories(&source.join("build")) {
        let Some(name) = package.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !packages.contains(name) {
            continue;
        }
        for unit in subdirectories(&package) {
            let fingerprint = unit.join("fingerprint");
            if !fingerprint.is_dir()
                || used_since
                    .is_some_and(|since| crate::target_units::last_use(&fingerprint) < since)
            {
                continue;
            }
            let Some(hash) = unit.file_name() else {
                continue;
            };
            match copy_unit(&unit, destination, name, hash, donor, dates) {
                Ok(()) => units += 1,
                Err(error) => log::debug!("did not copy {}: {error}", unit.display()),
            }
        }
    }
    Ok(Copied::Units(units))
}

fn try_lock(path: &Path) -> std::io::Result<Option<fslock::LockFile>> {
    let mut lock = fslock::LockFile::open(path)?;
    Ok(lock.try_lock()?.then_some(lock))
}

/// Copy `unit` to `build/<package>/<hash>` in `profile` by way of a staging
/// directory beside the profile's `build/`. Nothing is created under `build/`
/// until the unit is complete, since a `build/` directory is what tells the
/// next donor this profile has been built.
///
/// A copied build script is a launcher that execs an mbx pinned beside its
/// profile, and Cargo runs it without compiling it again. So each is replaced
/// with one for the running mbx, pinned in `profile`, before the unit is
/// renamed into place: a copy that is interrupted, or a binary that cannot be
/// pinned, leaves no unit behind whose build script cannot start. The donor's
/// own mbx is not used, since an older one would restore cached runs that this
/// one refuses.
fn copy_unit(
    unit: &Path,
    profile: &Path,
    package: &str,
    hash: &std::ffi::OsStr,
    donor: &Donor,
    dates: DateExpectation,
) -> std::io::Result<()> {
    // Only a finished build-script run has archives its script made; a
    // compiled unit's `out` holds `.rlib` files, which are archives too.
    if unit.join("run").is_dir() && !dates.accepts(&unit.join("out")) {
        return Err(std::io::Error::other(
            "its archives do not carry the member dates this build would make",
        ));
    }
    if let Some(path) = foreign_path_in_output(unit, donor) {
        return Err(std::io::Error::other(format!(
            "its build-script output names {path}"
        )));
    }
    let final_path = profile.join("build").join(package).join(hash);
    let staging = profile.join(format!(
        ".{package}-{}{STAGING_SUFFIX}{}",
        hash.to_string_lossy(),
        std::process::id()
    ));
    let links = Links {
        source: unit,
        destination: &final_path,
        donor,
    };
    let copied = copy_tree(unit, &staging, &links).and_then(|()| {
        // The unit ends up at `build/<package>/<hash>` below the profile.
        replace_launchers(&staging, profile, &std::env::current_exe()?, 3)?;
        std::fs::create_dir_all(profile.join("build").join(package))?;
        std::fs::rename(&staging, &final_path)
    });
    if copied.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    copied
}

/// The file in a profile directory that records where its profile was when
/// the launchers were last written, so a moved target directory is noticed.
#[cfg(unix)]
pub(crate) const LAUNCHER_ROOT_MARKER: &str = ".mbx-launcher-root";

/// Repair the launchers of every profile below `root`, whether it sits there
/// directly (`debug`) or below a target triple (`<triple>/debug`). Profiles are
/// found on disk rather than from the command line, since Cargo configuration
/// can choose a target the arguments never name. Only a profile in `wanted`,
/// relative to `root` and written by this build, is waited for. Another may be
/// held by a Cargo that is waiting on this very build, as when a build script
/// starts a build in the same workspace, so it is repaired only if it is free.
///
/// Every directory at those two levels is offered, since a profile whose
/// pinned binaries were left out of a restore has nothing but its `build/` to
/// know it by. One with nothing to repair costs a couple of lookups.
#[cfg(unix)]
pub(crate) fn repair_all_launchers(root: &Path, wanted: &[PathBuf]) {
    let repair = |profile: &Path| {
        let wait = profile
            .strip_prefix(root)
            .is_ok_and(|relative| wanted.iter().any(|wanted| wanted == relative));
        repair_launchers(profile, wait);
    };
    for child in subdirectories(root) {
        repair(&child);
        for grandchild in subdirectories(&child) {
            repair(&grandchild);
        }
    }
}

/// Where a profile is, spelled the same however it was reached: the checkout's
/// `target` link and the managed directory it points at name one directory.
#[cfg(unix)]
pub(crate) fn launcher_root(profile: &Path) -> Option<Vec<u8>> {
    let resolved = std::fs::canonicalize(profile)
        .or_else(|_| std::path::absolute(profile))
        .ok()?;
    Some(resolved.as_os_str().as_encoded_bytes().to_vec())
}

/// Repair the build-script launchers of a profile, since Cargo reruns a build
/// script without compiling it again and the launcher standing in for it has
/// to start. Two things stop one:
///
/// - The target directory has moved since the launchers were written. Each
///   names the pinned mbx by absolute path, so it is rewritten.
/// - The pinned binaries are gone while the launchers stayed. A CI cache step
///   that saves only some of a profile does that: `Swatinem/rust-cache` keeps
///   `build`, `.fingerprint` and `deps` and drops everything beside them. The
///   running mbx is pinned under each name a launcher still uses, which any
///   mbx can stand in for.
///
/// Costs one small read for a profile that is in order, and a listing of the
/// unit directories for one that pins nothing.
#[cfg(unix)]
pub(crate) fn repair_launchers(profile: &Path, wait: bool) {
    let shims = profile.join(".mbx-build-script-shims");
    let build = profile.join("build");
    // Looked for before anything is written, so a directory that is no
    // profile, or a profile mbx put no launcher in, is left as it was found.
    if !shims.is_dir() {
        let (found, unread) = launchers(&build);
        if found.is_empty() {
            // Nothing says mbx was ever here, so this is not worth a warning.
            if let Some(error) = unread {
                log::debug!(
                    "could not look for build-script launchers in {}: {error}",
                    profile.display()
                );
            }
            return;
        }
    }
    let Some(current) = launcher_root(profile) else {
        return;
    };
    let current = current.as_slice();
    let marker = profile.join(LAUNCHER_ROOT_MARKER);
    let in_order =
        || shims.is_dir() && std::fs::read(&marker).is_ok_and(|recorded| recorded == current);
    if in_order() {
        return;
    }
    // Cargo holds this lock while it builds, and `install` replaces launchers
    // with freshly compiled scripts under it. Rewriting launchers without it
    // could overwrite a script another build has just compiled. Wait for it,
    // as Cargo would: this build is about to wait for the same lock, and runs
    // a launcher that still names the old path as soon as it has it. The lock
    // is released on return, before Cargo asks for it.
    let Ok(mut lock) = fslock::LockFile::open(&profile.join(".cargo-lock")) else {
        return;
    };
    let locked = if wait {
        lock.lock().is_ok()
    } else {
        lock.try_lock().unwrap_or(false)
    };
    if !locked {
        return;
    }
    if in_order() {
        return;
    }
    // A restore can keep the record and lose the binaries. The record is only
    // true again once every launcher is repaired, and the first binary pinned
    // below would otherwise make a repair that stops halfway look complete.
    let _ = std::fs::remove_file(&marker);
    // Every launcher is tried, so one that cannot be repaired does not leave
    // the others unable to start. A directory that could not be listed counts
    // as a failure too: it may hold a launcher, and recording the profile as
    // repaired would keep the next build from looking again.
    let (found, mut failure) = launchers(&build);
    for (launcher, depth) in found {
        let repaired = crate::build_script::retarget_launcher(&launcher, profile, depth)
            .and_then(|()| pin_launcher_binary(&launcher, profile));
        if let Err(error) = repaired {
            failure.get_or_insert(error);
        }
    }
    match failure {
        None => {
            let _ = std::fs::write(&marker, current);
        }
        // Said aloud: Cargo's own error for a launcher that cannot start is
        // "No such file or directory", which names neither mbx nor the cause.
        Some(error) => log::warn!(
            "could not repair the build-script launchers in {}: {error}; a build script \
             Cargo runs again there may fail to start",
            profile.display()
        ),
    }
}

/// The build-script launchers below a profile's `build` directory, each with
/// how many levels it sits below the profile: `build/<unit>/<name>` before
/// Cargo 1.100, and `build/<package>/<hash>/out/<name>` from it. Nothing
/// deeper is listed, so what a build script wrote to its `OUT_DIR` is never
/// walked.
///
/// Returned with them is the first directory that could not be listed or
/// build script that could not be read, either of which may be a launcher
/// this did not find. A directory that is not there holds none: only one of
/// the two layouts has an `out` at the second level.
#[cfg(unix)]
fn launchers(build: &Path) -> (Vec<(PathBuf, usize)>, Option<std::io::Error>) {
    struct Search {
        found: Vec<(PathBuf, usize)>,
        unread: Option<std::io::Error>,
    }
    impl Search {
        fn unread(&mut self, path: &Path, error: std::io::Error) {
            use std::io::ErrorKind::{NotADirectory, NotFound};
            if !matches!(error.kind(), NotFound | NotADirectory) {
                self.unread.get_or_insert_with(|| {
                    std::io::Error::new(
                        error.kind(),
                        format!("could not read {}: {error}", path.display()),
                    )
                });
            }
        }

        /// List `directory`, `depth` levels below the profile: 2 for `build`
        /// itself, whose entries are units, and 3 or 5 for where a layout
        /// keeps its build scripts.
        fn list(&mut self, directory: &Path, depth: usize) {
            let listing = match std::fs::read_dir(directory) {
                Ok(listing) => listing,
                Err(error) => return self.unread(directory, error),
            };
            for entry in listing {
                let (kind, entry) = match entry.and_then(|entry| Ok((entry.file_type()?, entry))) {
                    Ok(entry) => entry,
                    Err(error) => {
                        self.unread(directory, error);
                        continue;
                    }
                };
                if kind.is_dir() {
                    match depth {
                        2 => self.list(&entry.path(), 3),
                        3 => self.list(&entry.path().join("out"), 5),
                        _ => {}
                    }
                } else if depth > 2
                    && kind.is_file()
                    && entry.file_name().to_str().is_some_and(is_launcher_name)
                {
                    let path = entry.path();
                    match crate::build_script::read_pinned_identity(&path) {
                        Ok(Some(_)) => self.found.push((path, depth)),
                        // A compiled build script mbx never replaced.
                        Ok(None) => {}
                        Err(error) => self.unread(&path, error),
                    }
                }
            }
        }
    }
    let mut search = Search {
        found: Vec::new(),
        unread: None,
    };
    search.list(build, 2);
    (search.found, search.unread)
}

/// Whether a file in a unit directory has the name of a build script Cargo
/// runs, rather than of the compiled script mbx kept beside it.
fn is_launcher_name(name: &str) -> bool {
    (name.starts_with("build-script-") || name.starts_with("build_script_"))
        && !name.ends_with(crate::session::BUILD_SCRIPT_REAL_SUFFIX)
}

/// Make each copied build script below `directory` start `mbx`, the running
/// one, whether the donor left a launcher there or a complete mbx.
///
/// The launcher is written anew rather than left with the donor's name for its
/// mbx: `profile` may already pin an older binary under that name.
fn replace_launchers(
    directory: &Path,
    profile: &Path,
    mbx: &Path,
    depth: usize,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            replace_launchers(&path, profile, mbx, depth + 1)?;
        } else if kind.is_file()
            && entry.file_name().to_str().is_some_and(is_launcher_name)
            // A script mbx never replaced has no preserved original.
            && crate::session::find_build_script_real_path(&path).is_some()
        {
            crate::build_script::replace_launcher(mbx, &path, profile, depth + 1)?;
        }
    }
    Ok(())
}

/// Pin the running mbx in `profile` under the name `launcher` execs, for a
/// profile that lost its binaries.
/// One binary serves every launcher that names it, so only the first of them
/// copies anything, and a binary this profile already pins is left as it is.
#[cfg(unix)]
fn pin_launcher_binary(launcher: &Path, profile: &Path) -> std::io::Result<()> {
    let Some(identity) = crate::build_script::pinned_identity(launcher) else {
        return Ok(());
    };
    let pinned = Path::new(".mbx-build-script-shims")
        .join(identity)
        .join("mbx");
    let destination = profile.join(&pinned);
    if destination.is_file() {
        return Ok(());
    }
    let installed = std::env::current_exe()
        .and_then(|source| crate::build_script::install_pinned_binary(&source, &destination));
    if installed.is_err() {
        // Leave no empty directory behind for a binary that never arrived.
        // Neither call removes a directory that holds anything.
        for directory in destination.ancestors().skip(1).take(2) {
            let _ = std::fs::remove_dir(directory);
        }
    }
    installed
}

/// A path into the donor's target directory in a build script's recorded
/// output, other than its own `OUT_DIR`.
///
/// Cargo rewrites the `OUT_DIR` it recorded in `run/root-output` to the new
/// one when it replays `run/stdout`, so `cargo:rustc-link-search` into the
/// script's own output follows the copy. Any other path into the donor would
/// keep pointing there, and the copied unit would depend on another checkout.
fn foreign_path_in_output(unit: &Path, donor: &Donor) -> Option<String> {
    let stdout = std::fs::read(unit.join("run/stdout")).ok()?;
    let stdout = String::from_utf8_lossy(&stdout);
    let out_dir = std::fs::read_to_string(unit.join("run/root-output")).unwrap_or_default();
    let remaining = if out_dir.trim().is_empty() {
        stdout.into_owned()
    } else {
        stdout.replace(out_dir.trim(), "")
    };
    let spellings = donor
        .spellings()
        .into_iter()
        .flat_map(|path| {
            let exact = |path: &Path| Spelling {
                text: path.to_string_lossy().into_owned(),
                numbered: false,
            };
            // A checkout made again at the same path can have another short
            // name than when its target directory was built, and one that was
            // deleted has none to look up. Either is still a donor.
            let any_short = cfg!(windows)
                .then(|| {
                    crate::util::short_start(
                        &path.to_string_lossy(),
                        Path::exists,
                        crate::util::short_spelling,
                    )
                })
                .flatten();
            [
                Some(exact(path)),
                crate::util::short_spelling(path).as_deref().map(exact),
                any_short,
            ]
        })
        .flatten()
        .collect::<Vec<_>>();
    // Tools such as CMake write a path with forward slashes on Windows, so the
    // stdout check looks for that spelling too.
    let remaining_slashes = remaining.replace('\\', "/");
    spellings
        .iter()
        .find(|spelling| {
            names_spelling(remaining.as_bytes(), spelling)
                || names_spelling(remaining_slashes.as_bytes(), &with_slashes(spelling))
        })
        .map(|spelling| spelling.text.clone())
        .or_else(|| donor_path_in_files(&unit.join("out"), &spellings))
}

/// A way a donor path may be written.
type Spelling = crate::util::ShortStart;

/// The most bytes a generated 8.3 name can go on for after its known start.
const SHORT_NAME_REST: usize = 16;

fn with_slashes(spelling: &Spelling) -> Spelling {
    Spelling {
        text: spelling.text.replace('\\', "/"),
        numbered: spelling.numbered,
    }
}

/// Whether `text` holds `spelling`, going on to the `~1` of a generated name
/// where that is only the start of one.
fn names_spelling(text: &[u8], spelling: &Spelling) -> bool {
    let needle = spelling.text.as_bytes();
    memchr::memmem::find_iter(text, needle).any(|start| {
        !spelling.numbered || {
            let rest = &text[start + needle.len()..];
            let rest = &rest[..rest.len().min(SHORT_NAME_REST)];
            let name = rest
                .split(|byte| matches!(byte, b'\\' | b'/'))
                .next()
                .unwrap_or(rest);
            name.windows(2)
                .any(|pair| pair[0] == b'~' && pair[1].is_ascii_digit())
        }
    })
}

/// The most bytes read from one unit's output files while looking for a donor
/// path. A unit that holds more than this is left unseeded, since seeding must
/// stay quick and nothing can say the rest is clean.
const SCAN_BUDGET: u64 = 64 * 1024 * 1024;

/// How much of a file is read at a time.
const SCAN_CHUNK: usize = 64 * 1024;

/// A donor path named by a file a build script left in its `OUT_DIR`.
///
/// Cargo rewrites `OUT_DIR` only in the stdout it replays, so a file such as
/// CMake's cache that records `OUT_DIR/build` keeps naming the donor, and the
/// script fails in the checkout that received the copy. Files are read in
/// chunks, so a large one is checked without being held in memory. Links are
/// not followed. A file or directory that cannot be read, or output past the
/// scan budget, keeps the unit out, since nothing can say it is clean.
fn donor_path_in_files(directory: &Path, spellings: &[Spelling]) -> Option<String> {
    // A path may be written with either separator, so look for both.
    let mut needles: Vec<Spelling> = Vec::new();
    for spelling in spellings {
        for needle in [spelling.clone(), with_slashes(spelling)] {
            if !needles.contains(&needle) {
                needles.push(needle);
            }
        }
    }
    let mut budget = SCAN_BUDGET;
    scan_directory(directory, &needles, &mut budget)
}

/// Whether `matches` holds for any file below `directory`, or might: what
/// cannot be listed counts as matching.
pub(crate) fn any_source(directory: &Path, matches: impl Fn(&Path) -> bool) -> bool {
    let mut pending = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            return true;
        };
        for entry in entries {
            let Ok(entry) = entry else { return true };
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(path),
                Ok(_) if !matches(&path) => {}
                _ => return true,
            }
        }
    }
    false
}

/// Whether the file at `path` may be source code that holds one of `texts`. Every byte is read, without the budget
/// seeding has.
pub(crate) fn source_may_hold(path: &Path, texts: &[String]) -> bool {
    let needles: Vec<Spelling> = texts
        .iter()
        .map(|text| Spelling {
            text: text.clone(),
            numbered: false,
        })
        .collect();
    let mut budget = u64::MAX;
    match cannot_be_source(path) {
        Ok(true) => false,
        Ok(false) => scan_file(path, &needles, &mut budget).is_some(),
        Err(_) => true,
    }
}

/// Whether `path` is a file that can be read and may be source code. Opening
/// anything else, such as a named pipe, could wait forever.
pub(crate) fn may_be_source(path: &Path) -> bool {
    path.is_file() && cannot_be_source(path).is_ok_and(|cannot| !cannot)
}

/// How much of a file is looked at to tell whether it could be source code.
const SOURCE_PROBE: u64 = 1024 * 1024;

/// Whether a file cannot be source code, as an object file, archive or
/// resource cannot. A zero byte alone does not say so, since rustc accepts one
/// inside a literal, but it accepts no file that is not UTF-8.
fn cannot_be_source(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut start = Vec::new();
    std::fs::File::open(path)?
        .take(SOURCE_PROBE)
        .read_to_end(&mut start)?;
    // An error without a length is a character the probe cut short.
    let not_utf8 = std::str::from_utf8(&start).is_err_and(|error| error.error_len().is_some());
    Ok(not_utf8 && start.contains(&0))
}

fn scan_directory(directory: &Path, needles: &[Spelling], budget: &mut u64) -> Option<String> {
    let unreadable = || Some(format!("{} (unreadable)", directory.display()));
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return unreadable(),
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return unreadable();
        };
        let Ok(kind) = entry.file_type() else {
            return unreadable();
        };
        if kind.is_dir() {
            if let Some(found) = scan_directory(&entry.path(), needles, budget) {
                return Some(found);
            }
        } else if kind.is_file()
            && let Some(found) = scan_file(&entry.path(), needles, budget)
        {
            return Some(found);
        }
    }
    None
}

fn scan_file(path: &Path, needles: &[Spelling], budget: &mut u64) -> Option<String> {
    use std::io::Read;
    let unreadable = || Some(format!("{} (unreadable)", path.display()));
    let Ok(mut file) = std::fs::File::open(path) else {
        return unreadable();
    };
    let overlap = needles
        .iter()
        .map(|needle| needle.text.len() + if needle.numbered { SHORT_NAME_REST } else { 0 })
        .max()
        .unwrap_or(0)
        .saturating_sub(1);
    // A non-UTF-8 donor name has already been rendered lossily. Only then
    // can replacing invalid bytes in the output create a match.
    let lossy = needles
        .iter()
        .any(|needle| needle.text.contains(char::REPLACEMENT_CHARACTER));
    let mut window = vec![0u8; SCAN_CHUNK + overlap];
    let mut kept = 0;
    loop {
        let read = match file.read(&mut window[kept..kept + SCAN_CHUNK]) {
            Ok(0) => return None,
            Ok(read) => read,
            Err(_) => return unreadable(),
        };
        let Some(left) = budget.checked_sub(read as u64) else {
            return Some(format!("{} (past the scan budget)", path.display()));
        };
        *budget = left;
        let end = kept + read;
        let bytes = &window[..end];
        let text = lossy.then(|| String::from_utf8_lossy(bytes));
        let haystack = text.as_ref().map_or(bytes, |s| s.as_bytes());
        if let Some(found) = needles
            .iter()
            .find(|needle| names_spelling(haystack, needle))
        {
            return Some(found.text.clone());
        }
        // Keep the tail, so a path split across two chunks is still found.
        kept = overlap.min(end);
        window.copy_within(end - kept..end, 0);
    }
}

/// Finish removing staging directories an interrupted seeding left.
fn remove_abandoned_staging(profile: &Path) {
    let Ok(listing) = std::fs::read_dir(profile) else {
        return;
    };
    for entry in listing.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.contains(STAGING_SUFFIX) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Where symbolic links in a copied tree may point.
// Only Unix copies symbolic links; Windows leaves such a unit for the build.
#[cfg_attr(not(unix), allow(dead_code))]
struct Links<'a> {
    /// The tree being copied.
    source: &'a Path,
    /// Where the copy will finally live.
    destination: &'a Path,
    donor: &'a Donor,
}

/// Copy a directory tree, keeping every file's modification time and leaving
/// the source's access times as they were.
fn copy_tree(source: &Path, destination: &Path, links: &Links) -> std::io::Result<()> {
    std::fs::create_dir(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&from, &to, links)?;
        } else if kind.is_file() {
            copy_file(&from, &to, &entry.metadata()?)?;
        } else if kind.is_symlink() {
            copy_symlink(&from, &to, links)?;
        } else {
            return Err(std::io::Error::other(format!(
                "{} is neither a file, a directory, nor a link",
                from.display()
            )));
        }
    }
    Ok(())
}

/// Recreate a symbolic link, such as one a build script left in `OUT_DIR`.
///
/// A target with `..` in it is never copied: where `..` lands depends on
/// every link along the way, in this checkout as well as the donor, and no
/// reading of the name alone can say both agree. Without it the answer is
/// plain. A relative link can only lead deeper into the unit, whose shape the
/// copy reproduces, so it is kept. An absolute link into the unit points into
/// the copy instead. One to anywhere else in the donor checkout, including its
/// target directory through either spelling, would let this checkout read or
/// write the other's files, so the unit is not copied. Any other absolute
/// link is kept.
#[cfg(unix)]
fn copy_symlink(from: &Path, to: &Path, links: &Links) -> std::io::Result<()> {
    let target = std::fs::read_link(from)?;
    if target
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(std::io::Error::other(format!(
            "{} links through `..`",
            from.display()
        )));
    }
    if target.is_relative() {
        return std::os::unix::fs::symlink(target, to);
    }
    let inside = links
        .donor
        .respellings(links.source)
        .into_iter()
        .find_map(|source| target.strip_prefix(source).ok().map(Path::to_path_buf));
    let target = if let Some(inside) = inside {
        links.destination.join(inside)
    } else if links
        .donor
        .spellings()
        .iter()
        .any(|spelling| target.starts_with(spelling))
    {
        return Err(std::io::Error::other(format!(
            "{} links into the other checkout's target directory",
            from.display()
        )));
    } else {
        target
    };
    std::os::unix::fs::symlink(target, to)
}

/// Windows needs privileges to create a symbolic link, so a unit holding one
/// is left for the build to produce.
#[cfg(not(unix))]
fn copy_symlink(from: &Path, _to: &Path, _links: &Links) -> std::io::Result<()> {
    Err(std::io::Error::other(format!(
        "{} is a symbolic link",
        from.display()
    )))
}

fn copy_file(from: &Path, to: &Path, metadata: &std::fs::Metadata) -> std::io::Result<()> {
    if metadata.permissions().readonly() && std::fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)?;
    let mut times = std::fs::FileTimes::new().set_modified(metadata.modified()?);
    if let Ok(accessed) = metadata.accessed() {
        // The copy read the source. Putting its access time back keeps this
        // copy from counting as a build using the donor's unit.
        let _ = std::fs::File::open(from)
            .and_then(|file| file.set_times(std::fs::FileTimes::new().set_accessed(accessed)));
        times = times.set_accessed(accessed);
    }
    // `copy` carries the mode, so a copied read-only file needs a handle that
    // does not ask for write access; an owner may set times through one on
    // Unix. Windows needs write access to change a file's times.
    let file = if metadata.permissions().readonly() {
        std::fs::File::open(to)?
    } else {
        std::fs::OpenOptions::new().write(true).open(to)?
    };
    file.set_times(times)
}

fn subdirectories(directory: &Path) -> Vec<PathBuf> {
    let Ok(listing) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    listing
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

#[cfg(test)]
#[path = "target_seed_tests.rs"]
mod tests;

/// What a seeded build script's archives have to carry, for the build that
/// receives the unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DateExpectation {
    /// The target is not MSVC, whose archiver mbx rewrites no dates for.
    NotApplicable,
    /// The policy cannot be told from the profile directory's name.
    Unknown,
    State(crate::ar::DateState),
}

impl DateExpectation {
    /// Whether the finished run with `out_dir` may be copied.
    fn accepts(self, out_dir: &Path) -> bool {
        match self {
            Self::NotApplicable => true,
            Self::Unknown => crate::ar::archives_in(out_dir).is_ok_and(|found| found.is_empty()),
            Self::State(state) => crate::ar::run_carries(out_dir, state),
        }
    }
}

/// The archive-date policy of the build that seeds.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DatePolicy {
    mode: crate::ar::ArDeterminism,
    zero_ar_date: ZeroArDate,
}

/// Whether build scripts find `ZERO_AR_DATE` set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZeroArDate {
    Unset,
    Set,
    /// Cargo's configuration mentions it, or includes files that could, and
    /// the text does not say whether it is a setting.
    Uncertain,
}

impl DatePolicy {
    pub(crate) fn new(mode: crate::ar::ArDeterminism, zero_ar_date: ZeroArDate) -> Self {
        Self { mode, zero_ar_date }
    }

    /// The policy a Cargo run with `arguments` in `workspace_root` applies.
    ///
    /// `ZERO_AR_DATE` counts when it is in the environment, in a `--config`
    /// argument or a config file it names, or anywhere in the Cargo
    /// configuration files that apply to the workspace. The configuration is
    /// searched as text; a mention, or an `include`, that may or may not be a
    /// setting makes the policy uncertain, and no run with archives is copied.
    pub(crate) fn detect(mode: &str, workspace_root: &Path, arguments: &[String]) -> Self {
        Self::detect_with(mode, workspace_root, arguments, cfg!(windows))
    }

    fn detect_with(
        mode: &str,
        workspace_root: &Path,
        arguments: &[String],
        case_insensitive_env: bool,
    ) -> Self {
        // A mention, or an `include` that could bring one in, is not known to
        // be a setting, and the policy it would pick is the opposite of the
        // one without it, so either makes the answer uncertain.
        let uncertain = |text: &str| {
            config_mentions_zero_ar_date(text, case_insensitive_env)
                || text.lines().any(|line| {
                    line.trim_start()
                        .strip_prefix("include")
                        .is_some_and(|rest| rest.trim_start().starts_with('='))
                })
        };
        let mut maybe = false;
        let set = std::env::var_os(crate::ar::ZERO_AR_DATE).is_some();
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            let value = if argument == "--config" {
                arguments.next().map(String::as_str)
            } else {
                argument.strip_prefix("--config=")
            };
            if let Some(value) = value {
                maybe |= uncertain(value)
                    || std::fs::read_to_string(value).is_ok_and(|text| uncertain(&text));
            }
        }
        let mut directories: Vec<PathBuf> = workspace_root
            .ancestors()
            .map(|directory| directory.join(".cargo"))
            .collect();
        directories.extend(cargo_home());
        for directory in directories {
            for name in ["config.toml", "config"] {
                maybe |= std::fs::read_to_string(directory.join(name))
                    .is_ok_and(|text| uncertain(&text));
            }
        }
        let zero_ar_date = if set {
            ZeroArDate::Set
        } else if maybe {
            ZeroArDate::Uncertain
        } else {
            ZeroArDate::Unset
        };
        Self::new(crate::ar::ArDeterminism::parse(mode), zero_ar_date)
    }

    /// What a profile directory, relative to the target directory, should
    /// carry. `PROFILE` is `release` for `release` and `debug` for `debug`;
    /// any other directory belongs to a custom profile whose parent is not
    /// known here.
    fn expectation(self, profile: &Path) -> DateExpectation {
        let components: Vec<_> = profile.components().collect();
        let msvc = match components.as_slice() {
            [_] => cfg!(target_env = "msvc"),
            [triple, ..] => triple.as_os_str().to_string_lossy().ends_with("-msvc"),
            [] => false,
        };
        if !msvc {
            return DateExpectation::NotApplicable;
        }
        let name = profile
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| matches!(*name, "debug" | "release"));
        let Some(name) = name else {
            return DateExpectation::Unknown;
        };
        if self.zero_ar_date == ZeroArDate::Uncertain {
            return DateExpectation::Unknown;
        }
        let set = self.zero_ar_date == ZeroArDate::Set;
        DateExpectation::State(
            if crate::ar::rewrites_dates(self.mode, Some(name), set, Some("msvc")) {
                crate::ar::DateState::Rewritten
            } else {
                crate::ar::DateState::Kept
            },
        )
    }
}

fn config_mentions_zero_ar_date(text: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        text.as_bytes()
            .windows(crate::ar::ZERO_AR_DATE.len())
            .any(|window| window.eq_ignore_ascii_case(crate::ar::ZERO_AR_DATE.as_bytes()))
    } else {
        text.contains(crate::ar::ZERO_AR_DATE)
    }
}

pub(crate) fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
            Some(Path::new(&home).join(".cargo"))
        })
}
