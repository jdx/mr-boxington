//! Unused build units inside managed target directories that are still in use.
//!
//! Collection removes a whole target directory once its checkout is gone or
//! has gone unused. A checkout in daily use never qualifies, yet it keeps every
//! unit it ever built: each lockfile update, feature change, or toolchain
//! update leaves the previous units behind. From Cargo 1.100 a unit owns one
//! directory, `<profile>/build/<package>/<hash>/`, holding its outputs, its
//! fingerprint, and a build script's run output, so removing that directory
//! removes the unit completely. The next build that needs it compiles it
//! again, or restores it from the cache.
//!
//! Cargo reads each unit's fingerprint hash on every build, including when the
//! unit is fresh and nothing is written, so the access time of the files in
//! `fingerprint/` is when a build last used the unit. That only holds where the
//! filesystem records access times, which [`access_times_tracked`] checks
//! before anything is removed. Linux's default `relatime` refreshes an access
//! time at most once a day, so a day of slack is added to the age limit.
//!
//! Earlier Cargo spreads a unit across `deps/`, `.fingerprint/`, and `build/`
//! by file name, so those units are not removed one at a time. Once no build
//! has used any of them for the age limit, which is what happens after the
//! toolchain moves to Cargo 1.100, that whole layout is removed at once.
//!
//! Executables go sooner. Every change to a package's sources or dependencies
//! links its test binaries, examples, and programs again under a new hash, and
//! each copy can run to hundreds of megabytes. Of the units that build the same
//! executable, `target.max_executable_builds` keeps the newest, and the older ones
//! go once no build has used them for a day.
//!
//! Three more rules remove what the age limit would keep for a month, each
//! from evidence that nothing will use the unit again, not from disuse alone:
//!
//! - **Its compiler is gone.** A unit is only ever used by the compiler that
//!   built it. Its fingerprint records which, and [`Compilers`] says which
//!   are no longer installed. Such a unit goes at once, used yesterday or
//!   not, and so does the incremental state of a compiler that is gone, as
//!   long as no build used the unit, or wrote the state, after a collection
//!   first found the compiler missing. A later use was made by that version
//!   somewhere mbx cannot see, such as a container sharing the target. Where
//!   access times are recorded, a unit is judged a day later than state, so
//!   that `relatime` has refreshed the access time of one still in use.
//!   Where they are not, a unit's last use is its last write, so there only
//!   a rebuild shows that the compiler is still in use somewhere.
//! - **A newer build replaced it.** A dependency update or a version bump
//!   builds the same crate again, for the same profile, features, target and
//!   compiler, under a new hash. The older unit is reachable only by going
//!   back to the older lockfile, so it goes once no build has used it for
//!   [`REPLACED_GRACE`]. A unit built for other features, another profile, or
//!   another compiler is a different build and replaces nothing, so a
//!   checkout that alternates between two of those keeps both. Nor does a
//!   unit that was already there while the older one was still in use: one
//!   lockfile can hold two versions of a crate, or build one version against
//!   two sets of dependencies, and a fingerprint cannot tell those from a
//!   successor. Only a unit that arrived after the older one's last use
//!   replaces it.
//! - **Its incremental state was left behind.** rustc names a crate's
//!   incremental state after a hash that changes with the crate's version and
//!   the compiler, and never removes the state of the previous one. Any state
//!   goes once it is as old as the age limit. State not written for
//!   [`REPLACED_GRACE`] goes sooner when one compiler has written more states
//!   for crates of that name than there are units left to compile one, and a
//!   newer of them has been written since: the surplus belongs to units that
//!   are gone. Losing state costs one compilation that starts from nothing.
//!
//! So do units of dependency versions the lockfile no longer lists, and the
//! units built against them; [`crate::target_outdated`] says which those are.

use crate::compilers::Compilers;
use crate::disk_usage::{Ledger, Removal, remove_tree_counting_with_keys};
use crate::target_outdated::LockedPackages;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Names the directory unused units are moved into before they are deleted,
/// inside the profile they came from.
const REMOVAL_PREFIX: &str = ".mbx-removing-";
/// `relatime` refreshes an access time once it is a day old.
const ACCESS_TIME_SLACK: Duration = Duration::from_secs(24 * 60 * 60);
/// How long an executable a newer build replaced, or a unit of a replaced
/// dependency version, stays, so a checkout that switches between two feature
/// sets, lockfiles, or branches during a day rebuilds neither.
pub(crate) const SUPERSEDED_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a unit, or a crate's incremental state, stays after a newer build
/// of the same crate replaced it. A checkout that goes back to an older
/// lockfile within this time, as a switch to a release branch and back does,
/// rebuilds nothing.
const REPLACED_GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Why a unit, or a crate's incremental state, is removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Reason {
    /// No build used it within the age limit.
    Unused,
    /// A newer build of the same executable exists.
    Superseded,
    /// A newer build of the same crate, for the same profile, features,
    /// target and compiler, exists.
    Replaced,
    /// It was built from a dependency version the lockfile no longer lists,
    /// or against such a unit.
    Outdated,
    /// The compiler that built it is no longer installed.
    CompilerGone,
    /// Incremental state not written within the age limit.
    StaleIncremental,
    /// Incremental state left unwritten while the same compiler wrote newer
    /// state for a crate of the same name.
    ReplacedIncremental,
    /// Incremental state of a compiler that is no longer installed.
    IncrementalCompilerGone,
}

/// What one [`Reason`] selected.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tally {
    /// Units, or incremental directories.
    pub count: u64,
    /// Their size. Only a dry run knows it for each reason; a real removal
    /// deletes everything a profile loses in one pass.
    pub bytes: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct UnitOutcome {
    pub removed_units: u64,
    /// What went, leftovers of an interrupted collection included, with the
    /// keys the caller's measure of the view must forget.
    pub removal: Removal,
    /// What each rule selected, for the log and for measurements.
    pub reasons: BTreeMap<Reason, Tally>,
}

impl UnitOutcome {
    pub(crate) fn add(&mut self, other: Self) {
        self.removed_units += other.removed_units;
        self.removal.add(other.removal);
        for (reason, tally) in other.reasons {
            let total = self.reasons.entry(reason).or_default();
            total.count += tally.count;
            total.bytes += tally.bytes;
        }
    }
}

/// Whether reading a file below `directory` updates its access time.
///
/// Checked by reading a file whose access time is two days old, which
/// `strictatime` and `relatime` both refresh and `noatime` does not. Without
/// that, an access time says when the unit was built, not when it was last
/// used, and a unit that stays fresh would look unused.
pub(crate) fn access_times_tracked(directory: &Path) -> bool {
    probe_access_times(directory).unwrap_or(false)
}

