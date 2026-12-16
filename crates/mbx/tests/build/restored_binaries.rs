//! Which restored outputs share the store's object by hard link.

use super::*;
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt as _;

/// Restored by link where the filesystem cannot clone, with the workspace root
/// mapped so a second checkout restores the first one's results.
const SHARED: [(&str, &str); 3] = [
    ("MBX_RESTORE_HARDLINK", "1"),
    // So the first checkout's compiled outputs do not hold the store's objects.
    ("MBX_STORE_HARDLINK", "0"),
    ("MBX_SHARE_WORKSPACE_ROOT", "1"),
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
    // A third checkout restores the same objects. The second one holds them,
    // and a restore stamps its output with the time it ran, so sharing one
    // would make Cargo in the second recompile what depends on it.
    let modified = |libraries: &[PathBuf]| -> Vec<std::time::SystemTime> {
        libraries
            .iter()
            .map(|library| std::fs::metadata(library).unwrap().modified().unwrap())
            .collect()
    };
    let before = modified(&libraries);
    let third = tempfile::tempdir().unwrap();
    copy_sources(first.path(), third.path());
    std::thread::sleep(std::time::Duration::from_millis(20));
    let (restored, _) = build_with(
        third.path(),
        store.path(),
        &reports.path().join("third.json"),
        &SHARED,
    );
    assert_eq!(count(&restored, "misses"), 0, "{restored}");
    assert_eq!(run_above(third.path()), "42");
    assert_eq!(
        modified(&libraries),
        before,
        "a restore elsewhere must not touch this checkout's libraries"
    );
    for library in target_files(third.path(), |name| name.ends_with(".rlib")) {
        assert!(!shares_with(&library, &inodes), "{}", library.display());
    }
}
