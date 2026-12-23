use super::*;
use std::time::SystemTime;

/// Seed a build's own profiles, outside any lane.
fn seed(
    view: &Path,
    profiles: &[PathBuf],
    packages: &BTreeSet<String>,
    donors: &[Donor],
) -> SeedOutcome {
    super::seed(
        view,
        Path::new(""),
        profiles,
        packages,
        donors,
        DatePolicy::new(crate::ar::ArDeterminism::Off, ZeroArDate::Set),
    )
}

const LOCKFILE: &str = r#"
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["serde", "local"]

[[package]]
name = "local"
version = "0.1.0"

[[package]]
name = "serde"
version = "1.0.228"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0000000000000000000000000000000000000000000000000000000000000000"

[[package]]
name = "shared-name"
version = "0.1.0"

[[package]]
name = "shared-name"
version = "2.0.0"
source = "git+https://example.com/shared?rev=abc#abc"
"#;

#[test]
fn registry_packages_leave_out_every_name_a_path_package_uses() {
    assert_eq!(
        registry_packages(LOCKFILE),
        BTreeSet::from(["serde".to_owned()])
    );
    assert!(registry_packages("not toml [").is_empty());
}

#[test]
fn profile_directories_follow_the_profile_and_targets() {
    let arguments = |words: &[&str]| {
        words
            .iter()
            .map(|word| word.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        profile_directories(&arguments(&["build"])),
        [PathBuf::from("debug")]
    );
    assert_eq!(
        profile_directories(&arguments(&["test"])),
        [PathBuf::from("debug")]
    );
    assert_eq!(
        profile_directories(&arguments(&["bench"])),
        [PathBuf::from("release")]
    );
    assert_eq!(
        profile_directories(&arguments(&["build", "--profile", "fast"])),
        [PathBuf::from("fast")]
    );
    assert_eq!(
        profile_directories(&arguments(&[
            "build",
            "--release",
            "--target",
            "aarch64-unknown-linux-gnu",
            "--target=/specs/custom.json",
        ])),
        [
            PathBuf::from("release"),
            Path::new("aarch64-unknown-linux-gnu").join("release"),
            Path::new("custom").join("release"),
        ]
    );
}

/// Write a Cargo 1.100 unit with a fingerprint, a writable dep-info file,
/// and a read-only rlib like one restored from the store.
fn unit(profile: &Path, package: &str, hash: &str) -> PathBuf {
    let unit = profile.join("build").join(package).join(hash);
    std::fs::create_dir_all(unit.join("fingerprint")).unwrap();
    std::fs::create_dir_all(unit.join("out")).unwrap();
    std::fs::write(unit.join("fingerprint/lib-x"), b"0123456789abcdef").unwrap();
    std::fs::write(unit.join("out/x.d"), b"dep-info").unwrap();
    let rlib = unit.join("out/libx.rlib");
    std::fs::write(&rlib, b"rlib").unwrap();
    let mut permissions = std::fs::metadata(&rlib).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&rlib, permissions).unwrap();
    unit
}

fn exact(path: &str) -> Spelling {
    Spelling {
        text: path.to_owned(),
        numbered: false,
    }
}

fn donor(directory: &Path) -> Donor {
    Donor {
        directory: directory.to_path_buf(),
        workspace_root: PathBuf::from("/checkouts/donor"),
        updated_secs: SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    }
}

fn registry() -> BTreeSet<String> {
    BTreeSet::from(["serde".to_owned()])
}

#[test]
fn copies_registry_units_and_keeps_their_times() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join(".cargo-lock"), b"").unwrap();
    let serde = unit(&profile, "serde", "0123456789abcdef");
    unit(&profile, "local", "fedcba9876543210");
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    std::fs::File::options()
        .write(true)
        .open(serde.join("out/x.d"))
        .unwrap()
        .set_modified(modified)
        .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    assert_eq!(outcome.donor, Some(PathBuf::from("/checkouts/donor")));
    let copied = to.path().join("debug/build/serde/0123456789abcdef");
    assert_eq!(
        std::fs::read(copied.join("fingerprint/lib-x")).unwrap(),
        b"0123456789abcdef"
    );
    assert_eq!(
        std::fs::metadata(copied.join("out/x.d"))
            .unwrap()
            .modified()
            .unwrap(),
        modified,
        "Cargo compares a unit's times with its dependencies'"
    );
    assert!(
        !to.path().join("debug/build/local").exists(),
        "a path package's unit is never copied"
    );
    assert_eq!(
        std::fs::read_dir(to.path().join("debug/build/serde"))
            .unwrap()
            .count(),
        1,
        "nothing staged is left behind"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let inode = |path: &Path| std::fs::metadata(path).unwrap().ino();
        assert_eq!(
            inode(&copied.join("out/libx.rlib")),
            inode(&serde.join("out/libx.rlib")),
            "a read-only store object is shared"
        );
        assert_ne!(
            inode(&copied.join("out/x.d")),
            inode(&serde.join("out/x.d")),
            "a writable file is copied, so a later build cannot change the donor's"
        );
    }
}

#[test]
fn a_profile_this_checkout_has_built_is_left_alone() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    std::fs::create_dir_all(&profile).unwrap();
    unit(&profile, "serde", "0123456789abcdef");
    std::fs::create_dir_all(to.path().join("debug/build")).unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome, SeedOutcome::default());
    assert!(!to.path().join("debug/build/serde").exists());
}

#[test]
fn a_donor_without_cargo_1_100_units_is_skipped_for_the_next() {
    let old = tempfile::tempdir().unwrap();
    let new = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    // A pre-1.100 profile: units are spread across deps/ and .fingerprint/.
    std::fs::create_dir_all(old.path().join("debug/build/serde-0123456789abcdef")).unwrap();
    std::fs::create_dir_all(old.path().join("debug/.fingerprint/serde-0123456789abcdef")).unwrap();
    let profile = new.path().join("debug");
    unit(&profile, "serde", "0123456789abcdef");

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(old.path()), donor(new.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/0123456789abcdef")
            .is_dir()
    );
}

#[test]
fn a_donor_profile_a_build_is_using_is_skipped() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    unit(&profile, "serde", "0123456789abcdef");
    let mut building = fslock::LockFile::open(&profile.join(".cargo-lock")).unwrap();
    assert!(building.try_lock().unwrap());

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome, SeedOutcome::default());
    assert!(!to.path().join("debug/build").exists());
}

/// Put a build-script launcher in `unit` that execs the mbx pinned under
/// `identity`, as `install` leaves one where no shebang can name the binary.
#[cfg(unix)]
fn launcher(unit: &Path, identity: &str) -> PathBuf {
    let launcher = unit.join("out/build_script_build");
    std::fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nMBX_BUILD_SCRIPT_SHIM_PATH=\"$0\" exec \"$(dirname \"$0\")/../../../../.mbx-build-script-shims/{identity}/mbx\" \"$@\"\n"
        ),
    )
    .unwrap();
    preserve_real(&launcher);
    launcher
}