/// Keep probe failures distinct from disabled access times for `mbx doctor`.
pub(crate) fn probe_access_times(directory: &Path) -> std::io::Result<bool> {
    let file = tempfile::NamedTempFile::new_in(directory)?;
    std::io::Write::write_all(&mut file.as_file(), b"access time probe")?;
    let past = SystemTime::now() - 2 * ACCESS_TIME_SLACK;
    file.as_file().set_times(
        std::fs::FileTimes::new()
            .set_accessed(past)
            .set_modified(past),
    )?;
    std::fs::File::open(file.path())?.read_to_end(&mut Vec::new())?;
    Ok(std::fs::metadata(file.path())?.accessed()? > past + ACCESS_TIME_SLACK)
}

/// Which units [`prune`] removes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct UnitLimits {
    /// Remove any unit no build has used for this long.
    pub max_age: Option<Duration>,
    /// Of the units that build one executable, keep this many of the most
    /// recently used, and remove the rest once no build has used them for
    /// [`SUPERSEDED_GRACE`].
    pub max_executable_builds: Option<usize>,
}

impl UnitLimits {
    pub(crate) fn any(&self) -> bool {
        self.max_age.is_some() || self.max_executable_builds.is_some()
    }
}

/// The target directory whose profiles [`prune_by`] reads.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Scope<'a> {
    /// Whether the filesystem records when a file was last read. Without
    /// that, when a build last used a unit is unknown, and only the rules
    /// that do not ask remain: a compiler that is gone, and incremental
    /// state, which is dated by its last write.
    pub access_times: bool,
    /// Whether mbx placed the directory. A view is mbx's own, removed whole
    /// once unused, and nothing but a build writes into it. A plain target
    /// directory is the user's, and so is any file in it that does not carry
    /// the name Cargo gives a unit's output.
    pub managed: bool,
    /// The packages of the lockfile the directory was last built with, where
    /// a build recorded one. Units it left behind go once the grace period
    /// has passed.
    pub locked: Option<&'a LockedPackages>,
}

/// The times and compilers that decide what [`prune_by`] removes from a
/// profile. A rule that is `None` selects nothing.
struct Rules<'a> {
    /// Whether the profile is in a view mbx placed, see [`Scope::managed`].
    managed: bool,
    /// Whether a unit's last use includes its access times, see
    /// [`Scope::access_times`].
    access_times: bool,
    /// Units no build has used since then.
    unused_since: Option<SystemTime>,
    /// How many builds of one executable stay, and since when the others
    /// must have gone unused.
    superseded: Option<(usize, SystemTime)>,
    /// Units a newer build of the same crate replaced, unused since then.
    replaced_since: Option<SystemTime>,
    /// Units the lockfile the directory was last built with left behind,
    /// unused since then. Asked of the lockfile, so it holds where access
    /// times are not recorded: a unit's last use is then its last write.
    outdated: Option<(&'a LockedPackages, SystemTime)>,
    /// Incremental state not written since then.
    stale_incremental_since: Option<SystemTime>,
    /// Incremental state not written since then, when a crate of the same
    /// name has written state later.
    replaced_incremental_since: Option<SystemTime>,
    /// Compilers that are gone, when any is.
    compilers: Option<&'a Compilers>,
}

impl Rules<'_> {
    /// How much longer than for state dated by its writes a unit dated by
    /// [`last_use`] waits before its compiler counts as gone for it, see
    /// [`Compilers::outlived`]. An access time under `relatime` trails the
    /// last read by up to a day; a write time does not trail.
    fn compiler_settle(&self) -> Duration {
        if self.access_times {
            ACCESS_TIME_SLACK
        } else {
            Duration::ZERO
        }
    }

    fn any(&self) -> bool {
        self.unused_since.is_some()
            || self.superseded.is_some()
            || self.replaced_since.is_some()
            || self.outdated.is_some()
            || self.stale_incremental_since.is_some()
            || self.replaced_incremental_since.is_some()
            || self.compilers.is_some()
    }
}

/// One path to remove: a unit, a pre-1.100 output directory, or a crate's
/// incremental state.
#[derive(Debug)]
struct Doomed {
    path: PathBuf,
    reason: Reason,
    /// How many units the path holds. A crate's incremental state counts as
    /// one.
    units: u64,
}

/// [`prune_by`] with every compiler present and access times recorded, which
/// leaves the age limit, the executable limit, the replaced rule and, given
/// `locked`, the lockfile's.
#[cfg(test)]
pub(crate) fn prune(
    profiles: &[PathBuf],
    limits: UnitLimits,
    locked: Option<&LockedPackages>,
    now: SystemTime,
    dry_run: bool,
    ledger: &mut Ledger,
) -> UnitOutcome {
    prune_by(
        profiles,
        limits,
        &Compilers::none(),
        Scope {
            access_times: true,
            managed: true,
            locked,
        },
        now,
        dry_run,
        ledger,
    )
}

