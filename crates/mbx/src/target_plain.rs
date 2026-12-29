//! Cleanup of target directories mbx does not manage.
//!
//! mbx moves a checkout's default `target/` under its own root and collects
//! it there as a view. A build keeps a plain target directory when a flag,
//! `CARGO_TARGET_DIR` or Cargo's configuration names one, as a directory
//! several checkouts share does, when views are off, when a CI job restored
//! `target/` before the build, and when an existing `target/` cannot be moved
//! to the managed root. mbx places nothing
//! there, so collection never learned such a directory exists, and it only
//! grew: Cargo removes nothing from it short of `cargo clean`.
//!
//! A wrapped Cargo command that builds into one records where it is, and
//! collection then removes its unused units the way it does for a managed
//! view. The directory itself is never removed, whatever its age: it is the
//! user's, not a copy mbx can restore the link to.
//!
//! Only a directory that still looks like the Cargo target directory it was
//! recorded as is touched: a real directory, not a link, that this user owns
//! and that holds a file Cargo writes at the top of a target directory, and
//! that holds neither the home directory, a checkout that builds into it, nor
//! mbx's own root.
//!
//! A directory has one record and one lease however a command names it. Both
//! are filed under its resolved path ([`resolved`]), so a build that reaches
//! it through a linked parent, or with `..` in the path, holds the lease
//! collection asks for, and a `CARGO_TARGET_DIR` that is a link is recorded
//! as the directory it leads to. A record whose path has stopped being the
//! resolved one, because a directory above it became a link, is left alone
//! like any other directory that stopped being the one recorded.
//!
//! It is guarded as a managed view is. `target.keep` keeps it when an entry
//! matches a checkout that builds into it or the directory itself, by the
//! resolved path or by a path that reaches it through a link. A recorded
//! checkout that is missing still counts, as one on an unmounted volume
//! must, and stays in the record. A command
//! mbx wraps holds its lease, a lock file beside its record, for its whole
//! run, and collection needs that lease exclusively. A program running from
//! it, found by [`crate::target_processes`], leaves it alone, in a low-disk
//! collection too, and so does a walk of the process table that did not
//! finish: the directory is the user's, and mbx cannot put back what it
//! takes from it. Cargo's own lock on every profile comes last. Cargo takes
//! no lock on NFS, so a directory there is not cleaned at all.

use crate::compilers::Compilers;
use crate::disk_usage::Ledger;
use crate::target::{Precedence, Standing, ViewLease};
use crate::target_units::{UnitLimits, UnitOutcome};
use mbx_cache_core::CacheDigest;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RECORDS_DIR: &str = "plain/v1";
const RECORD_VERSION: u8 = 1;
/// The files Cargo writes at the top of a target directory.
const CACHE_TAG: &str = "CACHEDIR.TAG";
const COMPILER_RECORD: &str = ".rustc_info.json";
/// How often a build rewrites its target's record. Between rewrites a build
/// reads it and no more.
const NOTE_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// The most checkouts a record names: the ones that built most recently.
const MAX_CHECKOUTS: usize = 32;

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    version: u8,
    target_dir: PathBuf,
    /// The checkout that built into it last.
    workspace_root: PathBuf,
    /// Every checkout that has built into it, the latest last. One directory
    /// can serve several, and `target.keep` naming any of them keeps it.
    #[serde(default)]
    workspace_roots: Vec<PathBuf>,
    updated_secs: u64,
}

impl Record {
    fn checkouts(&self) -> impl Iterator<Item = &PathBuf> {
        self.workspace_roots
            .iter()
            .chain(std::iter::once(&self.workspace_root))
    }
}

fn records_dir(root: &Path) -> PathBuf {
    root.join(RECORDS_DIR)
}

