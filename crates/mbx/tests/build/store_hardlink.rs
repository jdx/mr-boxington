//! Storing compiler outputs by hard link when the filesystem cannot clone.

use super::*;
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt as _;

/// Linked, with the workspace root mapped so a second checkout restores the
/// first one's results.
/// Without baseline state: rustc links a unit's `.rmeta` into its incremental
/// session, and the store copies a file that has a second name.
const LINKED: [(&str, &str); 3] = [
    ("MBX_STORE_HARDLINK", "1"),
    ("MBX_SHARE_WORKSPACE_ROOT", "1"),
    ("MBX_SHARED_INCREMENTAL", "0"),
];
const COPIED: [(&str, &str); 1] = [("MBX_STORE_HARDLINK", "0")];

/// A library, a library above it, and a binary printing `above::doubled()`.
fn write_linked_project(directory: &Path) {
    write_dependent_project(directory);
    std::fs::write(
        directory.join("above/src/main.rs"),
        "fn main() { println!(\"{}\", above::doubled()); }\n",
    )
    .unwrap();
    edit_base(directory, 21);
}

fn edit_base(project: &Path, value: u32) {
    std::fs::write(
        project.join("base/src/lib.rs"),
        format!(
            "#![doc = include_str!(\"../../README.md\")]\npub fn value() -> u32 {{ {value} }}\n"
        ),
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

/// The libraries and their metadata under `project`'s target.
fn library_outputs(project: &Path) -> Vec<PathBuf> {
    target_files(project, |name| {
        name.ends_with(".rlib") || name.ends_with(".rmeta")
    })
}

/// The `above` binary: the uplifted `target/debug/above` and the hashed file
/// rustc wrote beside the libraries.
fn binary_outputs(project: &Path) -> Vec<PathBuf> {
    target_files(project, |name| {
        name == "above" || (name.starts_with("above-") && !name.contains('.'))
    })
}

/// The rustc outputs under `project`'s target that a store may share.
fn compiler_outputs(project: &Path) -> Vec<PathBuf> {
    let mut outputs = library_outputs(project);
    outputs.extend(binary_outputs(project));
    outputs
}

fn is_writable(path: &Path) -> bool {
    std::fs::metadata(path).unwrap().mode() & 0o200 != 0
}

/// Assert that each of `outputs` is a writable file of its own, as Cargo
/// leaves the outputs a job runs, strips or ships.
fn assert_independent_and_writable(outputs: &[PathBuf], inodes: &BTreeSet<(u64, u64)>) {
    for output in outputs {
        assert!(
            !shares_with(output, inodes),
            "{} should not be the store's object",
            output.display()
        );
        assert!(
            is_writable(output),
            "{} should stay writable",
            output.display()
        );
    }
}

fn shares_with(path: &Path, inodes: &BTreeSet<(u64, u64)>) -> bool {
    let metadata = std::fs::metadata(path).unwrap();
    inodes.contains(&(metadata.dev(), metadata.ino()))
}

/// Each of `outputs` that is not one of the store's objects, with its inode
/// and link count, for an assertion message.
fn unlinked(outputs: &[PathBuf], inodes: &BTreeSet<(u64, u64)>) -> Vec<String> {
    outputs
        .iter()
        .filter(|output| !shares_with(output, inodes))
        .map(|output| {
            let metadata = std::fs::metadata(output).unwrap();
            format!(
                "{} (inode {}, {} links, {} bytes)",
                output.display(),
                metadata.ino(),
                metadata.nlink(),
                metadata.len()
            )
        })
        .collect()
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
/// the store clones and never links.
fn clones(directory: &Path) -> bool {
    let probe = directory.join("clone-probe");
    std::fs::write(&probe, b"probe").unwrap();
    let cloned = reflink_copy::reflink(&probe, directory.join("clone-probe-copy")).is_ok();
    let _ = std::fs::remove_file(directory.join("clone-probe-copy"));
    std::fs::remove_file(probe).unwrap();
    cloned
}

#[test]
fn linked_outputs_share_the_store_and_later_edits_still_build() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_linked_project(first.path());

    let (seed, _) = build_with(
        first.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &LINKED,
    );
    assert!(count(&seed, "stored_bytes") > 0, "{seed}");
    assert_eq!(run_above(first.path()), "42");

    let libraries = library_outputs(first.path());
    assert!(
        libraries.len() >= 4,
        "two rlibs and their rmetas: {libraries:#?}"
    );
    let binaries = binary_outputs(first.path());
    assert!(
        binaries.len() >= 2,
        "the binary and its uplifted copy: {binaries:#?}"
    );
    let inodes = store_inodes(store.path());
    let cloning = clones(first.path());
    for output in &libraries {
        if cloning {
            // A clone is preferred; nothing is linked on such a filesystem.
            assert!(!shares_with(output, &inodes), "{}", output.display());
            continue;
        }
        assert!(
            shares_with(output, &inodes),
            "{} should be the store's object",
            output.display()
        );
        let mode = std::fs::metadata(output).unwrap().mode();
        assert_eq!(mode & 0o222, 0, "{} should be read-only", output.display());
    }
    // A job runs, strips or ships the binary, so it is never linked.
    assert_independent_and_writable(&binaries, &inodes);

    // Another checkout restores the build from the same objects. The first
    // one holds them, so it gets files of its own.
    copy_sources(first.path(), second.path());
    let (restored, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &LINKED,
    );
    assert_eq!(count(&restored, "misses"), 0, "{restored}");
    assert!(count(&restored, "hits") >= 3, "{restored}");
    assert_eq!(run_above(second.path()), "42");
    for output in library_outputs(second.path()) {
        assert!(
            !shares_with(&output, &inodes),
            "{} should not be shared with the first checkout",
            output.display()
        );
    }
    let restored_binaries = binary_outputs(second.path());
    assert!(restored_binaries.len() >= 2, "{restored_binaries:#?}");
    assert_independent_and_writable(&restored_binaries, &store_inodes(store.path()));

    // An edit in the first checkout recompiles base and its dependents over
    // outputs the store shares. The compiler must write new files rather
    // than through the shared ones.
    edit_base(first.path(), 22);
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("edit.json"),
        &LINKED,
    );
    assert_eq!(run_above(first.path()), "44");
    assert_eq!(run_above(second.path()), "42");
    let (unchanged, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second-again.json"),
        &LINKED,
    );
    assert_eq!(count(&unchanged, "misses"), 0, "{unchanged}");
    assert_eq!(run_above(second.path()), "42");

    // And a second edit builds over whatever the first one left.
    edit_base(first.path(), 30);
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("again.json"),
        &LINKED,
    );
    assert_eq!(run_above(first.path()), "60");
}

