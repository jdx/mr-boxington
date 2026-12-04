//! A store that would eat into the cache disk's free-space reserve.

use super::*;

/// A reserve no disk can keep, so every copy into the store is refused.
const RESERVE_PAST_THE_DISK: (&str, &str) = ("MBX_GC_STORE_RESERVE_SIZE", "1PiB");

/// A library, a library above it, and a binary printing `above::doubled()`.
fn write_reserve_project(directory: &Path) {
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

/// Warnings, less the session transport's own: a long temporary directory
/// makes it fall back from a socket and say so, which is not this test's
/// business.
fn warnings(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter(|line| line.to_ascii_lowercase().contains("warn"))
        .filter(|line| !line.contains("listener unavailable"))
        .collect()
}

#[test]
fn a_build_short_of_the_reserve_succeeds_unstored_and_warns_once() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_reserve_project(project.path());

    // Packed incremental state is stored too, so its path is covered as well.
    let (report, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("short.json"),
        &[
            RESERVE_PAST_THE_DISK,
            ("MBX_STORE_HARDLINK", "0"),
            ("MBX_SHARED_INCREMENTAL", "1"),
            ("CARGO_INCREMENTAL", "0"),
        ],
    );

    assert_eq!(run_above(project.path()), "42");
    assert_eq!(count(&report, "stored_bytes"), 0, "{report}");
    let warnings = warnings(&stderr);
    assert_eq!(warnings.len(), 1, "{stderr}");
    assert!(warnings[0].contains("nearly full"), "{stderr}");
    assert!(
        warnings[0].contains(&store.path().display().to_string()),
        "{stderr}"
    );

    // With room again, a fresh build stores what the first could not.
    let fresh = tempfile::tempdir().unwrap();
    write_reserve_project(fresh.path());
    let (report, stderr) = build_with(
        fresh.path(),
        store.path(),
        &reports.path().join("room.json"),
        &[("MBX_STORE_HARDLINK", "0")],
    );
    assert!(count(&report, "stored_bytes") > 0, "{report}");
    assert!(!stderr.contains("nearly full"), "{stderr}");
    assert_eq!(run_above(fresh.path()), "42");
}