/// The one path of the directory `target_dir` names: absolute, with every
/// link followed and no `..` left.
///
/// A command can name a directory in as many ways as there are links above
/// it, and Cargo reports the path as it was written. The record and the
/// lease are filed under this one, or two commands in one directory would
/// hold two leases and collection would ask for a third.
///
/// What does not exist yet, as a target directory before its first build,
/// is resolved as far as it exists and named from there.
fn resolved(target_dir: &Path) -> PathBuf {
    let named = std::path::absolute(target_dir).unwrap_or_else(|_| target_dir.to_path_buf());
    let mut existing = named.as_path();
    let mut missing = Vec::new();
    loop {
        if let Ok(found) = std::fs::canonicalize(existing) {
            let mut found = without_verbatim_prefix(found);
            for component in missing.into_iter().rev() {
                match component {
                    Component::ParentDir => {
                        found.pop();
                    }
                    Component::CurDir => {}
                    component => found.push(component),
                }
            }
            return found;
        }
        let mut components = existing.components();
        match components.next_back() {
            Some(component @ (Component::Normal(_) | Component::ParentDir | Component::CurDir)) => {
                missing.push(component);
                existing = components.as_path();
            }
            _ => return named,
        }
    }
}

/// Windows resolves a path to its verbatim form, `\\?\C:\cache\target`,
/// which no `target.keep` entry is written in and no other path here is
/// compared in. On a lettered drive the plain form names the same directory.
#[cfg(windows)]
pub(crate) fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path;
    };
    let std::path::Prefix::VerbatimDisk(letter) = prefix.kind() else {
        return path;
    };
    let mut plain = PathBuf::from(format!("{}:", char::from(letter)));
    plain.extend(components);
    plain
}

#[cfg(not(windows))]
pub(crate) fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// The name a directory's record and lease are filed under: a digest of its
/// [`resolved`] path, whichever way `target_dir` names it.
fn record_key(target_dir: &Path) -> String {
    CacheDigest::blake3(resolved(target_dir).to_string_lossy().as_bytes()).hash
}

fn record_path(root: &Path, target_dir: &Path) -> PathBuf {
    records_dir(root).join(format!("{}.json", record_key(target_dir)))
}

/// The lock file of a plain target's lease, beside its record.
pub(crate) fn lock_path(root: &Path, target_dir: &Path) -> PathBuf {
    records_dir(root).join(format!("{}.lock", record_key(target_dir)))
}

fn read_record(path: &Path) -> Option<Record> {
    let record = serde_json::from_slice::<Record>(&std::fs::read(path).ok()?).ok()?;
    (record.version == RECORD_VERSION && record.target_dir.is_absolute()).then_some(record)
}

/// The lease of a target directory mbx does not manage, for a command that
/// is about to build into `target_dir`; `None` when the directory lies under
/// mbx's root, as the one a view's `target` link leads to does, where the
/// view's lease is the one that counts.
///
/// The lease is the directory's, not the name's: a link to a directory
/// outside the root takes the lease of the directory it leads to.
///
/// Held shared for the whole command, as a view's is: Cargo's lock ends with
/// compilation, while `cargo test` and the program `cargo run` starts keep
/// using the directory. Collection takes it exclusively before it removes a
/// unit, so the command waits while a collection is cleaning this directory.
/// Taken before the directory is recorded, and whether or not it will be: a
/// first build runs before anything is recorded, and a second command can
/// record the directory while the first still runs.
///
/// A lease that could not be taken is warned about, and the command goes on
/// without one.
pub(crate) fn lease(root: &Path, target_dir: &Path) -> Option<ViewLease> {
    shared_lease(root, target_dir).ok().flatten()
}

/// A lease that could not be taken: its lock file could not be opened or
/// locked, or kept being replaced.
struct Unprotected;