/// The compiled script mbx keeps beside the one it stands in for.
fn preserve_real(launcher: &Path) {
    std::fs::write(
        crate::session::build_script_real_path(launcher),
        b"compiled build script",
    )
    .unwrap();
}

/// The name this mbx is pinned under.
fn running_identity() -> String {
    crate::build_script::pinned_binary_identity(&std::env::current_exe().unwrap()).unwrap()
}

/// Pin `content` as the mbx binary `identity` names in `profile`.
#[cfg(unix)]
fn pin(profile: &Path, identity: &str, content: &[u8]) {
    let pinned = profile
        .join(".mbx-build-script-shims")
        .join(identity)
        .join("mbx");
    std::fs::create_dir_all(pinned.parent().unwrap()).unwrap();
    std::fs::write(pinned, content).unwrap();
}

#[cfg(unix)]
#[test]
fn a_copied_launcher_starts_the_running_mbx_and_not_the_donors() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    let original = launcher(&unit(&profile, "serde", "0123456789abcdef"), "0123abcd");
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    crate::materialize::set_modified(&original, modified).unwrap();
    pin(&profile, "0123abcd", b"an older mbx");
    // A `build/` that was deleted, or a copy that was interrupted, leaves
    // binaries behind, and one can have the name the donor's launcher uses.
    let destination = to.path().join("debug");
    pin(&destination, "0123abcd", b"an older mbx");

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    let copied = destination.join("build/serde/0123456789abcdef/out/build_script_build");
    let identity = running_identity();
    assert_eq!(
        crate::build_script::pinned_identity(&copied).as_deref(),
        Some(identity.as_str())
    );
    assert_eq!(pinned_len(&destination, &identity), running_len());
    assert_eq!(
        std::fs::metadata(&copied).unwrap().modified().unwrap(),
        modified,
        "Cargo reads this time for freshness"
    );
    assert_eq!(
        crate::build_script::pinned_identity(&original).as_deref(),
        Some("0123abcd"),
        "the donor's launcher should be left as it was"
    );
}

/// An mbx that could not install its launcher leaves a complete copy of
/// itself at the build script's path.
#[test]
fn a_copied_complete_mbx_is_replaced_and_an_unwrapped_script_is_not() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    let name = format!("build_script_build{}", std::env::consts::EXE_SUFFIX);
    let wrapped = unit(&profile, "serde", "0123456789abcdef")
        .join("out")
        .join(&name);
    std::fs::write(&wrapped, b"an older mbx").unwrap();
    preserve_real(&wrapped);
    let plain = unit(&profile, "serde", "fedcba9876543210")
        .join("out")
        .join(&name);
    std::fs::write(&plain, b"compiled build script").unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 2);
    let units = to.path().join("debug/build/serde");
    let replaced = std::fs::read(units.join("0123456789abcdef/out").join(&name)).unwrap();
    #[cfg(unix)]
    assert!(replaced.starts_with(b"#!"));
    #[cfg(mbx_build_script_launcher)]
    assert_eq!(
        crate::build_script_launcher::trailer_identity(&replaced),
        Some(running_identity().as_str())
    );
    assert_ne!(replaced, b"an older mbx");
    assert_eq!(
        std::fs::read(units.join("fedcba9876543210/out").join(&name)).unwrap(),
        b"compiled build script"
    );
}

#[cfg(unix)]
#[test]
fn a_unit_whose_launcher_cannot_be_given_a_binary_is_not_copied() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    launcher(&unit(&profile, "serde", "0123456789abcdef"), "0123abcd");
    // A file where the pinned binaries go, so none can be put there.
    let destination = to.path().join("debug");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(destination.join(".mbx-build-script-shims"), b"").unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 0);
    assert!(!destination.join("build/serde/0123456789abcdef").exists());
    assert!(
        std::fs::read_dir(&destination)
            .unwrap()
            .flatten()
            .all(|entry| !entry.file_name().to_string_lossy().contains(STAGING_SUFFIX)),
        "the unit left out should leave no staging directory"
    );
}

/// Put a build-script launcher where Cargo before 1.100 runs one, naming the
/// mbx pinned under `identity` in `root` outright, as `install` does when a
/// shebang can.
#[cfg(unix)]
fn shebang_launcher(profile: &Path, unit: &str, root: &Path, identity: &str) -> PathBuf {
    let launcher = profile.join("build").join(unit).join("build-script-build");
    std::fs::create_dir_all(launcher.parent().unwrap()).unwrap();
    std::fs::write(
        &launcher,
        format!(
            "#!{}/.mbx-build-script-shims/{identity}/mbx\n",
            root.display()
        ),
    )
    .unwrap();
    // The compiled script mbx keeps beside it is not a launcher.
    std::fs::write(
        launcher.with_file_name("build-script-build.mbx-real"),
        b"compiled build script",
    )
    .unwrap();
    launcher
}

/// The size of what `profile` pins under `identity`, if it pins anything.
#[cfg(unix)]
fn pinned_len(profile: &Path, identity: &str) -> Option<u64> {
    let pinned = profile
        .join(".mbx-build-script-shims")
        .join(identity)
        .join("mbx");
    std::fs::metadata(pinned)
        .ok()
        .map(|metadata| metadata.len())
}

/// The size of the binary a repair pins: the one running it.
#[cfg(unix)]
fn running_len() -> Option<u64> {
    let running = std::env::current_exe().unwrap();
    Some(std::fs::metadata(running).unwrap().len())
}

/// `Swatinem/rust-cache` saves a profile's `build`, `.fingerprint` and `deps`
/// and nothing beside them, so the next job's profile has the launchers and
/// neither the binaries they exec nor the record of where the profile was.
#[cfg(unix)]
#[test]
fn a_profile_restored_without_its_pinned_binaries_gets_them_back() {
    let target = tempfile::Builder::new()
        .prefix("m")
        .tempdir_in("/tmp")
        .unwrap();
    let profile = target.path().join("debug");
    // One launcher in each layout, and of each kind.
    let nested = launcher(&unit(&profile, "serde", "0123456789abcdef"), "0123abcd");
    let flat = shebang_launcher(&profile, "libc-fedcba9876543210", &profile, "89ef4567");
    let written = std::fs::read_to_string(&flat).unwrap();

    repair_all_launchers(target.path(), &[PathBuf::from("debug")]);

    for identity in ["0123abcd", "89ef4567"] {
        assert_eq!(
            pinned_len(&profile, identity),
            running_len(),
            "the running mbx should be pinned as {identity}"
        );
    }
    assert_eq!(
        crate::build_script::pinned_identity(&nested).as_deref(),
        Some("0123abcd")
    );
    assert_eq!(
        std::fs::read_to_string(&flat).unwrap(),
        written,
        "a launcher that already names this profile is not rewritten"
    );
    assert_eq!(
        std::fs::read(profile.join(LAUNCHER_ROOT_MARKER)).ok(),
        launcher_root(&profile),
        "the profile should be recorded as repaired where it is"
    );
}