/// Remove the units in the supplied Cargo profiles that `limits` select,
/// those that `compilers` says no installed compiler can use, and those the
/// lockfile in `scope` left behind. The caller supplies exactly the profiles
/// it locked.
///
/// `scope` says what kind of directory the profiles are in, which decides
/// which rules apply and how much of the pre-1.100 layout may go.
///
/// The caller holds Cargo's locks for these profiles, so no build reads a unit while
/// it goes. A dry run reports what would be removed and touches nothing on
/// disk. `ledger` holds the caller's measure of the view; each file is released
/// from it once it is gone, or as if gone in a dry run.
pub(crate) fn prune_by(
    profiles: &[PathBuf],
    limits: UnitLimits,
    compilers: &Compilers,
    scope: Scope<'_>,
    now: SystemTime,
    dry_run: bool,
    ledger: &mut Ledger,
) -> UnitOutcome {
    let mut outcome = UnitOutcome::default();
    let access_times = scope.access_times;
    let cutoff = |age: Duration| now.checked_sub(age.saturating_add(ACCESS_TIME_SLACK));
    let replaced_after = limits.max_age.map(|age| age.min(REPLACED_GRACE));
    let rules = Rules {
        managed: scope.managed,
        access_times,
        unused_since: limits.max_age.filter(|_| access_times).and_then(cutoff),
        superseded: limits
            .max_executable_builds
            .filter(|_| access_times)
            .and_then(|keep| Some((keep, cutoff(SUPERSEDED_GRACE)?))),
        replaced_since: replaced_after.filter(|_| access_times).and_then(cutoff),
        outdated: scope
            .locked
            .and_then(|locked| Some((locked, cutoff(SUPERSEDED_GRACE)?))),
        stale_incremental_since: limits.max_age.and_then(cutoff),
        replaced_incremental_since: replaced_after.and_then(cutoff),
        compilers: Some(compilers).filter(|compilers| limits.any() && compilers.any_gone()),
    };
    if !rules.any() {
        return outcome;
    }
    let mut versions = Versions::default();
    for profile in profiles {
        // Cargo's locks exclude builds while pruning. Preserve the directory
        // mtimes so GC's own deletions do not count as a later build.
        let _writes = (!dry_run).then(|| PreserveWrites::new(profile));
        // Counted, because the caller measured the view before this pass and
        // would otherwise weigh bytes already gone against the budget.
        outcome
            .removal
            .add(remove_abandoned_removals(profile, dry_run, ledger));
        let doomed = doomed(profile, &rules, &mut versions);
        if doomed.is_empty() {
            continue;
        }
        let units = doomed.iter().map(|doomed| doomed.units).sum::<u64>();
        let mut reasons = BTreeMap::<Reason, Tally>::new();
        for doomed in &doomed {
            // The outputs a pre-1.100 fingerprint vouches for go with it and
            // count for nothing more.
            reasons.entry(doomed.reason).or_default().count += doomed.units;
        }
        if dry_run {
            for doomed in &doomed {
                let removal = remove_tree_counting_with_keys(&doomed.path, ledger, false);
                reasons.entry(doomed.reason).or_default().bytes += removal.release.logical;
                outcome.removal.add(removal);
            }
            outcome.removed_units += units;
            add_reasons(&mut outcome, profile, reasons);
            continue;
        }
        let paths = doomed
            .into_iter()
            .map(|doomed| doomed.path)
            .collect::<Vec<_>>();
        match remove(profile, &paths, ledger) {
            Ok((removal, gone)) => {
                // Units count as removed once nothing of them is left; files
                // count as they go.
                if gone {
                    outcome.removed_units += units;
                    add_reasons(&mut outcome, profile, reasons);
                }
                outcome.removal.add(removal);
            }
            Err(error) => {
                log::warn!(
                    "could not remove unused build units in {}: {error}",
                    profile.display()
                );
            }
        }
    }
    outcome
}

fn add_reasons(outcome: &mut UnitOutcome, profile: &Path, reasons: BTreeMap<Reason, Tally>) {
    for (reason, tally) in reasons {
        log::debug!(
            "{}: {} selected for {reason:?} ({} bytes)",
            profile.display(),
            tally.count,
            tally.bytes
        );
        let total = outcome.reasons.entry(reason).or_default();
        total.count += tally.count;
        total.bytes += tally.bytes;
    }
}

/// When a program last ran one of the executables Cargo puts at the top of a
/// profile in `view`, such as `target/debug/app`, or a library loaded from
/// there. Running a file reads it, which updates its access time, so this
/// is how collection learns that a hook, a `PATH` entry, or a link into
/// `target/` uses the directory between builds. Only meaningful where
/// [`access_times_tracked`] holds.
///
/// Outputs below the profile are left out: rustc reads `deps/` on every
/// compile. Commands run through mbx hold a lease while executing those
/// outputs; plain Cargo's directory writes are tracked by [`WriteTimes`].
pub(crate) fn last_run(view: &Path) -> Option<SystemTime> {
    profiles(view)
        .iter()
        .filter_map(|profile| std::fs::read_dir(profile).ok())
        .flat_map(|listing| listing.flatten())
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            (metadata.is_file() && runnable(&entry.path(), &metadata))
                .then(|| metadata.accessed().ok())?
        })
        .max()
}

/// Latest directory write in Cargo's profiles and their immediate output
/// directories, plus the view’s top-level doc directory. This counts plain Cargo builds, which do not refresh mbx's
/// view record, without walking the outputs or relying on access times.
#[cfg(test)]
pub(crate) fn last_write(view: &Path) -> Option<SystemTime> {
    WriteTimes::read(view).latest()
}

/// Per-directory timestamps for the collector's race checks. Comparing only
/// their maximum would hide writes behind another directory's future clock.
#[derive(Default)]
pub(crate) struct WriteTimes(std::collections::HashMap<PathBuf, SystemTime>);

impl WriteTimes {
    pub(crate) fn read(view: &Path) -> Self {
        if !std::fs::symlink_metadata(view)
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
        {
            return Self::default();
        }
        Self(
            profiles(view)
                .into_iter()
                .flat_map(|profile| output_directories(&profile))
                .chain(std::iter::once(view.join("doc")))
                .filter_map(|directory| {
                    let metadata = std::fs::symlink_metadata(&directory).ok()?;
                    metadata
                        .is_dir()
                        .then(|| Some((directory, metadata.modified().ok()?)))?
                })
                .collect(),
        )
    }

    pub(crate) fn latest(&self) -> Option<SystemTime> {
        self.0.values().copied().max()
    }

    pub(crate) fn changed_since(&self, earlier: &Self) -> bool {
        self.0
            .iter()
            .any(|(directory, time)| earlier.0.get(directory) != Some(time))
    }
}

fn output_directories(profile: &Path) -> [PathBuf; 6] {
    [
        profile.to_path_buf(),
        profile.join("deps"),
        profile.join("build"),
        profile.join(".fingerprint"),
        profile.join("incremental"),
        profile.join("examples"),
    ]
}

/// Keep cleanup from changing the write-based use time. The caller holds
/// Cargo's locks, so none of the writes restored here can belong to a build.
struct PreserveWrites(Vec<(std::fs::File, PathBuf, SystemTime)>);

impl PreserveWrites {
    fn new(profile: &Path) -> Self {
        Self(
            // Cleanup changes these parents. deps/.fingerprint are removed
            // whole.
            [
                profile.to_path_buf(),
                profile.join("build"),
                profile.join("incremental"),
            ]
            .into_iter()
            .filter_map(|path| {
                // Child links can belong to another checkout. Never open their
                // destinations for timestamp restoration.
                if !std::fs::symlink_metadata(&path).ok()?.is_dir() {
                    return None;
                }
                #[cfg(unix)]
                let directory = {
                    use std::os::unix::fs::OpenOptionsExt as _;
                    std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                        .open(&path)
                };
                #[cfg(windows)]
                let directory = {
                    use std::os::windows::fs::OpenOptionsExt as _;
                    use windows_sys::Win32::Storage::FileSystem::{
                        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
                        FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES,
                    };
                    std::fs::OpenOptions::new()
                        .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
                        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                        .open(&path)
                };
                #[cfg(not(any(unix, windows)))]
                let directory = std::fs::File::open(&path);
                let directory = directory.ok()?;
                let metadata = directory.metadata().ok()?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return None;
                }
                Some((directory, path, metadata.modified().ok()?))
            })
            .collect(),
        )
    }
}