#[test]
fn outputs_are_copied_when_store_hardlink_is_off() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_linked_project(project.path());
    let (seed, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &COPIED,
    );
    assert!(count(&seed, "stored_bytes") > 0, "{seed}");
    let inodes = store_inodes(store.path());
    let outputs = compiler_outputs(project.path());
    assert!(outputs.len() >= 5, "{outputs:#?}");
    for output in outputs {
        assert!(!shares_with(&output, &inodes), "{}", output.display());
        assert!(
            is_writable(&output),
            "{} should stay writable",
            output.display()
        );
    }
    assert_eq!(run_above(project.path()), "42");
}

/// The linked project plus a `cdylib` crate over `base`, with a build script
/// in `base`.
fn write_project_with_cdylib_and_build_script(directory: &Path) {
    write_linked_project(directory);
    std::fs::write(
        directory.join("Cargo.toml"),
        "[workspace]\nmembers = [\"base\", \"above\", \"plugin\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("base/build.rs"),
        "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n",
    )
    .unwrap();
    std::fs::create_dir_all(directory.join("plugin/src")).unwrap();
    std::fs::write(
        directory.join("plugin/Cargo.toml"),
        "[package]\nname = \"plugin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\ncrate-type = [\"cdylib\"]\n\n[dependencies]\nbase = { path = \"../base\" }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("plugin/src/lib.rs"),
        "#[no_mangle]\npub extern \"C\" fn plugin_value() -> u32 { base::value() }\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

/// The `plugin` shared library, wherever Cargo put it.
fn shared_library_outputs(project: &Path) -> Vec<PathBuf> {
    target_files(project, |name| name == "libplugin.so")
}

/// The executable rustc built from `base`'s build script, under whichever
/// name this Cargo and mbx's build-script shim leave it.
fn build_script_outputs(project: &Path) -> Vec<PathBuf> {
    target_files(project, |name| {
        (name.starts_with("build_script_build") || name == "build-script-build")
            && !name.ends_with(".d")
            && !name.ends_with(".action")
    })
}

/// Linked, with build scripts left to run: a cached build-script run replaces
/// the compiled script with a shim and keeps a copy of it, so the compiled file
/// Cargo would run is only in the target when the runs are not cached.
const LINKED_WITHOUT_SCRIPT_RUNS: [(&str, &str); 4] = [
    ("MBX_STORE_HARDLINK", "1"),
    ("MBX_SHARE_WORKSPACE_ROOT", "1"),
    ("MBX_SHARED_INCREMENTAL", "0"),
    ("MBX_BUILD_SCRIPT_EXECUTION", "0"),
];

#[test]
#[cfg(target_os = "linux")]
fn shared_libraries_are_copied_and_build_scripts_still_linked() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project_with_cdylib_and_build_script(first.path());
    if clones(first.path()) {
        // A clone is preferred; nothing is linked on such a filesystem.
        return;
    }

    build_with(
        first.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &LINKED_WITHOUT_SCRIPT_RUNS,
    );
    let inodes = store_inodes(store.path());
    let shared = shared_library_outputs(first.path());
    assert!(!shared.is_empty(), "the cdylib should be built");
    assert_independent_and_writable(&shared, &inodes);
    let scripts = build_script_outputs(first.path());
    assert!(!scripts.is_empty(), "the build script should be built");
    assert!(
        scripts.iter().any(|script| shares_with(script, &inodes)),
        "the build script nobody addresses by path should be linked: {scripts:#?}"
    );
    let unlinked_libraries = unlinked(&library_outputs(first.path()), &inodes);
    assert!(
        unlinked_libraries.is_empty(),
        "libraries should still be linked: {unlinked_libraries:#?}"
    );

    copy_sources(first.path(), second.path());
    let (restored, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &LINKED_WITHOUT_SCRIPT_RUNS,
    );
    assert_eq!(count(&restored, "misses"), 0, "{restored}");
    let inodes = store_inodes(store.path());
    let shared = shared_library_outputs(second.path());
    assert!(!shared.is_empty(), "the cdylib should be restored");
    assert_independent_and_writable(&shared, &inodes);
    // The first checkout holds the build script, so this one gets a copy.
    let scripts = build_script_outputs(second.path());
    assert!(!scripts.is_empty(), "the build script should be restored");
    assert!(
        !scripts.iter().any(|script| shares_with(script, &inodes)),
        "the restored build script should not be shared: {scripts:#?}"
    );
}