/// A cache step can also restore the pruned profile somewhere other than
/// where it was saved, below a target triple as well as directly.
#[cfg(unix)]
#[test]
fn a_profile_restored_elsewhere_without_its_pinned_binaries_is_repaired() {
    let target = tempfile::Builder::new()
        .prefix("m")
        .tempdir_in("/tmp")
        .unwrap();
    let profile = target.path().join("x86_64-unknown-linux-gnu/release");
    let saved = Path::new("/somewhere/else/target/x86_64-unknown-linux-gnu/release");
    let script = shebang_launcher(&profile, "libc-fedcba9876543210", saved, "89ef4567");

    repair_all_launchers(target.path(), &[]);

    let launcher = std::fs::read_to_string(&script).unwrap();
    let interpreter = Path::new(launcher.strip_prefix("#!").unwrap().trim_end());
    assert!(
        interpreter.starts_with(&profile),
        "the launcher should name this profile: {launcher:?}"
    );
    assert_eq!(
        std::fs::metadata(interpreter).ok().map(|file| file.len()),
        running_len(),
        "the running mbx should be pinned where the launcher names it"
    );
}

#[cfg(unix)]
#[test]
fn a_binary_a_profile_still_pins_is_kept_when_another_is_missing() {
    let target = tempfile::tempdir().unwrap();
    let profile = target.path().join("debug");
    launcher(&unit(&profile, "serde", "0123456789abcdef"), "0123abcd");
    launcher(&unit(&profile, "serde", "fedcba9876543210"), "89ef4567");
    pin(&profile, "0123abcd", b"the mbx that built it");

    repair_launchers(&profile, true);

    assert_eq!(
        std::fs::read(profile.join(".mbx-build-script-shims/0123abcd/mbx")).unwrap(),
        b"the mbx that built it"
    );
    assert_eq!(pinned_len(&profile, "89ef4567"), running_len());
}

/// A unit directory that cannot be listed may hold a launcher. Recording the
/// profile as repaired would keep the next build from looking there again.
#[cfg(unix)]
#[test]
fn a_unit_that_cannot_be_listed_leaves_the_profile_to_be_repaired_again() {
    use std::os::unix::fs::PermissionsExt as _;
    let target = tempfile::tempdir().unwrap();
    let profile = target.path().join("debug");
    launcher(&unit(&profile, "serde", "0123456789abcdef"), "0123abcd");
    let hidden = shebang_launcher(&profile, "libc-fedcba9876543210", &profile, "89ef4567");
    let closed = hidden.parent().unwrap();
    // A restore that kept the record of a repaired profile and not the
    // binaries: the record must not outlive a repair that stops halfway.
    let marker = profile.join(LAUNCHER_ROOT_MARKER);
    std::fs::write(&marker, launcher_root(&profile).unwrap()).unwrap();
    std::fs::set_permissions(closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let listable = std::fs::read_dir(closed).is_ok();

    repair_launchers(&profile, true);
    let (listed, recorded) = (pinned_len(&profile, "0123abcd"), marker.exists());
    // Reopened before anything is asserted, so the directory can be removed.
    std::fs::set_permissions(closed, std::fs::Permissions::from_mode(0o755)).unwrap();
    if listable {
        eprintln!("skipped: this user can list a directory with no permissions");
        return;
    }

    assert_eq!(
        listed,
        running_len(),
        "a launcher that was found should still be repaired"
    );
    assert!(
        !recorded,
        "a profile with an unlisted unit is not known to be repaired"
    );

    repair_launchers(&profile, true);

    assert_eq!(pinned_len(&profile, "89ef4567"), running_len());
    assert!(marker.exists());
}

/// A build script that cannot be read may be a launcher, so it holds the
/// record back as an unlisted directory does.
#[cfg(unix)]
#[test]
fn a_build_script_that_cannot_be_read_leaves_the_profile_to_be_repaired_again() {
    use std::os::unix::fs::PermissionsExt as _;
    let target = tempfile::tempdir().unwrap();
    let profile = target.path().join("debug");
    launcher(&unit(&profile, "serde", "0123456789abcdef"), "0123abcd");
    let closed = shebang_launcher(&profile, "libc-fedcba9876543210", &profile, "89ef4567");
    let marker = profile.join(LAUNCHER_ROOT_MARKER);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable = std::fs::read(&closed).is_ok();

    repair_launchers(&profile, true);
    let (read, recorded) = (pinned_len(&profile, "0123abcd"), marker.exists());
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
    if readable {
        eprintln!("skipped: this user can read a file with no permissions");
        return;
    }

    assert_eq!(
        read,
        running_len(),
        "a launcher that was read should still be repaired"
    );
    assert!(
        !recorded,
        "a profile with an unread build script is not known to be repaired"
    );

    repair_launchers(&profile, true);

    assert_eq!(pinned_len(&profile, "89ef4567"), running_len());
    assert!(marker.exists());
}

/// Every directory below a target directory is looked at, so one that holds
/// no launcher has to come through untouched: a profile built without mbx, or
/// with build-script caching off, and whatever else has a `build` in it.
#[cfg(unix)]
#[test]
fn a_profile_with_no_launchers_is_left_as_it_was() {
    let target = tempfile::tempdir().unwrap();
    let profile = target.path().join("debug");
    let compiled = unit(&profile, "serde", "0123456789abcdef").join("out/build_script_build");
    std::fs::write(&compiled, b"a build script mbx never replaced").unwrap();
    let flat = profile.join("build/libc-fedcba9876543210/build-script-build");
    std::fs::create_dir_all(flat.parent().unwrap()).unwrap();
    std::fs::write(&flat, b"#!/bin/sh\nexec /usr/bin/true\n").unwrap();
    // A launcher's text somewhere Cargo never runs a build script from.
    let output = profile.join("build/libc-0000000000000000/out/vendor/build-script-build");
    std::fs::create_dir_all(output.parent().unwrap()).unwrap();
    std::fs::write(
        &output,
        "#!/elsewhere/.mbx-build-script-shims/89ef4567/mbx\n",
    )
    .unwrap();

    repair_all_launchers(target.path(), &[PathBuf::from("debug")]);

    assert_eq!(
        std::fs::read_dir(&profile)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect::<Vec<_>>(),
        ["build"],
        "nothing should be added to a profile with no launcher to repair"
    );
    assert_eq!(
        std::fs::read_to_string(&output).unwrap(),
        "#!/elsewhere/.mbx-build-script-shims/89ef4567/mbx\n"
    );
}

#[test]
fn only_units_the_donors_last_build_read_are_copied() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    if !crate::target_units::access_times_tracked(from.path()) {
        return;
    }
    let profile = from.path().join("debug");
    unit(&profile, "serde", "0123456789abcdef");
    let stale = unit(&profile, "serde", "fedcba9876543210");
    let old = SystemTime::now() - Duration::from_secs(10 * 24 * 60 * 60);
    for entry in std::fs::read_dir(stale.join("fingerprint"))
        .unwrap()
        .flatten()
    {
        std::fs::File::options()
            .write(true)
            .open(entry.path())
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(old)
                    .set_modified(old),
            )
            .unwrap();
    }
    // Windows opens a directory only with backup semantics, and setting its
    // times needs attribute access that a plain open does not ask for.
    #[cfg(windows)]
    let fingerprint = {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(stale.join("fingerprint"))
            .unwrap()
    };
    #[cfg(not(windows))]
    let fingerprint = std::fs::File::open(stale.join("fingerprint")).unwrap();
    fingerprint.set_modified(old).unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/0123456789abcdef")
            .is_dir()
    );
    assert!(
        !to.path()
            .join("debug/build/serde/fedcba9876543210")
            .exists()
    );
}