impl Drop for PreserveWrites {
    fn drop(&mut self) {
        for (directory, path, modified) in &self.0 {
            // Use the opened directory, even if its pathname was removed or
            // replaced with a link meanwhile. Never reopen through that link.
            let result = directory
                .metadata()
                .and_then(|metadata| metadata.modified())
                .and_then(|current| {
                    if current == *modified {
                        Ok(())
                    } else {
                        directory.set_modified(*modified)
                    }
                });
            if let Err(error) = result {
                log::debug!(
                    "could not preserve write time of {} after pruning: {error}",
                    path.display()
                );
            }
        }
    }
}

/// Whether Cargo's output at `path` is a program or a library a program
/// loads, rather than dep-info or an rlib only builds read.
///
/// Cargo links the unit's output to its place at the top of the profile, so
/// a file of its own has two names. One with more is shared with the store or
/// another target, as a hard-linked restore is, and a run through any of them
/// moves the access time they all report, so it says nothing about this one.
#[cfg(unix)]
fn runnable(_path: &Path, metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0 && metadata.nlink() <= 2
}

#[cfg(not(unix))]
fn runnable(path: &Path, _metadata: &std::fs::Metadata) -> bool {
    path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("exe") || extension.eq_ignore_ascii_case("dll")
    })
}

/// The profile directories in `view`: those Cargo keeps a `.cargo-lock` in,
/// up to three levels down. That covers `<profile>`, `<triple>/<profile>`,
/// and an editor's `rust-analyzer/<triple>/<profile>`, the same depth the
/// build-lock scan in [`crate::target`] looks.
pub(crate) fn profiles(view: &Path) -> Vec<PathBuf> {
    // A symlink at the managed-view slot does not make its destination an
    // owned view. Never read use times or prune profiles through that link.
    if !is_real_directory(view) {
        return Vec::new();
    }
    let mut profiles = Vec::new();
    let mut pending = subdirectories(view)
        .into_iter()
        .map(|directory| (directory, 1))
        .collect::<Vec<_>>();
    while let Some((directory, depth)) = pending.pop() {
        let is_profile = directory.join(".cargo-lock").is_file();
        if is_profile {
            profiles.push(directory.clone());
        }
        if depth < 3 {
            pending.extend(
                subdirectories(&directory)
                    .into_iter()
                    .filter(|child| {
                        !is_profile
                            || !crate::target::is_profile_output_dir(
                                child.file_name().unwrap_or_default(),
                            )
                    })
                    .map(|child| (child, depth + 1)),
            );
        }
    }
    profiles
}

/// The units in `profile` to remove, and the paths that hold them, with
/// every pre-1.100 fingerprint ahead of the outputs it vouches for.
///
/// `cutoff` selects units no build has used since then. `superseded` keeps
/// the given number of the most recently used units of each executable and
/// selects the others no build has used since its time. `replaced` selects the
/// units a lockfile left behind that no build has used since its time.
#[cfg(all(test, unix))]
fn unused(
    profile: &Path,
    cutoff: Option<SystemTime>,
    superseded: Option<(usize, SystemTime)>,
    replaced: Option<(&LockedPackages, SystemTime)>,
) -> (u64, Vec<PathBuf>) {
    let rules = Rules {
        managed: true,
        access_times: true,
        unused_since: cutoff,
        superseded,
        replaced_since: None,
        outdated: replaced,
        stale_incremental_since: None,
        replaced_incremental_since: None,
        compilers: None,
    };
    let doomed = doomed(profile, &rules, &mut Versions::default());
    (
        doomed.iter().map(|doomed| doomed.units).sum(),
        doomed.into_iter().map(|doomed| doomed.path).collect(),
    )
}

/// One 1.100 unit, `build/<package>/<hash>`, while the rules look at it.
struct Unit {
    path: PathBuf,
    /// When a build last used it.
    used: SystemTime,
    /// What its fingerprint says, when a rule asked and it could be read.
    facts: Option<Facts>,
    /// Why it goes, once a rule selected it.
    reason: Option<Reason>,
}

/// Everything in `profile` that `rules` select: units, the pre-1.100 layout,
/// and incremental state.
fn doomed(profile: &Path, rules: &Rules<'_>, versions: &mut Versions) -> Vec<Doomed> {
    let mut doomed = Vec::new();
    old_layout(profile, rules, &mut doomed);

    // Asked first: it reads fingerprints and dep-info without counting as a
    // use, and what it selects no other rule needs to look at.
    let outdated = rules
        .outdated
        .map(|(locked, cutoff)| crate::target_outdated::units(profile, locked, cutoff))
        .unwrap_or_default()
        .into_iter()
        .collect::<HashSet<_>>();
    let mut packages = Vec::new();
    let (listed, mut linked) = listing(&profile.join("build"));
    for package in listed {
        let mut units = Vec::new();
        let (listed, link) = listing(&package);
        linked |= link;
        for unit in listed {
            let fingerprint = unit.join("fingerprint");
            if !fingerprint.is_dir() {
                continue;
            }
            // Before the fingerprint is read, in case reading it counts as
            // a use where the read cannot ask to leave the time alone.
            let used = last_use(&fingerprint);
            let reason = if outdated.contains(&unit) {
                Some(Reason::Outdated)
            } else {
                rules
                    .unused_since
                    .is_some_and(|cutoff| used < cutoff)
                    .then_some(Reason::Unused)
            };
            units.push(Unit {
                path: unit,
                used,
                facts: None,
                reason,
            });
        }
        // Fingerprints are read only where a rule needs them: everywhere
        // when a compiler is gone, and otherwise in a package that holds a
        // unit old enough to have been replaced and another to replace it.
        let remaining = || units.iter().filter(|unit| unit.reason.is_none());
        let asked = rules.compilers.is_some()
            || rules.replaced_since.is_some_and(|cutoff| {
                remaining().count() > 1 && remaining().any(|unit| unit.used < cutoff)
            });
        if asked {
            for unit in units.iter_mut().filter(|unit| unit.reason.is_none()) {
                unit.facts = facts(&unit.path.join("fingerprint"));
            }
        }
        packages.push(units);
    }

    if let Some(compilers) = rules.compilers {
        versions.learn(packages.iter().flatten());
        for unit in packages.iter_mut().flatten() {
            if unit.reason.is_none()
                && let Some(facts) = &unit.facts
                && versions.get(facts.rustc).is_some_and(|version| {
                    compilers.outlived(version, unit.used, rules.compiler_settle())
                })
            {
                unit.reason = Some(Reason::CompilerGone);
            }
        }
    }

    for units in &mut packages {
        if let Some((keep, cutoff)) = rules.superseded {
            let mut executables = HashMap::<String, Vec<_>>::new();
            for (index, unit) in units.iter().enumerate() {
                if unit.reason.is_none()
                    && let Some(name) = executable_unit(&unit.path)
                {
                    executables.entry(name).or_default().push((
                        unit.used,
                        unit.path.clone(),
                        index,
                    ));
                }
            }
            for mut builds in executables.into_values() {
                // Newest first; a tie falls to the path so a rerun picks the same.
                builds.sort_by(|a, b| b.cmp(a));
                for (used, _, index) in builds.into_iter().skip(keep) {
                    if used < cutoff {
                        units[index].reason = Some(Reason::Superseded);
                    }
                }
            }
        }
        if let Some(cutoff) = rules.replaced_since {
            // Per lane, when each unit that stays arrived and was last used.
            let mut lanes = HashMap::<&str, Vec<(SystemTime, SystemTime)>>::new();
            for unit in units.iter().filter(|unit| unit.reason.is_none()) {
                if let (Some(facts), Some(arrived)) = (&unit.facts, arrival(&unit.path)) {
                    lanes
                        .entry(&facts.lane)
                        .or_default()
                        .push((arrived, unit.used));
                }
            }
            let replaced = units
                .iter()
                .enumerate()
                .filter(|(_, unit)| unit.reason.is_none() && unit.used < cutoff)
                .filter(|(_, unit)| {
                    let Some(facts) = &unit.facts else {
                        return false;
                    };
                    // Units a single build uses are all read within that
                    // build, so a later use by less than the slack is the
                    // same build, or one the filesystem did not record.
                    let Some(later) = unit.used.checked_add(ACCESS_TIME_SLACK) else {
                        return false;
                    };
                    // A unit that was here while this one was still in use
                    // is another build of the crate that the checkout wants
                    // as well, not its successor.
                    lanes.get(facts.lane.as_str()).is_some_and(|others| {
                        others
                            .iter()
                            .any(|&(arrived, used)| arrived > unit.used && used >= later)
                    })
                })
                // Executables have their own limit, which may keep several.
                .filter(|(_, unit)| executable_unit(&unit.path).is_none())
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            for index in replaced {
                units[index].reason = Some(Reason::Replaced);
            }
        }
    }

    let mut states = Vec::new();
    // The pre-1.100 layout keeps no unit directories to count, and units
    // behind a link were not listed: `build/` moved to another disk leaves
    // the states here with units that are in use and cannot be seen.
    let counted = !profile.join(".fingerprint").is_dir() && !linked;
    incremental(
        profile,
        rules,
        counted.then_some(&|| compiled(packages.iter().flatten())),
        &mut states,
    );
    doomed.extend(packages.into_iter().flatten().filter_map(|unit| {
        Some(Doomed {
            path: unit.path,
            reason: unit.reason?,
            units: 1,
        })
    }));
    doomed.extend(states);
    doomed
}