/// [`lease`], telling a directory that needs no lease, `Ok(None)`, from one
/// whose lease could not be taken.
fn shared_lease(root: &Path, target_dir: &Path) -> Result<Option<ViewLease>, Unprotected> {
    let target_dir = resolved(target_dir);
    // Still a link once resolved: one that leads nowhere.
    if std::fs::symlink_metadata(&target_dir).is_ok_and(|metadata| metadata.is_symlink())
        || under_root(root, &target_dir)
    {
        return Ok(None);
    }
    let path = lock_path(root, &target_dir);
    // Collection removes the lock file of a directory that is gone. A lock
    // taken on a file removed between opening and locking it would be seen
    // by nobody, so it is taken again on the file that is there now.
    for _ in 0..8 {
        match ViewLease::share(&path) {
            Ok(lease) if still_at(&lease, &path) => return Ok(Some(lease)),
            Ok(_) => {}
            Err(error) => {
                log::warn!(
                    "the target directory {} is not protected from collection: {error:#}",
                    target_dir.display()
                );
                return Err(Unprotected);
            }
        }
    }
    log::warn!(
        "the target directory {} is not protected from collection: its lock file keeps being replaced",
        target_dir.display()
    );
    Err(Unprotected)
}

/// A command holds the lease that was asked for alone.
#[derive(Debug)]
pub(crate) struct InUse;

/// Take the lease of `target_dir` alone, to move the directory away.
///
/// A collection cleaning the directory is waited for, as a command waits for
/// it. A command is not: one that still runs what it built holds the lease
/// for as long as that runs, and the directory must not move from under it.
/// Held alone, the lease keeps a collection out and makes a command that
/// starts meanwhile wait until the directory has moved.
///
/// `Ok(None)` is a directory that needs no lease, as [`lease`] gives it. A
/// lease that could not be taken is `Err(InUse)` too: nothing would keep a
/// collection or a command out while the directory moves.
pub(crate) fn lease_alone(root: &Path, target_dir: &Path) -> Result<Option<ViewLease>, InUse> {
    let path = lock_path(root, target_dir);
    for _ in 0..8 {
        // Waits for a collection, which holds the lease alone, and not for a
        // command, which shares it.
        let shared = match shared_lease(root, target_dir) {
            Ok(Some(shared)) => shared,
            Ok(None) => return Ok(None),
            Err(Unprotected) => return Err(InUse),
        };
        // No lock can be made exclusive in place on every platform, so it is
        // let go and asked for again without waiting. What holds it then is
        // a command, or a collection that started in between, which the next
        // round waits for.
        drop(shared);
        if let Some(lease) = crate::target::try_reserve_lock(&path, target_dir)
            // Not one taken on a lock file a collection removed meanwhile.
            && still_at(&lease, &path)
        {
            return Ok(Some(lease));
        }
    }
    Err(InUse)
}

#[cfg(unix)]
fn still_at(lease: &ViewLease, path: &Path) -> bool {
    lease.is_at(path)
}

/// Lock files are removed on Unix only.
#[cfg(not(unix))]
fn still_at(_lease: &ViewLease, _path: &Path) -> bool {
    true
}