#[test]
fn only_cargo_1_100_and_later_keep_units_in_directories() {
    assert!(keeps_units_in_directories(
        "cargo 1.100.0-nightly (98a09e7e7 2026-09-16)\n"
    ));
    assert!(keeps_units_in_directories("cargo 1.101.2 (abc 2027-01-01)"));
    assert!(keeps_units_in_directories("cargo 2.0.0"));
    assert!(!keeps_units_in_directories(
        "cargo 1.99.0-beta.7 (5f94df478 2026-08-27)"
    ));
    assert!(!keeps_units_in_directories(
        "cargo 1.98.1 (797e8a9bc 2026-08-05)"
    ));
    assert!(!keeps_units_in_directories("not cargo"));
    assert!(!keeps_units_in_directories(""));
}

#[test]
fn a_donor_with_nothing_usable_falls_through_to_the_next() {
    let unrelated = tempfile::tempdir().unwrap();
    let matching = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&unrelated.path().join("debug"), "tokio", "0123456789abcdef");
    unit(&matching.path().join("debug"), "serde", "0123456789abcdef");

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(unrelated.path()), donor(matching.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/0123456789abcdef")
            .is_dir()
    );
    assert!(!to.path().join("debug/build/tokio").exists());
}

#[test]
fn recency_follows_the_profiles_own_latest_build() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    // A later build of another profile or project claimed the donor since.
    let mut later = donor(from.path());
    later.updated_secs += 10 * 24 * 60 * 60;

    let outcome = seed(to.path(), &[PathBuf::from("debug")], &registry(), &[later]);

    assert_eq!(outcome.units, 1);
}

#[test]
fn a_target_triple_the_donor_built_is_seeded_too() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    // Chosen by `build.target` or `--target host-tuple`, so the arguments
    // never name it.
    let triple = Path::new("aarch64-unknown-linux-gnu").join("debug");
    unit(&from.path().join(&triple), "serde", "fedcba9876543210");

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 2);
    assert!(
        to.path()
            .join(&triple)
            .join("build/serde/fedcba9876543210")
            .is_dir()
    );
}

#[test]
fn a_target_triple_directory_cargo_tagged_is_seeded() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    // A target chosen by `build.target` is in no argument, and Cargo tags the
    // directory it creates for it.
    let triple = from.path().join("x86_64-unknown-linux-gnu");
    unit(&triple.join("debug"), "serde", "fedcba9876543210");
    std::fs::write(
        triple.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55",
    )
    .unwrap();
    // A seed interrupted before it tagged the directory left this behind.
    std::fs::create_dir_all(to.path().join("x86_64-unknown-linux-gnu/debug")).unwrap();

    let abandoned = to
        .path()
        .join("x86_64-unknown-linux-gnu")
        .join(format!(".CACHEDIR.TAG{STAGING_SUFFIX}1"));
    std::fs::write(&abandoned, "").unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 2);
    assert!(
        to.path()
            .join("x86_64-unknown-linux-gnu/debug/build/serde/fedcba9876543210")
            .is_dir()
    );
    assert!(
        to.path()
            .join("x86_64-unknown-linux-gnu/CACHEDIR.TAG")
            .is_file()
    );
    assert!(!abandoned.exists());
}

#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_tagged_is_left_for_cargo_to_create() {
    use std::os::unix::fs::PermissionsExt;

    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    let triple = from.path().join("x86_64-unknown-linux-gnu");
    unit(&triple.join("debug"), "serde", "fedcba9876543210");
    let tag = triple.join("CACHEDIR.TAG");
    std::fs::write(&tag, "Signature: 8a477f597d28d172789f06886806bc55").unwrap();
    std::fs::set_permissions(&tag, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it regardless.
    if std::fs::read(&tag).is_ok() {
        return;
    }

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(!to.path().join("x86_64-unknown-linux-gnu").exists());
}

#[test]
fn a_nested_target_directory_in_the_donor_is_not_mirrored() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    // `cargo build --target-dir target/nested`: Cargo keeps its compiler
    // record at the root of a target directory.
    let nested = from.path().join("nested");
    unit(&nested.join("debug"), "serde", "fedcba9876543210");
    std::fs::write(
        nested.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55",
    )
    .unwrap();

    std::fs::write(nested.join(".rustc_info.json"), "{}").unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(!to.path().join("nested").exists());
}

#[test]
fn a_lane_is_seeded_from_the_same_lane_in_the_donor() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    unit(
        &from.path().join("check/debug"),
        "serde",
        "fedcba9876543210",
    );

    let outcome = super::seed(
        to.path(),
        Path::new("check"),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
        DatePolicy::new(crate::ar::ArDeterminism::Off, ZeroArDate::Set),
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("check/debug/build/serde/fedcba9876543210")
            .is_dir()
    );
    assert!(
        !to.path().join("debug").exists(),
        "a lane's build should leave the build profiles alone"
    );
}

#[cfg(unix)]
#[test]
fn symbolic_links_are_recreated_pointing_into_the_copy() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let source = unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    std::fs::write(source.join("out/generated.rs"), b"generated").unwrap();
    std::os::unix::fs::symlink(
        source.join("out/generated.rs"),
        source.join("out/absolute.rs"),
    )
    .unwrap();
    std::os::unix::fs::symlink("generated.rs", source.join("out/relative.rs")).unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    let copied = to.path().join("debug/build/serde/0123456789abcdef");
    assert_eq!(
        std::fs::read_link(copied.join("out/absolute.rs")).unwrap(),
        copied.join("out/generated.rs"),
        "a link into the unit should point into this checkout's copy"
    );
    assert_eq!(
        std::fs::read_link(copied.join("out/relative.rs")).unwrap(),
        Path::new("generated.rs")
    );
    assert_eq!(
        std::fs::read(copied.join("out/absolute.rs")).unwrap(),
        b"generated"
    );
}

/// Give `unit` a build script's recorded run: `OUT_DIR` and its stdout.
fn run_output(unit: &Path, out_dir: &Path, stdout: &str) {
    std::fs::create_dir_all(unit.join("run")).unwrap();
    std::fs::write(
        unit.join("run/root-output"),
        out_dir.to_string_lossy().as_bytes(),
    )
    .unwrap();
    std::fs::write(unit.join("run/stdout"), stdout).unwrap();
}