/// What the units that stay compile, as their fingerprints name it with
/// every `-` written `_`: `lib_widget`, `test_lib_widget`,
/// `build_script_build_script_build`. Running a build script and building
/// documentation keep no incremental state, so they are left out.
fn compiled<'a>(units: impl Iterator<Item = &'a Unit>) -> Vec<String> {
    let mut compiled = Vec::new();
    for unit in units.filter(|unit| unit.reason.is_none()) {
        let Ok(listing) = std::fs::read_dir(unit.path.join("fingerprint")) else {
            continue;
        };
        for entry in listing.flatten() {
            if let Ok(name) = entry.file_name().into_string()
                && let Some(stem) = name.strip_suffix(".json")
                && !stem.starts_with("run-")
                && !stem.starts_with("doc-")
            {
                compiled.push(stem.replace('-', "_"));
            }
        }
    }
    compiled
}

/// What a unit's fingerprint says about the build that made it.
struct Facts {
    /// Cargo's hash of the version of the compiler that built the unit.
    rustc: u64,
    /// What tells this build of the crate from the others a later build
    /// could want as well: the target within the package, the profile, the
    /// features, the platform, the flags and the compiler. Two units of one
    /// package with the same lane differ in the sources or the dependencies
    /// they were built from. That is a unit and its successor after a
    /// lockfile moved, and it is also two units one lockfile asks for, so a
    /// lane alone never says that one replaced the other.
    lane: String,
}

/// The fields of Cargo's fingerprint that name a lane. Every one is
/// required: a fingerprint without one comes from a Cargo that writes
/// something else, and a unit that cannot be placed is left to the age limit.
#[derive(serde::Deserialize)]
struct Fingerprint {
    rustc: u64,
    features: String,
    target: u64,
    profile: u64,
    rustflags: Vec<String>,
    config: u64,
    compile_kind: u64,
}

/// The facts in the fingerprint directory of a 1.100 unit, or `None` when
/// they cannot all be read.
fn facts(fingerprint: &Path) -> Option<Facts> {
    let mut rustc = None;
    let mut lanes = Vec::new();
    for entry in std::fs::read_dir(fingerprint).ok()?.flatten() {
        let name = entry.file_name().into_string().ok()?;
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        let bytes = mbx_cache_core::read_untouched(&entry.path()).ok()?;
        let fingerprint = serde_json::from_slice::<Fingerprint>(&bytes).ok()?;
        if rustc
            .replace(fingerprint.rustc)
            .is_some_and(|other| other != fingerprint.rustc)
        {
            return None;
        }
        lanes.push(format!(
            "{stem} {} {} {} {} {} {:?} {}",
            fingerprint.rustc,
            fingerprint.target,
            fingerprint.profile,
            fingerprint.config,
            fingerprint.compile_kind,
            fingerprint.rustflags,
            fingerprint.features,
        ));
    }
    lanes.sort();
    Some(Facts {
        rustc: rustc?,
        lane: lanes.join("\n"),
    })
}

/// How many units are opened to learn which compiler a fingerprint hash
/// stands for, and how many of them must name it.
const VERSION_SAMPLES: usize = 3;
const VERSION_SEARCH: usize = 64;

/// Which compiler each fingerprint hash stands for.
///
/// A fingerprint holds Cargo's hash of the compiler's version, and a hash
/// cannot be turned back into a version. The metadata the compiler wrote for
/// the same unit names the version in its header, so a few units with each
/// hash are opened to learn it. A hash whose units disagree, or leave no
/// metadata to read, stays unknown, and nothing is removed on its account.
#[derive(Default)]
struct Versions(HashMap<u64, String>);

impl Versions {
    fn learn<'a>(&mut self, units: impl Iterator<Item = &'a Unit>) {
        let mut by_hash = HashMap::<u64, Vec<&Path>>::new();
        for unit in units {
            if let Some(facts) = &unit.facts
                && !self.0.contains_key(&facts.rustc)
            {
                by_hash.entry(facts.rustc).or_default().push(&unit.path);
            }
        }
        for (hash, units) in by_hash {
            let found = units
                .into_iter()
                .take(VERSION_SEARCH)
                .filter_map(|unit| metadata_version(&unit.join("out")))
                .take(VERSION_SAMPLES);
            if let Some(version) = agreed(found) {
                self.0.insert(hash, version);
            }
        }
    }

    /// The compiler version `hash` stands for, when it was learned.
    fn get(&self, hash: u64) -> Option<&str> {
        self.0.get(&hash).map(String::as_str)
    }
}