/// Remember that a build wrote into `target_dir`, a directory mbx does not
/// manage, so collection can clean it.
///
/// Called after every wrapped Cargo command that was not placed in a view.
/// The record is rewritten at most once in [`NOTE_INTERVAL`], unless the
/// checkout is one it does not name yet. `precedence` is `target.keep`: a
/// checkout it names stays in the record while it is missing.
pub(crate) fn note(root: &Path, target_dir: &Path, workspace_root: &Path, precedence: &Precedence) {
    // Recorded as the directory it is, as it is leased: a link to a target
    // directory is a name for it. The `target` link of a managed view leads
    // under the root, and nothing there passes for a directory to record.
    let target_dir = resolved(target_dir);
    let path = record_path(root, &target_dir);
    let recent = std::fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|written| {
            SystemTime::now()
                .duration_since(written)
                .is_ok_and(|age| age < NOTE_INTERVAL)
        });
    let known = read_record(&path);
    let named = known.as_ref().is_some_and(|record| {
        record
            .checkouts()
            .any(|checkout| checkout == workspace_root)
    });
    if (recent && named) || !cleanable(root, &target_dir, &[workspace_root.to_path_buf()]) {
        return;
    }
    // Checkouts that are gone no longer build into it. One `target.keep`
    // names is kept in the record while it is missing: a volume that is not
    // mounted looks the same, and its checkout comes back with it.
    let precedence = with_resolved_entries(precedence);
    let mut workspace_roots = known
        .iter()
        .flat_map(Record::checkouts)
        .filter(|checkout| {
            checkout.as_path() != workspace_root
                && (checkout.exists() || kept(&precedence, checkout))
        })
        .cloned()
        .collect::<Vec<_>>();
    workspace_roots.dedup();
    workspace_roots.push(workspace_root.to_path_buf());
    // Past the cap the oldest names go, but a missing checkout `target.keep`
    // names can never build again to become the newest, so it would be the
    // first to go and the directory it protects would be cleaned. Names that
    // are not kept go first; only more kept names than the cap lose the
    // oldest of them. The checks cost syscalls, so they wait for a surplus.
    let surplus = workspace_roots.len().saturating_sub(MAX_CHECKOUTS);
    if surplus > 0 {
        let newest = workspace_roots.len() - 1;
        let mut spare = surplus;
        let mut index = 0;
        workspace_roots.retain(|checkout| {
            let keep = index == newest || spare == 0 || kept(&precedence, checkout);
            if !keep {
                spare -= 1;
            }
            index += 1;
            keep
        });
        let surplus = workspace_roots.len().saturating_sub(MAX_CHECKOUTS);
        workspace_roots.drain(..surplus);
    }
    let record = Record {
        version: RECORD_VERSION,
        target_dir,
        workspace_root: workspace_root.to_path_buf(),
        workspace_roots,
        updated_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
    };
    let written = serde_json::to_vec_pretty(&record)
        .map_err(jdx_err::Report::from)
        .and_then(|bytes| crate::util::write_advisory(&path, &bytes));
    if let Err(error) = written {
        log::debug!("the target directory was not recorded for cleanup: {error:#}");
    }
}

/// Whether `target_dir` is a Cargo target directory of this user's that mbx
/// does not manage, and one that holds nothing but what Cargo built for the
/// `checkouts` that use it.
fn cleanable(root: &Path, target_dir: &Path, checkouts: &[PathBuf]) -> bool {
    cleanable_from(root, target_dir, checkouts, dirs::home_dir())
}

/// [`cleanable`] for a user whose home directory is `home`.
fn cleanable_from(
    root: &Path,
    target_dir: &Path,
    checkouts: &[PathBuf],
    home: Option<PathBuf>,
) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(target_dir) else {
        return false;
    };
    // A link, as a managed view's `target` is, leads to a directory with an
    // owner of its own.
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return false;
    }
    // Cargo writes the tag only into a directory it creates itself, so one
    // made by hand, or a mounted volume, has just the compiler record.
    let cargos = [CACHE_TAG, COMPILER_RECORD]
        .iter()
        .any(|name| target_dir.join(name).is_file());
    if !owned(&metadata) || !cargos {
        return false;
    }
    // Anything under the managed root is collected as a view or not at all.
    if under_root(root, target_dir) {
        return false;
    }
    // `CARGO_TARGET_DIR=$HOME`, or a checkout named as its own target
    // directory, makes Cargo write its profiles beside everything else
    // there. Profiles are looked for three levels down, which from such a
    // directory reaches the target directories of other checkouts, recorded
    // or not, and theirs are not this record's to clean.
    let Ok(resolved) = std::fs::canonicalize(target_dir) else {
        return false;
    };
    let holds = |other: &Path| {
        other.starts_with(target_dir)
            || std::fs::canonicalize(other).is_ok_and(|other| other.starts_with(&resolved))
    };
    !home.iter().chain(checkouts).any(|other| holds(other)) && !holds(root)
}