#[test]
fn build_script_output_may_name_only_its_own_out_dir() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    let own = unit(&profile, "serde", "0123456789abcdef");
    run_output(
        &own,
        &own.join("out"),
        &format!(
            "cargo:rustc-link-search=native={}\n",
            own.join("out").display()
        ),
    );
    let foreign = unit(&profile, "serde", "fedcba9876543210");
    run_output(
        &foreign,
        &foreign.join("out"),
        &format!(
            "cargo:rustc-link-search=native={}\n",
            profile.join("build/other/0000000000000000/out").display()
        ),
    );

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    let copied = to.path().join("debug/build/serde");
    assert!(
        copied.join("0123456789abcdef").is_dir(),
        "Cargo rewrites the recorded OUT_DIR itself"
    );
    assert!(
        !copied.join("fedcba9876543210").exists(),
        "any other path into the donor would keep pointing there"
    );
}

#[test]
fn a_build_script_file_naming_the_donor_keeps_the_unit_out() {
    // Cargo rewrites the recorded OUT_DIR only in the stdout it replays. A
    // file the script left, such as CMake's cache, keeps naming the donor.
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    let clean = unit(&profile, "serde", "0123456789abcdef");
    run_output(&clean, &clean.join("out"), "cargo:rerun-if-changed=x\n");
    std::fs::write(clean.join("out/note.txt"), "names no checkout").unwrap();
    let naming = unit(&profile, "serde", "fedcba9876543210");
    run_output(&naming, &naming.join("out"), "cargo:rerun-if-changed=x\n");
    std::fs::create_dir(naming.join("out/build")).unwrap();
    std::fs::write(
        naming.join("out/build/CMakeCache.txt"),
        format!("BUILD_DIR:PATH={}/out/build\n", naming.display()),
    )
    .unwrap();
    // A compiler unit has no recorded run, and its outputs are not scanned.
    let compiled = unit(&profile, "serde", "aaaaaaaaaaaaaaaa");
    std::fs::write(
        compiled.join("out/x.d"),
        format!("{}: src/lib.rs\n", compiled.display()),
    )
    .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 2);
    let copied = to.path().join("debug/build/serde");
    assert!(copied.join("0123456789abcdef").is_dir());
    assert!(copied.join("aaaaaaaaaaaaaaaa").is_dir());
    assert!(
        !copied.join("fedcba9876543210").exists(),
        "a copied CMakeCache.txt would make the script fail in this checkout"
    );
}

#[cfg(unix)]
#[test]
fn a_link_elsewhere_into_the_donor_keeps_the_unit_out() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    let source = unit(&profile, "serde", "0123456789abcdef");
    let sibling = unit(&profile, "tokio", "fedcba9876543210");
    std::os::unix::fs::symlink(
        sibling.join("out/libx.rlib"),
        source.join("out/shared.rlib"),
    )
    .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome, SeedOutcome::default());
    assert!(
        !to.path().join("debug/build").exists(),
        "a unit that could not be copied leaves nothing that looks built"
    );
}

#[cfg(unix)]
#[test]
fn a_donor_whose_units_all_fail_to_copy_does_not_block_the_next() {
    let failing = tempfile::tempdir().unwrap();
    let working = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = failing.path().join("debug");
    let source = unit(&profile, "serde", "0123456789abcdef");
    std::os::unix::fs::symlink(profile.join("elsewhere"), source.join("out/escape")).unwrap();
    unit(&working.path().join("debug"), "serde", "fedcba9876543210");

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(failing.path()), donor(working.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/fedcba9876543210")
            .is_dir()
    );
    assert!(
        std::fs::read_dir(to.path().join("debug"))
            .unwrap()
            .flatten()
            .all(|entry| !entry.file_name().to_string_lossy().contains(STAGING_SUFFIX)),
        "nothing staged is left behind"
    );
}

/// A donor whose checkout reaches its managed directory through `target`.
fn linked_donor(view: &Path, checkout: &Path) -> Donor {
    Donor {
        directory: view.to_path_buf(),
        workspace_root: checkout.to_path_buf(),
        updated_secs: donor(view).updated_secs,
    }
}

#[test]
fn paths_spelled_through_the_donors_target_link_are_checked_too() {
    let view = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = view.path().join("debug");
    let linked = checkout.path().join("target/debug");
    // Cargo records these through `<checkout>/target`, not the managed path.
    let own = unit(&profile, "serde", "0123456789abcdef");
    let own_out = linked.join("build/serde/0123456789abcdef/out");
    run_output(
        &own,
        &own_out,
        &format!("cargo:rustc-link-search=native={}\n", own_out.display()),
    );
    let foreign = unit(&profile, "serde", "fedcba9876543210");
    run_output(
        &foreign,
        &linked.join("build/serde/fedcba9876543210/out"),
        &format!(
            "cargo:rustc-link-search=native={}\n",
            linked.join("build/other/0000000000000000/out").display()
        ),
    );

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[linked_donor(view.path(), checkout.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/0123456789abcdef")
            .is_dir()
    );
    assert!(
        !to.path()
            .join("debug/build/serde/fedcba9876543210")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn links_spelled_through_the_donors_target_link_are_handled() {
    let view = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = view.path().join("debug");
    let linked = checkout.path().join("target/debug");
    let inside = unit(&profile, "serde", "0123456789abcdef");
    std::os::unix::fs::symlink(
        linked.join("build/serde/0123456789abcdef/out/x.d"),
        inside.join("out/alias.d"),
    )
    .unwrap();
    let escaping = unit(&profile, "serde", "fedcba9876543210");
    std::os::unix::fs::symlink(
        linked.join("build/tokio/0000000000000000/out/libx.rlib"),
        escaping.join("out/shared.rlib"),
    )
    .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[linked_donor(view.path(), checkout.path())],
    );

    assert_eq!(outcome.units, 1);
    let copied = to.path().join("debug/build/serde/0123456789abcdef");
    assert_eq!(
        std::fs::read_link(copied.join("out/alias.d")).unwrap(),
        copied.join("out/x.d"),
        "a link into the unit through the checkout's target link points into the copy"
    );
    assert!(
        !to.path()
            .join("debug/build/serde/fedcba9876543210")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn a_relative_link_out_of_its_unit_keeps_the_unit_out() {
    let view = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = view.path().join("debug");
    let inside = unit(&profile, "serde", "0123456789abcdef");
    std::os::unix::fs::symlink("x.d", inside.join("out/alias.d")).unwrap();
    let escaping = unit(&profile, "serde", "fedcba9876543210");
    // Resolves to a sibling unit here; from the copy it would resolve into
    // whatever sits at the same place relative to this checkout.
    std::os::unix::fs::symlink(
        "../../../tokio/0000000000000000/out/libx.rlib",
        escaping.join("out/shared.rlib"),
    )
    .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(view.path())],
    );

    assert_eq!(outcome.units, 1);
    let copied = to.path().join("debug/build/serde/0123456789abcdef");
    assert_eq!(
        std::fs::read_link(copied.join("out/alias.d")).unwrap(),
        Path::new("x.d")
    );
    assert!(
        !to.path()
            .join("debug/build/serde/fedcba9876543210")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn a_link_through_dot_dot_keeps_the_unit_out() {
    let view = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = view.path().join("debug");
    // Harmless by name, but `out/` could itself be a link that `..` climbs
    // back out of somewhere else.
    let roundabout = unit(&profile, "serde", "0123456789abcdef");
    std::os::unix::fs::symlink(
        roundabout.join("out/../out/x.d"),
        roundabout.join("out/alias.d"),
    )
    .unwrap();
    let escaping = unit(&profile, "serde", "fedcba9876543210");
    std::os::unix::fs::symlink(
        escaping.join("out/../../../tokio/0000000000000000/out/libx.rlib"),
        escaping.join("out/shared.rlib"),
    )
    .unwrap();
    let plain = unit(&profile, "serde", "1111111111111111");
    std::os::unix::fs::symlink(plain.join("out/x.d"), plain.join("out/alias.d")).unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(view.path())],
    );

    assert_eq!(outcome.units, 1);
    let copied = to.path().join("debug/build/serde/1111111111111111");
    assert_eq!(
        std::fs::read_link(copied.join("out/alias.d")).unwrap(),
        copied.join("out/x.d")
    );
}

#[cfg(unix)]
#[test]
fn a_relative_link_that_climbs_out_and_back_keeps_the_unit_out() {
    let view = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = view.path().join("debug");
    let source = unit(&profile, "serde", "0123456789abcdef");
    // Leaves the unit by `..` and names the donor's own unit on the way back
    // down: the same file here, but the donor's copy from any other checkout.
    let view_name = view.path().file_name().unwrap().to_str().unwrap();
    std::os::unix::fs::symlink(
        format!("../../../../../../{view_name}/debug/build/serde/0123456789abcdef/out/x.d"),
        source.join("out/roundabout.d"),
    )
    .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(view.path())],
    );

    assert_eq!(outcome, SeedOutcome::default());
}

