//! Which restored outputs share the store's object by hard link.

use super::*;
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt as _;

/// Restored by link where the filesystem cannot clone, with the workspace root
/// mapped so a second checkout restores the first one's results.
const SHARED: [(&str, &str); 3] = [
    ("MBX_RESTORE_HARDLINK", "1"),
    ("MBX_SHARE_WORKSPACE_ROOT", "1"),
    SHAREABLE_PROGRAMS,
];

/// The same, with the dev profile's debug info left on.
const SHARED_WITH_DEBUG_INFO: [(&str, &str); 3] = [
    ("MBX_RESTORE_HARDLINK", "1"),
    ("MBX_SHARE_WORKSPACE_ROOT", "1"),
    // Set rather than inherited, so an ambient level of 0 cannot turn it off.
    ("CARGO_PROFILE_DEV_DEBUG", "2"),
];

/// A library, a library above it, and a binary printing `above::doubled()`.
fn write_project_with_binary(directory: &Path) {
    write_dependent_project(directory);
    std::fs::write(
        directory.join("above/src/main.rs"),
        "fn main() { println!(\"{}\", above::doubled()); }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("base/src/lib.rs"),
        "#![doc = include_str!(\"../../README.md\")]\npub fn value() -> u32 { 21 }\n",
    )
    .unwrap();
}

fn run_above(project: &Path) -> String {
    let output = Command::new(project.join("target/debug/above"))
        .output()
        .expect("the built binary should run");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// The (device, inode) of every object in `store`'s CAS.
fn store_inodes(store: &Path) -> BTreeSet<(u64, u64)> {
    find_files(&store.join("actions/cas"), |_| true)
        .into_iter()
        .map(|path| {
            let metadata = std::fs::metadata(path).unwrap();
            (metadata.dev(), metadata.ino())
        })
        .collect()
}

fn shares_with(path: &Path, inodes: &BTreeSet<(u64, u64)>) -> bool {
    let metadata = std::fs::metadata(path).unwrap();
    inodes.contains(&(metadata.dev(), metadata.ino()))
}

/// The files under `project`'s target whose names `wanted` accepts, leaving
/// out Cargo's bookkeeping, wherever this Cargo lays them out.
fn target_files(project: &Path, wanted: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    find_files(&project.join("target/debug"), |path| {
        let bookkeeping = path
            .components()
            .any(|part| part.as_os_str() == ".fingerprint" || part.as_os_str() == "incremental");
        !bookkeeping && file_name_is(path, &wanted)
    })
}

/// The `above` binary: the uplifted `target/debug/above` and the hashed file
/// rustc wrote beside the libraries.
fn binary_outputs(project: &Path) -> Vec<PathBuf> {
    target_files(project, |name| {
        name == "above" || (name.starts_with("above-") && !name.contains('.'))
    })
}

/// Copy a checkout's sources, leaving its target behind.
fn copy_sources(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "target" {
            continue;
        }
        let destination = to.join(&name);
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&destination).unwrap();
            copy_sources(&entry.path(), &destination);
        } else {
            std::fs::copy(entry.path(), destination).unwrap();
        }
    }
}

/// Whether the filesystem holding `directory` can clone a file, in which case
/// a restore clones and never links.
fn clones(directory: &Path) -> bool {
    let probe = directory.join("clone-probe");
    std::fs::write(&probe, b"probe").unwrap();
    let cloned = reflink_copy::reflink(&probe, directory.join("clone-probe-copy")).is_ok();
    let _ = std::fs::remove_file(directory.join("clone-probe-copy"));
    std::fs::remove_file(probe).unwrap();
    cloned
}

/// On macOS a program with debug info keeps that information in the object
/// files it was linked from and names them by absolute path. It comes back
/// from the store with them into the directory it was linked in, and another
/// checkout links its own. Elsewhere the program is shared like the rest.
#[test]
fn a_program_with_debug_info_is_restored_with_its_debug_objects() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project_with_binary(first.path());
    let program_objects = |project: &Path| {
        target_files(project, |name| {
            name.starts_with("above") && name.ends_with(".rcgu.o")
        })
    };

    build_with(
        first.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &SHARED_WITH_DEBUG_INFO,
    );
    assert_eq!(run_above(first.path()), "42");
    let compiled = program_objects(first.path());

    // The same checkout with its target gone restores every unit.
    wipe_target(first.path());
    let (restored, _) = build_with(
        first.path(),
        store.path(),
        &reports.path().join("restored.json"),
        &SHARED_WITH_DEBUG_INFO,
    );
    assert_eq!(count(&restored, "misses"), 0, "{restored}");
    assert!(count(&restored, "hits") >= 3, "{restored}");
    assert_eq!(run_above(first.path()), "42");
    if cfg!(target_os = "macos") {
        // What the program's debug map names is back beside it, as files of
        // their own that the next compilation can write over.
        let objects = program_objects(first.path());
        assert!(!objects.is_empty(), "{restored}");
        assert!(objects.iter().all(|object| compiled.contains(object)));
        let inodes = store_inodes(store.path());
        for object in &objects {
            assert!(!shares_with(object, &inodes), "{}", object.display());
            let mode = std::fs::metadata(object).unwrap().mode();
            assert_ne!(mode & 0o200, 0, "{}", object.display());
        }
    }

    // Another checkout shares the libraries, and on macOS links the program.
    copy_sources(first.path(), second.path());
    let (elsewhere, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &SHARED_WITH_DEBUG_INFO,
    );
    let linked_here = u64::from(cfg!(target_os = "macos"));
    assert_eq!(count(&elsewhere, "misses"), linked_here, "{elsewhere}");
    assert!(count(&elsewhere, "hits") >= 3 - linked_here, "{elsewhere}");
    assert_eq!(run_above(second.path()), "42");
}

#[test]
fn a_restored_binary_is_a_writable_file_of_its_own() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project_with_binary(first.path());

    let (seed, _) = build_with(
        first.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &SHARED,
    );
    assert!(count(&seed, "stored_bytes") > 0, "{seed}");
    assert_eq!(run_above(first.path()), "42");

    // Another checkout of the same sources restores every unit from the store.
    copy_sources(first.path(), second.path());
    let (restored, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &SHARED,
    );
    assert_eq!(count(&restored, "misses"), 0, "{restored}");
    assert!(count(&restored, "hits") >= 3, "{restored}");
    assert_eq!(run_above(second.path()), "42");

    let inodes = store_inodes(store.path());
    assert!(!inodes.is_empty(), "the store should hold objects");
    // A job runs, strips, or ships the binary, so it is never the store's
    // read-only object, whatever the filesystem.
    let binaries = binary_outputs(second.path());
    assert!(
        binaries.len() >= 2,
        "the binary and its uplifted copy: {binaries:#?}"
    );
    for binary in &binaries {
        assert!(
            !shares_with(binary, &inodes),
            "{} should not be the store's object",
            binary.display()
        );
        let mode = std::fs::metadata(binary).unwrap().mode();
        assert_ne!(
            mode & 0o200,
            0,
            "{} should be owner-writable, not {mode:o}",
            binary.display()
        );
    }

    // Libraries nobody addresses by path are still linked where the
    // filesystem cannot clone; where it can, each is a clone of its own.
    let libraries = target_files(second.path(), |name| name.ends_with(".rlib"));
    assert!(libraries.len() >= 2, "two rlibs: {libraries:#?}");
    let cloning = clones(second.path());
    for library in &libraries {
        assert_eq!(
            shares_with(library, &inodes),
            !cloning,
            "{} (cloning: {cloning})",
            library.display()
        );
    }
}