/// The path with every link in it followed, whether or not the link leads
/// anywhere: what `realpath -m` prints.
///
/// [`resolved`] cannot do this. `canonicalize` fails on a link that dangles,
/// as one into a volume that is not mounted does, and it then names the path
/// by the longest prefix that exists, with the link still in it. Here a link
/// whose target is missing is followed all the same, so `~/src/app` through
/// `~/src -> /mnt/vol/src` is `/mnt/vol/src/app` while the volume is away. A
/// component that does not exist is not a link and is taken by name.
///
/// A link that itself lives on the unmounted volume cannot be read, so a path
/// through one is left as far as it could be followed.
fn followed(path: &Path) -> PathBuf {
    // Enough for any real chain; a loop of links ends here.
    const MAX_LINKS: usize = 40;
    let named = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut pending = named
        .components()
        .map(|component| component.as_os_str().to_os_string())
        .collect::<std::collections::VecDeque<_>>();
    let mut built = PathBuf::new();
    let mut links = 0;
    while let Some(name) = pending.pop_front() {
        let part = Path::new(&name).components().next();
        match part {
            Some(Component::Prefix(_)) => built = PathBuf::from(&name),
            Some(Component::RootDir) => {
                built.push(Component::RootDir);
                // The root starts the path over; a drive is kept for it.
                built = built.components().take(2).collect();
            }
            Some(Component::CurDir) | None => {}
            Some(Component::ParentDir) => {
                built.pop();
            }
            Some(Component::Normal(_)) => {
                built.push(&name);
                let Ok(metadata) = std::fs::symlink_metadata(&built) else {
                    continue;
                };
                if !metadata.file_type().is_symlink() || links >= MAX_LINKS {
                    continue;
                }
                let Ok(target) = std::fs::read_link(&built) else {
                    continue;
                };
                links += 1;
                built.pop();
                for component in target.components().rev() {
                    pending.push_front(component.as_os_str().to_os_string());
                }
            }
        }
    }
    built
}

/// Whether `target.keep` keeps `path`: by the name it has, by the path it
/// resolves to, or by the path its links lead to when their targets are
/// missing. The last is the name a checkout on a volume that is not mounted
/// is left with, written through a link on the volume that is.
///
/// All three spellings go into one comparison, so a deeper `evict_first`
/// entry matching one of them outweighs a keep entry matching another
/// whether or not the volume is mounted. That reads the path's links, a
/// handful of `lstat` calls per recorded checkout, whenever any entry is
/// configured; with none, nothing is read.
fn kept(precedence: &Precedence, path: &Path) -> bool {
    if precedence.keep.is_empty() && precedence.evict_first.is_empty() {
        return false;
    }
    let followed = followed(path);
    precedence.standing_among(&[path, &followed]) == Standing::Keep
}

/// `precedence` with every absolute entry in its resolved form and in its
/// [`followed`] form as well.
///
/// A record names its directory by the resolved path, and a `target.keep`
/// entry may name the same directory through a link: `/data/target` where
/// `/data` is one, or anything under `/var` on macOS. The followed form
/// covers a link that dangles: the checkout a record names through such a
/// link no longer resolves to the entry's resolved form, and the entry's
/// followed form is the one that still matches. A link that lives on the
/// unmounted volume cannot be read, and such an entry matches as written.
fn with_resolved_entries(precedence: &Precedence) -> Precedence {
    let both = |entries: &[PathBuf]| {
        let mut all = Vec::new();
        for entry in entries.iter().filter(|entry| entry.is_absolute()) {
            for form in [resolved(entry), followed(entry)] {
                if !entries.contains(&form) && !all.contains(&form) {
                    all.push(form);
                }
            }
        }
        all.extend(entries.iter().cloned());
        all
    };
    Precedence {
        keep: both(&precedence.keep),
        evict_first: both(&precedence.evict_first),
    }
}

/// Whether `target_dir` lies under mbx's root, by name or once resolved.
fn under_root(root: &Path, target_dir: &Path) -> bool {
    // A root that does not exist yet holds nothing, and is still compared by
    // name. Windows resolves a path to its verbatim form, which no path
    // named the usual way starts with, so both sides are compared without it:
    // a directory under the root that does not exist yet can only be told by
    // name.
    let root =
        std::fs::canonicalize(root).map_or_else(|_| root.to_path_buf(), without_verbatim_prefix);
    without_verbatim_prefix(target_dir.to_path_buf()).starts_with(&root)
        || std::fs::canonicalize(target_dir)
            .is_ok_and(|resolved| without_verbatim_prefix(resolved).starts_with(&root))
}