#[test]
fn a_donor_path_deep_in_a_large_output_file_is_found() {
    let directory = tempfile::tempdir().unwrap();
    let mut contents = vec![b'x'; 3 * 1024 * 1024];
    // Straddle a read boundary so a path split across two chunks is caught.
    let at = 64 * 1024 - 5;
    contents.splice(at..at, b"/donor/checkout/target".iter().copied());
    std::fs::write(directory.path().join("big.bin"), contents).unwrap();

    let found = donor_path_in_files(directory.path(), &[exact("/donor/checkout/target")]);

    assert_eq!(found.as_deref(), Some("/donor/checkout/target"));
}

#[test]
fn binary_output_preserves_split_unicode_and_lossy_donor_matches() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("binary");
    for (raw, expected) in [
        ("/é/out".as_bytes(), "/é/out"),
        (b"/\xff/out".as_slice(), "/\u{fffd}/out"),
    ] {
        let mut contents = vec![0xfe; SCAN_CHUNK - 2];
        contents.extend_from_slice(raw);
        std::fs::write(&file, contents).unwrap();
        let found = donor_path_in_files(directory.path(), &[exact(expected)]);
        assert_eq!(found.as_deref(), Some(expected));
    }
}

#[test]
fn a_donor_path_spelled_with_forward_slashes_is_found() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("cache.txt"),
        "DIR=C:/work/donor/target/debug\n",
    )
    .unwrap();

    let found = donor_path_in_files(directory.path(), &[exact(r"C:\work\donor\target")]);

    assert!(found.is_some());
}

#[test]
fn output_past_the_scan_budget_keeps_the_unit_out() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("huge.bin");
    let handle = std::fs::File::create(&file).unwrap();
    handle.set_len(SCAN_BUDGET + 1).unwrap();

    let found = donor_path_in_files(directory.path(), &[exact("/donor")]);

    assert!(found.is_some_and(|reason| reason.contains("scan budget")));
}

#[test]
fn a_donor_path_in_stdout_spelled_with_forward_slashes_is_found() {
    let from = tempfile::tempdir().unwrap();
    let unit = from.path().join("unit");
    std::fs::create_dir_all(unit.join("run")).unwrap();
    std::fs::write(
        unit.join("run/stdout"),
        "cargo:rustc-link-search=C:/work/donor/target/x\n",
    )
    .unwrap();
    let donor = Donor {
        directory: PathBuf::from(r"C:\work\donor\target"),
        workspace_root: PathBuf::from(r"C:\work\donor"),
        ..donor(from.path())
    };

    assert!(foreign_path_in_output(&unit, &donor).is_some());
}

/// A compiler record as Cargo writes it, with one probe per `(key, success)`.
fn compiler_record(fingerprint: u64, probes: &[(&str, bool)]) -> Vec<u8> {
    let outputs: serde_json::Map<_, _> = probes
        .iter()
        .map(|(key, success)| {
            let output = serde_json::json!({
                "success": success,
                "status": if *success { "" } else { "exit status: 1" },
                "code": if *success { 0 } else { 1 },
                "stdout": format!("answer to {key}"),
                "stderr": "",
            });
            (key.to_string(), output)
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "rustc_fingerprint": fingerprint,
        "outputs": outputs,
        "successes": {},
    }))
    .unwrap()
}

fn read_record(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn a_target_directory_without_a_compiler_record_takes_a_donors() {
    let older = tempfile::tempdir().unwrap();
    let recent = tempfile::tempdir().unwrap();
    let without = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    std::fs::write(
        older.path().join(COMPILER_RECORD),
        compiler_record(1, &[("11", true)]),
    )
    .unwrap();
    // The largest fingerprint Cargo can write has to survive the copy.
    let recent_record = compiler_record(u64::MAX, &[("21", true), ("22", true)]);
    std::fs::write(recent.path().join(COMPILER_RECORD), &recent_record).unwrap();

    // Donors arrive most recent first; one with no record is passed over.
    let donors = [
        donor(without.path()),
        donor(recent.path()),
        donor(older.path()),
    ];
    assert!(seed_compiler_record(to.path(), Path::new(""), &donors));

    assert_eq!(
        read_record(&to.path().join(COMPILER_RECORD)),
        serde_json::from_slice::<serde_json::Value>(&recent_record).unwrap()
    );
    let left: Vec<_> = std::fs::read_dir(to.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, [std::ffi::OsString::from(COMPILER_RECORD)]);
}

#[test]
fn a_probe_that_failed_in_the_donor_is_asked_again() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    std::fs::write(
        from.path().join(COMPILER_RECORD),
        compiler_record(7, &[("1", true), ("2", false), ("3", true)]),
    )
    .unwrap();

    assert!(seed_compiler_record(
        to.path(),
        Path::new(""),
        &[donor(from.path())]
    ));

    // Cargo replays a recorded failure without running rustc, so only what
    // succeeded may follow into a new checkout.
    assert_eq!(
        read_record(&to.path().join(COMPILER_RECORD)),
        serde_json::from_slice::<serde_json::Value>(&compiler_record(
            7,
            &[("1", true), ("3", true)]
        ))
        .unwrap()
    );
}