/// The one value every item has, when there is an item and they all agree.
fn agreed(mut versions: impl Iterator<Item = String>) -> Option<String> {
    let first = versions.next()?;
    versions.all(|version| version == first).then_some(first)
}

/// The compiler named by the first `.rmeta` in `directory`.
fn metadata_version(directory: &Path) -> Option<String> {
    std::fs::read_dir(directory)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "rmeta"))
        .find_map(|path| rmeta_version(&path))
}

/// The version line in the header of a `.rmeta` file, such as
/// `rustc 1.100.1 (20ddd0171 2026-11-25)`.
///
/// The header is `rust`, a four-byte format version, offsets, and then the
/// line with its length in the byte before it. An `.rlib` and a proc-macro
/// library wrap the same metadata in an archive or an object file, where it
/// is not at a fixed place, so only `.rmeta` is read.
fn rmeta_version(path: &Path) -> Option<String> {
    let head = read_head(path, 512)?;
    if !head.starts_with(b"rust\0\0\0") {
        return None;
    }
    let at = head.windows(6).position(|window| window == b"rustc ")?;
    let length = usize::from(*head.get(at.checked_sub(1)?)?);
    printable(head.get(at..at + length)?)
}

/// The compiler that wrote a crate's incremental state, as the header of any
/// of its session files names it: `1.100.1 (20ddd0171 2026-11-25)`.
fn incremental_version(state: &Path) -> Option<String> {
    subdirectories(state).into_iter().find_map(|session| {
        ["dep-graph.bin", "query-cache.bin", "work-products.bin"]
            .iter()
            .find_map(|file| {
                let head = read_head(&session.join(file), 256)?;
                // `RSIC`, a two-byte format version, then the version with
                // its length in the byte before it.
                let rest = head.strip_prefix(b"RSIC")?;
                let length = usize::from(*rest.get(2)?);
                printable(rest.get(3..3 + length)?)
            })
    })
}

fn printable(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    (!text.is_empty()
        && text
            .bytes()
            .all(|byte| byte == b' ' || byte.is_ascii_graphic()))
    .then(|| text.to_string())
}

/// The first `length` bytes of a file, read without counting as a use of it
/// where the system lets the reader ask for that. A file in a target can be
/// a hard link to one the cache dates by its last use.
fn read_head(path: &Path, length: usize) -> Option<Vec<u8>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Only the owner may ask; anyone else reads the ordinary way.
        options
            .clone()
            .custom_flags(libc::O_NOATIME)
            .open(path)
            .or_else(|_| options.open(path))
    };
    #[cfg(not(target_os = "linux"))]
    let file = options.open(path);
    let mut head = Vec::with_capacity(length);
    file.ok()?.take(length as u64).read_to_end(&mut head).ok()?;
    Some(head)
}

/// The pre-1.100 layout, removed whole once no build has used any of it
/// since the age limit or every compiler that built any of it is gone, and,
/// in a view, the outputs an interrupted removal of it left.
///
/// A plain target directory is the user's. `deps/` is where a program built
/// there looks for the libraries it loads, so people and tools put files of
/// their own in it: a vendored `SDL2.dll`, a library a build script of
/// another project copied in. Only what carries in its name the hash of a
/// unit `.fingerprint/` lists goes from there and from `build/`, and the
/// directories stay: a `vendored-00112233aabbccdd.dll` that merely looks
/// like a unit's output is not one Cargo wrote for this layout. Nothing is
/// concluded from a missing `.fingerprint/` either, which is every profile
/// of a 1.100 target.
fn old_layout(profile: &Path, rules: &Rules<'_>, doomed: &mut Vec<Doomed>) {
    if rules.unused_since.is_none() && rules.compilers.is_none() {
        return;
    }
    let fingerprints = profile.join(".fingerprint");
    // A linked `.fingerprint/` holds the units of some other directory.
    // Nothing here is judged by them, and the link is not removed.
    if std::fs::symlink_metadata(&fingerprints).is_ok_and(|metadata| metadata.is_symlink()) {
        return;
    }
    let old_units = subdirectories(&fingerprints);
    let old_last_use = old_units
        .iter()
        .map(|unit| last_use(unit))
        .max()
        .or_else(|| modified(&fingerprints));
    let unused = rules
        .unused_since
        .is_some_and(|cutoff| old_last_use.is_some_and(|used| used < cutoff));
    let reason = if unused {
        Some(Reason::Unused)
    } else if rules.compilers.is_some_and(|compilers| {
        old_layout_compilers_gone(profile, &old_units, old_last_use, rules, compilers)
    }) {
        Some(Reason::CompilerGone)
    } else {
        None
    };
    // Cargo names a pre-1.100 unit's fingerprints, its outputs in `deps/`
    // and its directory in `build/` with one hash.
    let listed = old_units
        .iter()
        .filter_map(|unit| unit_hash(unit.file_name()?.to_str()?))
        .collect::<HashSet<_>>();
    let outputs = |reason, doomed: &mut Vec<Doomed>| {
        doomed.extend(
            subdirectories(&profile.join("build"))
                .into_iter()
                .filter(|directory| is_old_unit(directory))
                .filter(|directory| rules.managed || names_unit(directory, &listed))
                .map(|path| Doomed {
                    path,
                    reason,
                    units: 0,
                }),
        );
    };
    if let Some(reason) = reason {
        doomed.push(Doomed {
            path: fingerprints,
            reason,
            units: old_units.len() as u64,
        });
        let deps = profile.join("deps");
        if rules.managed {
            if deps.is_dir() {
                doomed.push(Doomed {
                    path: deps,
                    reason,
                    units: 0,
                });
            }
        } else {
            doomed.extend(unit_outputs(&deps, &listed).into_iter().map(|path| Doomed {
                path,
                reason,
                units: 0,
            }));
        }
        outputs(reason, doomed);
    } else if rules.managed && !fingerprints.exists() {
        // Every pre-1.100 build creates `.fingerprint/` beside `deps/`, and
        // it is removed first, so outputs without it are what an interrupted
        // removal left. No Cargo can use them without their fingerprints.
        let deps = profile.join("deps");
        if std::fs::read_dir(&deps).is_ok_and(|mut entries| entries.next().is_some()) {
            doomed.push(Doomed {
                path: deps,
                reason: Reason::Unused,
                units: 0,
            });
        }
        outputs(Reason::Unused, doomed);
    }
}