#[cfg(unix)]
fn owned(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: `geteuid` reads the process's credentials and cannot fail.
    metadata.uid() == unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn owned(_metadata: &std::fs::Metadata) -> bool {
    true
}

/// The recorded target directories, each with the path of its record.
fn recorded(root: &Path) -> Vec<(PathBuf, Record)> {
    let Ok(listing) = std::fs::read_dir(records_dir(root)) else {
        return Vec::new();
    };
    listing
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "json"))
        .filter_map(|path| read_record(&path).map(|record| (path, record)))
        .collect()
}

/// The recorded target directories, for the scan of running programs.
pub(crate) fn directories(root: &Path) -> Vec<PathBuf> {
    recorded(root)
        .into_iter()
        .map(|(_, record)| record.target_dir)
        .collect()
}

/// What keeps collection out of a target directory besides Cargo's lock.
pub(crate) struct Guards<'a> {
    /// `target.keep`.
    pub precedence: &'a Precedence,
    /// Whether a running program is using the directory given.
    pub running: &'a mut dyn FnMut(&Path) -> bool,
}

/// Remove the units `limits` and `compilers` select from every recorded
/// target directory nothing is using.
///
/// A directory is left for the next collection when `target.keep` names it or
/// a checkout that builds into it, when a running program uses it, when a
/// command holds its lease, and when a build holds a Cargo lock in it.
/// Cargo's lock on each profile is held while its units go, exactly as for a
/// managed view, so a build that starts meanwhile waits and then finds a
/// consistent directory. A dry run takes no locks and removes nothing; it
/// asks whether the lease is free.
pub(crate) fn collect(
    root: &Path,
    limits: UnitLimits,
    compilers: &Compilers,
    guards: Guards<'_>,
    now: SystemTime,
    dry_run: bool,
) -> UnitOutcome {
    let mut outcome = UnitOutcome::default();
    if !limits.any() {
        return outcome;
    }
    let precedence = with_resolved_entries(guards.precedence);
    for (record_path, record) in recorded(root) {
        let target_dir = &record.target_dir;
        let lock = lock_path(root, target_dir);
        if !target_dir.exists() {
            // `cargo clean`, or the checkout is gone.
            if !dry_run {
                let _ = std::fs::remove_file(&record_path);
                remove_lock(&lock, target_dir);
            }
            continue;
        }
        // Recorded under its resolved path. One that no longer is, since a
        // directory above it was moved and a link left in its place, leads
        // somewhere a build through that link records and leases by another
        // name; it is not cleaned through this record.
        if resolved(target_dir) != *target_dir {
            continue;
        }
        let left_alone = |record: &Record| {
            // A checkout that is gone no longer builds into it.
            let checkouts = record
                .checkouts()
                .filter(|checkout| checkout.exists())
                .cloned()
                .collect::<Vec<_>>();
            // Every recorded checkout is matched against `target.keep`,
            // missing or not: one on a volume that is not mounted is missing
            // too, and the entry still asks for what it built to stay.
            !cleanable(root, target_dir, &checkouts)
                || record
                    .checkouts()
                    .chain(std::iter::once(target_dir))
                    .any(|path| kept(&precedence, path))
        };
        if left_alone(&record) {
            continue;
        }
        // Cargo takes no lock on NFS, so nothing there says a build is
        // running. A wrapped build refuses such a target directory, and one
        // recorded before it was mounted that way is left alone.
        if !crate::storage::is_local(target_dir) {
            log::debug!(
                "{} is not on a local filesystem and is not cleaned",
                target_dir.display()
            );
            continue;
        }
        // A test or a program started from the directory by hand takes no
        // lease, and can still load a library from a unit beside its own.
        if (guards.running)(target_dir) {
            continue;
        }
        // Cargo's lock ends with compilation, but the command that ran Cargo
        // can go on executing what it built. Held for the whole pass.
        let _reservation = if dry_run {
            // A preview must not create the lock file.
            if crate::target::lock_in_use(&lock) {
                continue;
            }
            None
        } else {
            match crate::target::try_reserve_lock(&lock, target_dir) {
                Some(reservation) if still_at(&reservation, &lock) => Some(reservation),
                _ => continue,
            }
        };
        let locks = if dry_run {
            None
        } else {
            match crate::target::cargo_locks(target_dir) {
                Ok(Some(locks)) => Some(locks),
                Ok(None) => continue,
                Err(error) => {
                    log::debug!(
                        "could not tell whether {} is in use: {error}",
                        target_dir.display()
                    );
                    continue;
                }
            }
        };
        // A command that recorded another checkout and exited after the
        // records were read let go of the lease before it was taken here.
        // Held now, the lease keeps any further command from recording, so
        // the record read again is the one to judge by.
        if !dry_run && read_record(&record_path).is_none_or(|current| left_alone(&current)) {
            continue;
        }
        // Asked of the directory itself, in a preview too: it can be on
        // another filesystem than mbx's root, and the two must agree on
        // which rules apply. The probe is one file, written and removed.
        let access_times = crate::target_units::access_times_tracked(target_dir);
        let profiles = crate::target_units::profiles(target_dir)
            .into_iter()
            .filter(|profile| {
                locks
                    .as_ref()
                    .is_none_or(|locks| locks.iter().any(|(locked, _)| locked == profile))
            })
            .filter(|profile| !in_nested_target(target_dir, profile))
            .collect::<Vec<_>>();
        // Measured apart from the views: nothing here counts toward their
        // budget, and a file this directory shares with nothing else is
        // released by its length.
        let mut ledger = Ledger::default();
        outcome.add(crate::target_units::prune_by(
            &profiles,
            limits,
            compilers,
            crate::target_units::Scope {
                access_times,
                managed: false,
                // No build records the lockfile it used in a directory mbx
                // did not place.
                locked: None,
            },
            now,
            dry_run,
            &mut ledger,
        ));
    }
    if !dry_run {
        remove_stray_locks(root);
    }
    outcome
}