#[test]
fn a_record_with_nothing_to_offer_is_passed_over_for_the_next_donor() {
    let failed = tempfile::tempdir().unwrap();
    let garbled = tempfile::tempdir().unwrap();
    let other_shape = tempfile::tempdir().unwrap();
    let usable = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    std::fs::write(
        failed.path().join(COMPILER_RECORD),
        compiler_record(1, &[("1", false)]),
    )
    .unwrap();
    std::fs::write(garbled.path().join(COMPILER_RECORD), b"{ not json").unwrap();
    std::fs::write(
        other_shape.path().join(COMPILER_RECORD),
        b"{\"outputs\": 3}",
    )
    .unwrap();
    let usable_record = compiler_record(2, &[("9", true)]);
    std::fs::write(usable.path().join(COMPILER_RECORD), &usable_record).unwrap();

    let all_unusable = [
        donor(failed.path()),
        donor(garbled.path()),
        donor(other_shape.path()),
    ];
    assert!(!seed_compiler_record(
        to.path(),
        Path::new(""),
        &all_unusable
    ));
    assert_eq!(std::fs::read_dir(to.path()).unwrap().count(), 0);

    let donors = [
        donor(failed.path()),
        donor(garbled.path()),
        donor(other_shape.path()),
        donor(usable.path()),
    ];
    assert!(seed_compiler_record(to.path(), Path::new(""), &donors));
    assert_eq!(
        read_record(&to.path().join(COMPILER_RECORD)),
        serde_json::from_slice::<serde_json::Value>(&usable_record).unwrap()
    );
}

#[test]
fn a_compiler_record_cargo_already_wrote_is_kept() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    std::fs::write(
        from.path().join(COMPILER_RECORD),
        compiler_record(1, &[("1", true)]),
    )
    .unwrap();
    std::fs::write(to.path().join(COMPILER_RECORD), b"own").unwrap();

    assert!(!seed_compiler_record(
        to.path(),
        Path::new(""),
        &[donor(from.path())]
    ));

    assert_eq!(
        std::fs::read(to.path().join(COMPILER_RECORD)).unwrap(),
        b"own"
    );
}

#[test]
fn a_lane_takes_the_compiler_record_of_the_same_lane() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(from.path().join("check")).unwrap();
    std::fs::write(
        from.path().join(COMPILER_RECORD),
        compiler_record(1, &[("1", true)]),
    )
    .unwrap();
    let check_record = compiler_record(1, &[("2", true)]);
    std::fs::write(
        from.path().join("check").join(COMPILER_RECORD),
        &check_record,
    )
    .unwrap();
    let donors = [donor(from.path())];

    // Cargo tags a target directory only when it creates it, so a lane that
    // is not there yet is left for Cargo to create.
    assert!(!seed_compiler_record(
        to.path(),
        Path::new("check"),
        &donors
    ));
    assert!(!to.path().join("check").exists());

    std::fs::create_dir_all(to.path().join("check")).unwrap();
    assert!(seed_compiler_record(to.path(), Path::new("check"), &donors));
    assert_eq!(
        read_record(&to.path().join("check").join(COMPILER_RECORD)),
        serde_json::from_slice::<serde_json::Value>(&check_record).unwrap()
    );
    assert!(
        !to.path().join(COMPILER_RECORD).exists(),
        "a lane's build should leave the build's own record alone"
    );
}

fn msvc_policy(set: bool) -> DatePolicy {
    DatePolicy::new(
        crate::ar::ArDeterminism::Auto,
        if set {
            ZeroArDate::Set
        } else {
            ZeroArDate::Unset
        },
    )
}

#[test]
fn the_expected_dates_follow_the_receiving_policy() {
    use crate::ar::DateState::{Kept, Rewritten};
    let debug = Path::new("x86_64-pc-windows-msvc/debug");
    let release = Path::new("x86_64-pc-windows-msvc/release");
    assert_eq!(
        msvc_policy(false).expectation(debug),
        DateExpectation::State(Rewritten)
    );
    assert_eq!(
        msvc_policy(false).expectation(release),
        DateExpectation::State(Kept)
    );
    assert_eq!(
        msvc_policy(true).expectation(debug),
        DateExpectation::State(Kept)
    );
    assert_eq!(
        DatePolicy::new(crate::ar::ArDeterminism::Always, ZeroArDate::Unset).expectation(release),
        DateExpectation::State(Rewritten)
    );
    assert_eq!(
        msvc_policy(false).expectation(Path::new("x86_64-pc-windows-msvc/custom")),
        DateExpectation::Unknown
    );
    assert_eq!(
        msvc_policy(false).expectation(Path::new("x86_64-unknown-linux-gnu/debug")),
        DateExpectation::NotApplicable
    );
}

#[test]
fn a_unit_with_archives_is_copied_only_when_its_record_agrees() {
    use crate::ar::DateState::{Kept, Rewritten};
    let root = tempfile::tempdir().unwrap();
    let out = root.path().join("out");
    std::fs::create_dir(&out).unwrap();
    assert!(
        DateExpectation::Unknown.accepts(&out),
        "no archives to disagree"
    );
    std::fs::write(
        out.join("a.lib"),
        crate::ar::tests::archive(&[("1700000000", b"x")]),
    )
    .unwrap();
    assert!(DateExpectation::NotApplicable.accepts(&out));
    assert!(!DateExpectation::Unknown.accepts(&out));
    assert!(
        !DateExpectation::State(Rewritten).accepts(&out),
        "no record"
    );
    let names = crate::ar::rewrite_out_dir(&out).unwrap();
    crate::ar::write_record(&out, Rewritten, &names).unwrap();
    assert!(DateExpectation::State(Rewritten).accepts(&out));
    assert!(!DateExpectation::State(Kept).accepts(&out));
}

#[test]
fn zero_ar_date_counts_from_the_environment_config_and_arguments() {
    let workspace = tempfile::tempdir().unwrap();
    let detect = |arguments: &[&str]| {
        let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
        DatePolicy::detect("auto", workspace.path(), &arguments).zero_ar_date
    };
    // The process environment is shared with other tests, so only the
    // configuration sources are exercised here.
    if std::env::var_os(crate::ar::ZERO_AR_DATE).is_some() {
        return;
    }
    assert_ne!(detect(&["build"]), ZeroArDate::Set);
    // A mention is not known to be a setting.
    let uncertain = ZeroArDate::Uncertain;
    assert_eq!(
        detect(&["build", "--config", "env.ZERO_AR_DATE=\"1\""]),
        uncertain
    );
    assert_eq!(
        detect(&["build", "--config=env.ZERO_AR_DATE=\"1\""]),
        uncertain
    );
    let extra = workspace.path().join("extra.toml");
    std::fs::write(&extra, "[env]\nZERO_AR_DATE = \"1\"\n").unwrap();
    assert_eq!(
        detect(&["build", "--config", extra.to_str().unwrap()]),
        uncertain
    );
    std::fs::write(&extra, "include = [\"more.toml\"]\n").unwrap();
    assert_eq!(
        detect(&["build", "--config", extra.to_str().unwrap()]),
        uncertain
    );
    std::fs::create_dir(workspace.path().join(".cargo")).unwrap();
    std::fs::write(
        workspace.path().join(".cargo/config.toml"),
        "[env]\nZERO_AR_DATE = \"1\"\n",
    )
    .unwrap();
    assert_eq!(detect(&["build"]), uncertain);
}