/// What Cargo wrote into a pre-1.100 `deps/` for the units whose hashes are
/// `listed`: every entry whose name, up to its first dot, ends in one of
/// them, as `libserde-0f1e2d3c4b5a6978.rlib`, `app-0f1e2d3c4b5a6978` and
/// `app-0f1e2d3c4b5a6978.dSYM` do. Nothing is read through a link.
fn unit_outputs(deps: &Path, listed: &HashSet<&str>) -> Vec<PathBuf> {
    if !is_real_directory(deps) {
        return Vec::new();
    }
    let Ok(listing) = std::fs::read_dir(deps) else {
        return Vec::new();
    };
    listing
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| names_unit(path, listed))
        .collect()
}

/// Whether the name of `path`, up to its first dot, ends in one of the
/// `listed` unit hashes.
fn names_unit(path: &Path, listed: &HashSet<&str>) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.split('.').next())
        .and_then(unit_hash)
        .is_some_and(|hash| listed.contains(hash))
}

/// The sixteen hexadecimal digits Cargo names a unit by, where `name` ends
/// in `-` and them.
fn unit_hash(name: &str) -> Option<&str> {
    name.rsplit_once('-')
        .map(|(_, hash)| hash)
        .filter(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether every pre-1.100 unit in `profile` was built by a compiler that is
/// gone and that no build used since it went missing, judged by `used`, the
/// layout's latest use. One unit whose compiler is present, or cannot be
/// told, keeps the layout, because `deps/` is shared by all of them and goes
/// whole.
fn old_layout_compilers_gone(
    profile: &Path,
    old_units: &[PathBuf],
    used: Option<SystemTime>,
    rules: &Rules<'_>,
    compilers: &Compilers,
) -> bool {
    let Some(used) = used else {
        return false;
    };
    if old_units.is_empty() {
        return false;
    }
    // `.fingerprint/<package>-<hash>` and `deps/lib<crate>-<hash>.rmeta`
    // carry the same hash.
    let hash = |path: &Path| {
        let name = path.file_stem()?.to_str()?;
        Some(name.rsplit_once('-')?.1.to_string())
    };
    let deps = profile.join("deps");
    if !is_real_directory(&deps) {
        return false;
    }
    let Ok(listing) = std::fs::read_dir(deps) else {
        return false;
    };
    let metadata = listing
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "rmeta"))
        .filter_map(|path| Some((hash(&path)?, path)))
        .collect::<HashMap<_, _>>();
    let mut by_compiler = HashMap::<u64, Vec<&Path>>::new();
    for unit in old_units {
        let Some(facts) = facts(unit) else {
            return false;
        };
        by_compiler.entry(facts.rustc).or_default().push(unit);
    }
    by_compiler.into_values().all(|units| {
        let found = units
            .into_iter()
            .filter_map(|unit| metadata.get(unit.file_name()?.to_str()?.rsplit_once('-')?.1))
            .filter_map(|path| rmeta_version(path))
            .take(VERSION_SAMPLES);
        agreed(found)
            .is_some_and(|version| compilers.outlived(&version, used, rules.compiler_settle()))
    })
}

/// The incremental state in `profile` to remove: one directory for each
/// build of a crate, `incremental/<crate>-<hash>`.
///
/// rustc writes a crate's state whenever it compiles the crate, so its last
/// write is when the crate, or anything it depends on, last changed under
/// that build. That is dated without access times.
///
/// `compiled` lists what the units that stay compile (see [`compiled`]), or
/// is `None` where they cannot be counted, and then no state is called
/// replaced.
fn incremental(
    profile: &Path,
    rules: &Rules<'_>,
    compiled: Option<&dyn Fn() -> Vec<String>>,
    doomed: &mut Vec<Doomed>,
) {
    if rules.stale_incremental_since.is_none()
        && rules.replaced_incremental_since.is_none()
        && rules.compilers.is_none()
    {
        return;
    }
    let directory = profile.join("incremental");
    // Nothing is removed through a link to somewhere else.
    if !is_real_directory(&directory) {
        return;
    }
    struct State {
        path: PathBuf,
        written: SystemTime,
        reason: Option<Reason>,
    }
    let mut states = subdirectories(&directory)
        .into_iter()
        .map(|path| {
            let written = last_write_within(&path);
            let reason = rules
                .stale_incremental_since
                .is_some_and(|cutoff| written < cutoff)
                .then_some(Reason::StaleIncremental);
            State {
                path,
                written,
                reason,
            }
        })
        .collect::<Vec<_>>();
    if let Some(compilers) = rules.compilers {
        for state in states.iter_mut().filter(|state| state.reason.is_none()) {
            // Dated by its writes, which do not trail.
            if incremental_version(&state.path)
                .is_some_and(|version| compilers.outlived(&version, state.written, Duration::ZERO))
            {
                state.reason = Some(Reason::IncrementalCompilerGone);
            }
        }
    }
    if let Some(cutoff) = rules.replaced_incremental_since
        && let Some(compiled) = compiled
        && states
            .iter()
            .any(|state| state.reason.is_none() && state.written < cutoff)
    {
        // The hash in the name covers the crate's version, its features and
        // the kind of build, and nothing here says which of those differs
        // between two directories of one crate. A package's library, its
        // program and its tests can all be crates of one name, and every
        // build script is `build_script_build`, so a name is not a lane.
        // What can be counted is how many units that stay compile a crate
        // of the name: each keeps at most one state, so the states one
        // compiler wrote beyond that many belong to units that are gone.
        // The ones written longest ago are taken to be those.
        let mut lanes = HashMap::<(String, String), Vec<usize>>::new();
        for (index, state) in states.iter().enumerate() {
            if state.reason.is_none()
                && let Some(name) = state.path.file_name().and_then(|name| name.to_str())
                && let Some((name, _)) = name.rsplit_once('-')
                && let Some(version) = incremental_version(&state.path)
            {
                lanes
                    .entry((name.replace('-', "_"), version))
                    .or_default()
                    .push(index);
            }
        }
        let compiled = compiled();
        for ((name, _), mut lane) in lanes {
            let suffix = format!("_{name}");
            let live = compiled
                .iter()
                .filter(|stem| stem.ends_with(&suffix))
                .count();
            // Newest first; a tie falls to the path so a rerun picks the same.
            lane.sort_by(|a, b| {
                (states[*b].written, &states[*b].path).cmp(&(states[*a].written, &states[*a].path))
            });
            let Some(newest) = lane.first().map(|index| states[*index].written) else {
                continue;
            };
            for index in lane.into_iter().skip(live) {
                let state = &mut states[index];
                if state.written < cutoff
                    && state
                        .written
                        .checked_add(ACCESS_TIME_SLACK)
                        .is_some_and(|later| newest >= later)
                {
                    state.reason = Some(Reason::ReplacedIncremental);
                }
            }
        }
    }
    doomed.extend(states.into_iter().filter_map(|state| {
        Some(Doomed {
            path: state.path,
            reason: state.reason?,
            units: 1,
        })
    }));
}