/// Whether `profile` belongs to another Cargo target directory inside
/// `target_dir`: one of the directories between the two holds a file Cargo
/// writes at the top of a target directory.
///
/// Profiles are looked for three levels down, to reach `<triple>/<profile>`.
/// From a directory that also holds checkouts, that reaches their own
/// `target/<profile>`, and each of those is cleaned under its own record, with
/// its own guards, or not at all.
fn in_nested_target(target_dir: &Path, profile: &Path) -> bool {
    profile
        .ancestors()
        .skip(1)
        .take_while(|directory| *directory != target_dir && directory.starts_with(target_dir))
        .any(|directory| {
            [CACHE_TAG, COMPILER_RECORD]
                .iter()
                .any(|name| directory.join(name).is_file())
        })
}

/// Remove the lock file of a target directory that is gone, unless a command
/// holds it.
///
/// On Unix only. A command that opened the file before it went and locks it
/// after finds out by comparing the two ([`lease`]) and takes the new one;
/// elsewhere it could not tell, so the empty file stays.
fn remove_lock(lock: &Path, target_dir: &Path) {
    if cfg!(unix)
        && lock.exists()
        && let Some(reservation) = crate::target::try_reserve_lock(lock, target_dir)
        && still_at(&reservation, lock)
    {
        let _ = std::fs::remove_file(lock);
    }
}

/// Remove the lock files no record goes with: those of directories a command
/// built into that were never recorded, a scratch `--target-dir` for one.
/// One whose command is still running is held, and stays.
fn remove_stray_locks(root: &Path) {
    let Ok(listing) = std::fs::read_dir(records_dir(root)) else {
        return;
    };
    for lock in listing.flatten().map(|entry| entry.path()) {
        if lock.extension().is_some_and(|kind| kind == "lock")
            && !lock.with_extension("json").exists()
        {
            remove_lock(&lock, &lock);
        }
    }
}

#[cfg(test)]
#[path = "target_plain_tests.rs"]
mod tests;