#[test]
fn zero_ar_date_matching_is_case_insensitive_on_windows() {
    assert!(config_mentions_zero_ar_date("zero_ar_date = \"1\"", true));
    assert!(config_mentions_zero_ar_date("Zero_Ar_Date = \"1\"", true));
    assert!(!config_mentions_zero_ar_date("zero_ar_date = \"1\"", false));
    assert!(config_mentions_zero_ar_date("ZERO_AR_DATE = \"1\"", false));

    let workspace = tempfile::tempdir().unwrap();
    let detect_with = |arguments: &[&str], case_insensitive: bool| {
        let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
        DatePolicy::detect_with("auto", workspace.path(), &arguments, case_insensitive).zero_ar_date
    };
    if std::env::var_os(crate::ar::ZERO_AR_DATE).is_some() {
        return;
    }

    let baseline_unset = detect_with(&["build"], false) == ZeroArDate::Unset;

    assert_eq!(
        detect_with(&["build", "--config", "env.zero_ar_date=\"1\""], true),
        ZeroArDate::Uncertain
    );
    if baseline_unset {
        assert_eq!(
            detect_with(&["build", "--config", "env.zero_ar_date=\"1\""], false),
            ZeroArDate::Unset
        );
    }

    std::fs::create_dir(workspace.path().join(".cargo")).unwrap();
    std::fs::write(
        workspace.path().join(".cargo/config.toml"),
        "[env]\nzero_ar_date = \"1\"\n",
    )
    .unwrap();
    assert_eq!(detect_with(&["build"], true), ZeroArDate::Uncertain);
    if baseline_unset {
        assert_eq!(detect_with(&["build"], false), ZeroArDate::Unset);
    }
}

#[test]
fn an_uncertain_policy_copies_no_run_with_archives() {
    let policy = DatePolicy::new(crate::ar::ArDeterminism::Auto, ZeroArDate::Uncertain);
    assert_eq!(
        policy.expectation(Path::new("x86_64-pc-windows-msvc/debug")),
        DateExpectation::Unknown
    );
}

#[test]
fn seeding_copies_a_run_with_archives_only_under_a_matching_record() {
    let from = tempfile::tempdir().unwrap();
    let profile = PathBuf::from("x86_64-pc-windows-msvc/debug");
    let donor_profile = from.path().join(&profile);
    // A compiled unit's `out` holds an `.rlib`, which is an archive too, and
    // is not a build-script run.
    let compiled = unit(&donor_profile, "serde", "aaaaaaaaaaaaaaaa");
    std::fs::write(
        compiled.join("out/libx.rlib.a"),
        crate::ar::tests::archive(&[("1700000000", b"x")]),
    )
    .unwrap();
    let run = unit(&donor_profile, "serde", "bbbbbbbbbbbbbbbb");
    std::fs::create_dir_all(run.join("run")).unwrap();
    std::fs::write(
        run.join("out/foo.lib"),
        crate::ar::tests::archive(&[("1700000000", b"x")]),
    )
    .unwrap();
    let seed_into = |to: &Path| {
        super::seed(
            to,
            Path::new(""),
            std::slice::from_ref(&profile),
            &registry(),
            &[donor(from.path())],
            DatePolicy::new(crate::ar::ArDeterminism::Auto, ZeroArDate::Unset),
        )
    };
    let copied = |to: &Path, hash: &str| {
        to.join(&profile)
            .join("build/serde")
            .join(hash)
            .join("fingerprint")
            .is_dir()
    };

    // The run has no record, so only the compiled unit comes across.
    let first = tempfile::tempdir().unwrap();
    assert_eq!(seed_into(first.path()).units, 1);
    assert!(copied(first.path(), "aaaaaaaaaaaaaaaa"));
    assert!(!copied(first.path(), "bbbbbbbbbbbbbbbb"));

    // Rewritten dates under a policy that rewrites are copied.
    let names = crate::ar::rewrite_out_dir(&run.join("out")).unwrap();
    crate::ar::write_record(&run.join("out"), crate::ar::DateState::Rewritten, &names).unwrap();
    let second = tempfile::tempdir().unwrap();
    assert_eq!(seed_into(second.path()).units, 2);
    assert!(copied(second.path(), "bbbbbbbbbbbbbbbb"));
}

#[cfg(windows)]
#[test]
fn an_earlier_short_name_of_a_donor_in_stdout_is_found() {
    let from = tempfile::tempdir().unwrap();
    let checkout = from.path().join("donor-checkout-one");
    std::fs::create_dir(&checkout).unwrap();
    let Some(short) = crate::util::short_spelling(&checkout) else {
        eprintln!("skipped: this volume has no 8.3 names");
        return;
    };
    let unit = from.path().join("unit");
    std::fs::create_dir_all(unit.join("run")).unwrap();
    std::fs::write(
        unit.join("run/stdout"),
        format!("cargo:include={}\\target\\include\n", short.display()),
    )
    .unwrap();
    let donor = Donor {
        workspace_root: checkout.clone(),
        ..donor(&from.path().join("managed"))
    };

    assert!(foreign_path_in_output(&unit, &donor).is_some());
    std::fs::remove_dir(&checkout).unwrap();
    assert!(foreign_path_in_output(&unit, &donor).is_some());

    // Another directory takes the name, so the checkout gets a new one.
    std::fs::create_dir(from.path().join("donor-checkout-two")).unwrap();
    std::fs::create_dir(&checkout).unwrap();
    assert_ne!(crate::util::short_spelling(&checkout), Some(short));
    assert!(foreign_path_in_output(&unit, &donor).is_some());
}

#[test]
fn a_short_name_start_needs_the_number_that_follows() {
    let start = Spelling {
        text: r"C:\work\CH".to_owned(),
        numbered: true,
    };
    let names = |text: &str| names_spelling(text.as_bytes(), &start);
    assert!(names(r"cargo:root=C:\work\CHECKO~2\target"));
    assert!(names(r"C:\work\CHANGES C:\work\CH1A2B~1"));
    assert!(!names(r"C:\work\CHANGES\PROGRA~1"));
    // Nothing is known of a name that starts outside ASCII, and a neighbour
    // with a long name is still not it.
    let unknown = Spelling {
        text: r"C:\work\".to_owned(),
        numbered: true,
    };
    assert!(!names_spelling(br"C:\work\tools\bin", &unknown));
    assert!(names_spelling(br"C:\work\_CHECK~1\bin", &unknown));
}

#[test]
fn a_numbered_short_name_split_across_chunks_is_found() {
    let directory = tempfile::tempdir().unwrap();
    let start = Spelling {
        text: r"C:\work\CH".to_owned(),
        numbered: true,
    };
    let path = br"C:\work\CHECKO~2\target";
    for before in 1..path.len() {
        let mut content = vec![b'x'; SCAN_CHUNK - before];
        content.extend_from_slice(path);
        std::fs::write(directory.path().join("file"), content).unwrap();
        assert!(
            donor_path_in_files(directory.path(), std::slice::from_ref(&start)).is_some(),
            "{before} bytes before the boundary"
        );
    }
}
