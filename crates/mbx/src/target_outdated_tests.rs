use super::*;
use std::time::Duration;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

const LOCKFILE: &str = r#"
version = 4

[[package]]
name = "app"
version = "0.1.0"

[[package]]
name = "dep"
version = "1.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;

/// A Cargo 1.100 unit of `package` that `version` of its registry sources
/// built, with fingerprint `hash` and the dependencies `built_against`.
fn unit(
    profile: &Path,
    package: &str,
    unit: &str,
    version: Option<&str>,
    hash: u64,
    built_against: &[u64],
) -> PathBuf {
    let directory = profile.join("build").join(package).join(unit);
    std::fs::create_dir_all(directory.join("fingerprint")).unwrap();
    std::fs::create_dir_all(directory.join("out")).unwrap();
    let hex = format!("{:016x}", hash.swap_bytes());
    std::fs::write(directory.join(format!("fingerprint/lib-{package}")), hex).unwrap();
    let dependencies = built_against
        .iter()
        .map(|hash| format!(r#"[1,"d",false,{hash}]"#))
        .collect::<Vec<_>>()
        .join(",");
    std::fs::write(
        directory.join(format!("fingerprint/lib-{package}.json")),
        format!(r#"{{"deps":[{dependencies}]}}"#),
    )
    .unwrap();
    if let Some(version) = version {
        std::fs::write(
            directory.join(format!("out/{package}-{unit}.d")),
            format!(
                "out: /home/me/.cargo/registry/src/index.crates.io-1/{package}-{version}/src/lib.rs\n"
            ),
        )
        .unwrap();
    }
    directory
}

/// Date every file below `directory`, and the directories, `age` ago.
fn age(directory: &Path, age: Duration) {
    let time = filetime::FileTime::from_system_time(SystemTime::now() - age);
    for entry in std::fs::read_dir(directory).unwrap().flatten() {
        if entry.file_type().unwrap().is_dir() {
            self::age(&entry.path(), age);
        } else {
            crate::filetime_compat::set_file_times(entry.path(), time, time).unwrap();
        }
    }
    crate::filetime_compat::set_file_times(directory, time, time).unwrap();
}

fn judged(profile: &Path) -> Vec<PathBuf> {
    let locked = LockedPackages::parse(LOCKFILE).unwrap();
    let mut units = units(profile, &locked, SystemTime::now() - DAY);
    units.sort();
    units
}

#[test]
fn selects_a_replaced_version_and_what_was_built_against_it() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    let old = unit(profile, "dep", "old", Some("1.0.0"), 0x0102, &[]);
    // A build script's run has no dep-info, and hangs off what it was
    // built against like any dependent.
    let run = unit(profile, "dep", "run", None, 0x0203, &[0x0102]);
    let dependent = unit(profile, "app", "old", None, 0x0304, &[0x0203]);
    unit(profile, "dep", "new", Some("1.1.0"), 0x0405, &[]);
    unit(profile, "app", "new", None, 0x0506, &[0x0405]);
    age(profile, 3 * DAY);

    let mut expected = vec![old, run, dependent];
    expected.sort();
    assert_eq!(judged(profile), expected);
}

#[test]
fn keeps_a_package_the_lockfile_does_not_name() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    unit(profile, "elsewhere", "a", Some("1.0.0"), 1, &[]);
    // `dep-extra` is its own package, not version `extra-1.0.0` of `dep`.
    unit(profile, "dep-extra", "a", Some("1.0.0"), 2, &[]);
    age(profile, 3 * DAY);

    assert!(judged(profile).is_empty());
}

#[test]
fn keeps_what_a_build_used_recently() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    unit(profile, "dep", "old", Some("1.0.0"), 1, &[]);

    assert!(judged(profile).is_empty());
}

#[test]
fn judging_a_unit_does_not_count_as_using_it() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    unit(profile, "dep", "old", Some("1.0.0"), 1, &[]);
    let kept = unit(profile, "app", "kept", None, 2, &[]);
    age(profile, 3 * DAY);
    let fingerprint = kept.join("fingerprint");
    let before = crate::target_units::last_use(&fingerprint);

    assert_eq!(judged(profile).len(), 1);

    assert_eq!(crate::target_units::last_use(&fingerprint), before);
}

#[test]
fn reads_windows_separators_and_versions_with_suffixes() {
    assert_eq!(
        registry_versions(
            "zstd-sys",
            r"x: C:\Users\me\.cargo\registry\src\index-1\zstd-sys-2.0.9+zstd.1.5.5\src\lib.rs",
        ),
        HashSet::from(["2.0.9+zstd.1.5.5".to_owned()])
    );
    assert_eq!(
        registry_versions("dep", "x: /c/registry/src/i/dep-2.0.0-rc.1/src/lib.rs"),
        HashSet::from(["2.0.0-rc.1".to_owned()])
    );
    assert!(registry_versions("dep", "x: /home/me/project/dep/src/lib.rs").is_empty());
}

#[test]
fn judges_only_the_lockfile_a_build_succeeded_with() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    let view = directory.path().join("view");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&view).unwrap();
    std::fs::write(workspace.join("Cargo.lock"), LOCKFILE).unwrap();
    let later = SystemTime::now() + DAY;
    assert!(LockedPackages::built(&view, &workspace, later).is_none());

    record_build(&view, &lockfile_digest(&workspace).unwrap()).unwrap();
    assert!(LockedPackages::built(&view, &workspace, later).is_some());
    assert!(
        LockedPackages::built(&view, &workspace, SystemTime::now() - DAY).is_none(),
        "the lockfile has not been the built one for long enough"
    );

    std::fs::write(
        workspace.join("Cargo.lock"),
        LOCKFILE.replace("1.1.0", "1.2.0"),
    )
    .unwrap();
    assert!(LockedPackages::built(&view, &workspace, later).is_none());
}

/// A FIFO nobody writes to never opens, as a lockfile does in a folder macOS
/// guards with a prompt nobody is there to answer.
#[cfg(unix)]
#[test]
fn a_lockfile_that_never_opens_is_one_that_cannot_be_read() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("guarded").join("workspace");
    let view = directory.path().join("view");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&view).unwrap();
    std::fs::write(workspace.join("Cargo.lock"), LOCKFILE).unwrap();
    record_build(&view, &lockfile_digest(&workspace).unwrap()).unwrap();
    std::fs::remove_file(workspace.join("Cargo.lock")).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(workspace.join("Cargo.lock"))
        .status()
        .unwrap();
    assert!(made.success());

    let later = SystemTime::now() + DAY;
    let limit = Duration::from_millis(100);
    assert!(LockedPackages::built_within(&view, &workspace, later, limit).is_none());
}