/// The latest modification of `directory` or of anything directly in it. A
/// time that cannot be read counts as now.
fn last_write_within(directory: &Path) -> SystemTime {
    let Some(mut latest) = modified(directory) else {
        return SystemTime::now();
    };
    let Ok(listing) = std::fs::read_dir(directory) else {
        return SystemTime::now();
    };
    for entry in listing.flatten() {
        match entry.metadata().and_then(|metadata| metadata.modified()) {
            Ok(time) => latest = latest.max(time),
            Err(_) => return SystemTime::now(),
        }
    }
    latest
}

/// What a 1.100 unit links, as its fingerprint names it, when that is a test
/// binary, a program, an example, or a benchmark: `test-lib-app`,
/// `bin-app`, `test-integration-test-api`. Libraries, build scripts, and
/// `cargo check` units, which leave no executable in `out/`, have none.
fn executable_unit(unit: &Path) -> Option<String> {
    let name = std::fs::read_dir(unit.join("fingerprint"))
        .ok()?
        .flatten()
        .find_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let stem = name.strip_suffix(".json")?;
            ["test-", "bin-", "example-", "bench-"]
                .iter()
                .any(|kind| stem.starts_with(kind))
                .then(|| stem.to_string())
        })?;
    std::fs::read_dir(unit.join("out"))
        .ok()?
        .flatten()
        .any(|entry| {
            entry
                .metadata()
                .is_ok_and(|metadata| metadata.is_file() && executable(&entry.path(), &metadata))
        })
        .then_some(name)
}

#[cfg(unix)]
fn executable(_path: &Path, metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(path: &Path, _metadata: &std::fs::Metadata) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

/// Whether a directory in `build/` is a pre-1.100 unit, `<package>-<hash>`,
/// rather than a 1.100 package directory holding `<hash>/fingerprint/`.
fn is_old_unit(directory: &Path) -> bool {
    directory
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| unit_hash(name).is_some())
        && !subdirectories(directory)
            .iter()
            .any(|child| child.join("fingerprint").is_dir())
}

/// The latest access or modification of anything directly in `directory`, or
/// of the directory itself. A time that cannot be read counts as now, so a
/// unit is never removed on a guess.
pub(crate) fn last_use(directory: &Path) -> SystemTime {
    let mut latest = modified(directory).unwrap_or_else(SystemTime::now);
    let Ok(listing) = std::fs::read_dir(directory) else {
        return SystemTime::now();
    };
    for entry in listing.flatten() {
        let Ok(metadata) = entry.metadata() else {
            return SystemTime::now();
        };
        for time in [metadata.accessed(), metadata.modified()] {
            match time {
                Ok(time) => latest = latest.max(time),
                Err(_) => return SystemTime::now(),
            }
        }
    }
    latest
}

/// When the unit at `unit` first came into its target directory, as nearly
/// as the filesystem tells.
///
/// The earlier of the directory's creation time, where one is recorded, and
/// its write time. Cargo makes the directory once and then only replaces
/// what is inside, which moves the write time on every rebuild and leaves
/// the creation time; a copy or a restored archive keeps the write time and
/// loses the creation time. Without a creation time, a unit Cargo has built
/// again in place looks as new as that rebuild.
fn arrival(unit: &Path) -> Option<SystemTime> {
    let metadata = std::fs::metadata(unit).ok()?;
    let written = metadata.modified().ok()?;
    Some(
        metadata
            .created()
            .map_or(written, |created| created.min(written)),
    )
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
}

/// Move `doomed` into one directory in `profile`, then delete it.
///
/// A unit is moved whole before any of its files go, so an interrupted
/// removal never leaves a fingerprint vouching for outputs that are gone. The
/// next collection finishes whatever an interrupted one left.
/// Returns what went, and whether all of it did.
fn remove(
    profile: &Path,
    doomed: &[PathBuf],
    ledger: &mut Ledger,
) -> std::io::Result<(Removal, bool)> {
    let removal = profile.join(format!("{REMOVAL_PREFIX}{}", std::process::id()));
    std::fs::create_dir_all(&removal)?;
    for (index, path) in doomed.iter().enumerate() {
        std::fs::rename(path, removal.join(index.to_string()))?;
        // A 1.100 package directory with no units left is empty.
        if let Some(package) = path.parent()
            && package.parent().and_then(Path::file_name) == Some("build".as_ref())
        {
            let _ = std::fs::remove_dir(package);
        }
    }
    let counted = remove_tree_counting_with_keys(&removal, ledger, true);
    Ok((counted, !removal.exists()))
}

/// Finish deleting what an interrupted collection moved aside in `profile`,
/// releasing what goes from `ledger`; a dry run only counts it.
fn remove_abandoned_removals(profile: &Path, dry_run: bool, ledger: &mut Ledger) -> Removal {
    let mut removal = Removal::default();
    let Ok(listing) = std::fs::read_dir(profile) else {
        return removal;
    };
    for entry in listing.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(REMOVAL_PREFIX)
        {
            // Inside the view, so the caller's measure covered it.
            removal.add(remove_tree_counting_with_keys(
                &entry.path(),
                ledger,
                !dry_run,
            ));
        }
    }
    removal
}

fn subdirectories(directory: &Path) -> Vec<PathBuf> {
    listing(directory).0
}

/// The directories in `directory`, and whether a link was passed over.
///
/// A link is not listed through, whether it is `directory` itself or an
/// entry in it: `<profile>/build` linked to another disk holds units, with
/// fingerprints, that are not in the directory being cleaned.
fn listing(directory: &Path) -> (Vec<PathBuf>, bool) {
    let Ok(metadata) = std::fs::symlink_metadata(directory) else {
        return (Vec::new(), false);
    };
    if metadata.file_type().is_symlink() {
        return (Vec::new(), true);
    }
    let Ok(listing) = std::fs::read_dir(directory) else {
        return (Vec::new(), false);
    };
    let mut linked = false;
    let directories = listing
        .flatten()
        .filter(|entry| {
            let kind = entry.file_type();
            linked |= kind.as_ref().is_ok_and(|kind| kind.is_symlink());
            kind.is_ok_and(|kind| kind.is_dir())
        })
        .map(|entry| entry.path())
        .collect();
    (directories, linked)
}

/// Whether `path` is a directory and not a link to one.
fn is_real_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
}

#[cfg(test)]
#[path = "target_units_tests.rs"]
mod tests;
