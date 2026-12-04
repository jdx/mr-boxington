use super::*;
use std::cell::RefCell;

const STABLE: &str = "rustc 1.100.1 (20ddd0171 2026-11-25)";
const BETA: &str = "rustc 1.101.0-beta.3 (0a1b2c3d4 2026-11-20)";
const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;
const START: u64 = 1_800_000_000;

/// A machine's toolchains: files that exist, and what each answers.
struct Machine {
    directory: tempfile::TempDir,
    /// `directory` by its resolved path. A temporary directory can lie
    /// behind a link, as under `/var` on macOS, and a compiler found
    /// through one is also asked where the link leads.
    home: PathBuf,
    answers: RefCell<BTreeMap<PathBuf, String>>,
    asked: RefCell<Vec<PathBuf>>,
}

impl Machine {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let home = crate::target_plain::without_verbatim_prefix(
            std::fs::canonicalize(directory.path()).unwrap(),
        );
        Self {
            directory,
            home,
            answers: RefCell::default(),
            asked: RefCell::default(),
        }
    }

    fn root(&self) -> PathBuf {
        self.home.join("targets")
    }

    /// A toolchain in the machine's rustup home, as `rustup toolchain
    /// install` leaves one.
    fn install(&self, toolchain: &str, version: &str) -> PathBuf {
        self.install_in("rustup/toolchains", toolchain, version)
    }

    fn install_in(&self, toolchains: &str, toolchain: &str, version: &str) -> PathBuf {
        let compiler = self.home.join(toolchains).join(toolchain).join("bin/rustc");
        std::fs::create_dir_all(compiler.parent().unwrap()).unwrap();
        std::fs::write(&compiler, b"").unwrap();
        self.answers
            .borrow_mut()
            .insert(compiler.clone(), version.to_string());
        compiler
    }

    /// `rustup toolchain uninstall`: the toolchain's directory goes.
    fn uninstall(&self, compiler: &Path) {
        std::fs::remove_dir_all(compiler.parent().unwrap().parent().unwrap()).unwrap();
        self.answers.borrow_mut().remove(compiler);
    }

    /// A collection at `now` whose environment leads to `found`.
    fn refresh(&self, found: &[&PathBuf], now: u64) -> Compilers {
        self.collect(found, now, true)
    }

    /// The preview of that collection.
    fn preview(&self, found: &[&PathBuf], now: u64) -> Compilers {
        self.collect(found, now, false)
    }

    fn collect(&self, found: &[&PathBuf], now: u64, record: bool) -> Compilers {
        self.asked.borrow_mut().clear();
        refresh_with(
            &self.root(),
            found.iter().map(|path| (*path).clone()),
            |path| {
                self.asked.borrow_mut().push(path.to_path_buf());
                self.answers.borrow().get(path).cloned()
            },
            now,
            record,
        )
    }

    fn record(&self) -> Vec<u8> {
        std::fs::read(state_path(&self.root())).unwrap()
    }
}

#[test]
fn a_compiler_is_gone_a_day_after_it_was_first_found_missing() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let beta = machine.install("beta", BETA);
    assert!(!machine.refresh(&[&stable, &beta], START).any_gone());

    // `rustup toolchain uninstall beta`.
    machine.uninstall(&beta);
    let gone = machine.refresh(&[&stable], START + HOUR);
    assert!(
        !gone.any_gone(),
        "a toolchain being reinstalled is missing for a moment"
    );
    assert!(
        !machine
            .refresh(&[&stable], START + HOUR + DAY - 1)
            .any_gone()
    );

    let gone = machine.refresh(&[&stable], START + HOUR + DAY);
    assert!(gone.is_gone(BETA));
    assert!(
        gone.is_gone("1.101.0-beta.3 (0a1b2c3d4 2026-11-20)"),
        "incremental state names its compiler without the prefix"
    );
    assert!(!gone.is_gone(STABLE));
}

/// What a build used after the compiler was first found missing was used by
/// that version somewhere this machine cannot see, such as a container.
#[test]
fn what_was_used_after_its_compiler_went_missing_is_not_outlived() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let beta = machine.install("beta", BETA);
    machine.refresh(&[&stable, &beta], START);
    machine.uninstall(&beta);
    let missing = START + HOUR;
    machine.refresh(&[&stable], missing);
    let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);

    let gone = machine.refresh(&[&stable], missing + DAY);
    assert!(gone.outlived(BETA, at(missing), Duration::ZERO));
    assert!(!gone.outlived(BETA, at(missing + 1), Duration::ZERO));
    assert!(!gone.outlived(STABLE, at(START), Duration::ZERO));
    assert!(
        !gone.outlived(BETA, at(START), Duration::from_secs(DAY)),
        "a use that may trail waits as much longer"
    );

    let later = machine.refresh(&[&stable], missing + 2 * DAY);
    assert!(later.outlived(BETA, at(START), Duration::from_secs(DAY)));
    assert!(
        !later.outlived(BETA, at(missing + DAY), Duration::from_secs(DAY)),
        "later collections count from when it was first found missing"
    );
}

#[test]
fn a_compiler_never_seen_is_never_gone() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    machine.refresh(&[&stable], START);

    // Units built by a compiler in a container, or before this record began.
    let gone = machine.refresh(&[&stable], START + 400 * DAY);

    assert!(!gone.is_gone(BETA));
    assert!(!gone.any_gone());
}

#[test]
fn a_compiler_that_comes_back_starts_over() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let beta = machine.install("beta", BETA);
    machine.refresh(&[&stable, &beta], START);
    machine.uninstall(&beta);
    machine.refresh(&[&stable], START + HOUR);

    // Installed again, somewhere else, twenty hours later.
    let again = machine.install("beta-again", BETA);
    assert!(
        !machine
            .refresh(&[&stable, &again], START + 20 * HOUR)
            .any_gone()
    );
    assert!(
        !machine
            .refresh(&[&stable, &again], START + 3 * DAY)
            .any_gone()
    );

    // Missing again: the day is counted from now, not from the first time.
    machine.uninstall(&again);
    assert!(
        !machine
            .refresh(&[&stable], START + 3 * DAY + HOUR)
            .any_gone()
    );
    assert!(
        machine
            .refresh(&[&stable], START + 4 * DAY + HOUR)
            .is_gone(BETA)
    );
}

#[test]
fn an_update_in_place_makes_the_old_version_gone() {
    let machine = Machine::new();
    let stable = machine.install("stable", "rustc 1.100.0 (aaaaaaaaa 2026-10-14)");
    machine.refresh(&[&stable], START);

    // `rustup update` replaces the toolchain where it stands.
    machine.install("stable", STABLE);
    machine.refresh(&[&stable], START + HOUR);
    let gone = machine.refresh(&[&stable], START + HOUR + DAY);

    assert!(gone.is_gone("rustc 1.100.0 (aaaaaaaaa 2026-10-14)"));
    assert!(!gone.is_gone(STABLE));
}

#[test]
fn a_compiler_found_once_is_asked_again_whatever_the_environment() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let beta = machine.install("beta", BETA);
    machine.refresh(&[&stable, &beta], START);

    // Collections from a shell whose `PATH` and `RUSTUP_HOME` lead only to
    // stable, for a week.
    for day in 1..=7 {
        let gone = machine.refresh(&[&stable], START + day * DAY);
        assert!(!gone.any_gone());
        assert!(machine.asked.borrow().contains(&beta));
    }
}

#[test]
fn nothing_changes_when_no_compiler_answers() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let beta = machine.install("beta", BETA);
    machine.refresh(&[&stable, &beta], START);

    // The home directory is not mounted, or every compiler fails to start.
    machine.answers.borrow_mut().clear();
    let before = machine.record();
    for day in 1..=3 {
        assert!(!machine.refresh(&[], START + day * DAY).any_gone());
    }
    assert_eq!(machine.record(), before);

    // And directories that vanish with it are still not compilers that left.
    std::fs::remove_dir_all(machine.directory.path().join("rustup")).unwrap();
    assert!(!machine.refresh(&[], START + 5 * DAY).any_gone());
    assert_eq!(machine.record(), before);
}

/// The record says when a compiler was first found missing. That it is
/// still missing a day later is for the collection of that day to see.
#[test]
fn a_day_old_record_is_no_verdict_for_a_collection_that_learns_nothing() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let beta = machine.install("beta", BETA);
    machine.refresh(&[&stable, &beta], START);
    machine.uninstall(&beta);
    assert!(!machine.refresh(&[&stable], START + HOUR).any_gone());

    // Two days on, no compiler starts.
    let answers = machine.answers.take();
    assert!(!machine.refresh(&[&stable], START + 2 * DAY).any_gone());
    assert!(!machine.preview(&[&stable], START + 2 * DAY).any_gone());

    // Once one does, the collection sees for itself that beta is not back.
    machine.answers.replace(answers);
    assert!(
        machine
            .refresh(&[&stable], START + 2 * DAY + HOUR)
            .is_gone(BETA)
    );
}

#[test]
fn a_compiler_on_a_volume_that_is_not_mounted_is_not_gone() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let beta = machine.install_in("volume/toolchains", "beta", BETA);
    machine.refresh(&[&stable, &beta], START);

    // The volume goes for three days. Every collection runs from a shell
    // that leads to stable alone.
    let volume = machine.directory.path().join("volume");
    let unmounted = machine.directory.path().join("unmounted");
    std::fs::rename(&volume, &unmounted).unwrap();
    let answer = machine.answers.borrow_mut().remove(&beta).unwrap();
    for day in 1..=3 {
        assert!(!machine.refresh(&[&stable], START + day * DAY).any_gone());
    }

    // It is mounted again, and that shell still does not lead to it.
    std::fs::rename(&unmounted, &volume).unwrap();
    machine.answers.borrow_mut().insert(beta.clone(), answer);
    for day in 4..=6 {
        assert!(!machine.refresh(&[&stable], START + day * DAY).any_gone());
        assert!(machine.asked.borrow().contains(&beta));
    }
}

#[test]
fn the_only_toolchain_of_a_directory_is_not_judged_once_removed() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let custom = machine.install_in("builds", "stage1", BETA);
    machine.refresh(&[&stable, &custom], START);

    // Nothing beside it answers, so nothing tells a removed toolchain from
    // a directory that is not there to be looked in.
    machine.uninstall(&custom);
    for day in 1..=3 {
        assert!(!machine.refresh(&[&stable], START + day * DAY).any_gone());
    }
}

#[test]
fn a_compiler_that_is_there_and_does_not_answer_is_not_gone() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let beta = machine.install("beta", BETA);
    machine.refresh(&[&stable, &beta], START);

    // An update in progress, or a library it needs is missing.
    machine.answers.borrow_mut().remove(&beta);
    for day in 1..=3 {
        assert!(!machine.refresh(&[&stable], START + day * DAY).any_gone());
    }

    // Removing only the program leaves a toolchain nobody can vouch for.
    std::fs::remove_file(&beta).unwrap();
    assert!(!machine.refresh(&[&stable], START + 5 * DAY).any_gone());
}

/// `/opt/rust/current` is switched from one installed compiler to another,
/// as Debian's alternatives and Homebrew's links are. The version it led to
/// is still installed, so what it built is kept; once that is uninstalled
/// too, it is gone a day later.
#[cfg(unix)]
#[test]
fn a_version_a_switched_link_led_to_is_not_gone_while_it_is_installed() {
    let machine = Machine::new();
    // The machine's own directory may be reached through a link.
    let top = std::fs::canonicalize(machine.directory.path()).unwrap();
    let install = |toolchain: &str, version: &str| {
        let compiler = top.join("opt/rust").join(toolchain).join("bin/rustc");
        std::fs::create_dir_all(compiler.parent().unwrap()).unwrap();
        std::fs::write(&compiler, b"").unwrap();
        machine
            .answers
            .borrow_mut()
            .insert(compiler.clone(), version.to_string());
        compiler
    };
    let old = install("1.100.1", STABLE);
    let new = install("1.101.0", BETA);
    let link = top.join("opt/rust/current");
    let current = link.join("bin/rustc");
    let switch = |to: &Path, version: &str| {
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(to.parent().unwrap().parent().unwrap(), &link).unwrap();
        machine
            .answers
            .borrow_mut()
            .insert(current.clone(), version.to_string());
    };

    // Only the link is on `PATH`.
    switch(&old, STABLE);
    machine.refresh(&[&current], START);
    switch(&new, BETA);
    for day in 1..=3 {
        let compilers = machine.refresh(&[&current], START + day * DAY);
        assert!(!compilers.any_gone(), "day {day}");
    }
    assert!(machine.asked.borrow().contains(&old));

    std::fs::remove_dir_all(old.parent().unwrap().parent().unwrap()).unwrap();
    machine.answers.borrow_mut().remove(&old);
    assert!(!machine.refresh(&[&current], START + 4 * DAY).any_gone());
    let compilers = machine.refresh(&[&current], START + 5 * DAY);
    assert!(compilers.is_gone(STABLE));
    assert!(!compilers.is_gone(BETA));
}

#[cfg(unix)]
#[test]
fn a_linked_toolchain_whose_destination_is_missing_is_not_gone() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    // `rustup toolchain link stage1 /work/rust/build/host/stage1`.
    let built = machine.install_in("work", "stage1", BETA);
    let link = machine.directory.path().join("rustup/toolchains/stage1");
    std::os::unix::fs::symlink(built.parent().unwrap().parent().unwrap(), &link).unwrap();
    let linked = link.join("bin/rustc");
    machine
        .answers
        .borrow_mut()
        .insert(linked.clone(), BETA.to_string());
    machine.refresh(&[&stable, &linked], START);

    // The disk the build is on is away.
    std::fs::rename(
        machine.directory.path().join("work"),
        machine.directory.path().join("away"),
    )
    .unwrap();
    machine.answers.borrow_mut().remove(&linked);
    machine.answers.borrow_mut().remove(&built);
    for day in 1..=3 {
        assert!(!machine.refresh(&[&stable], START + day * DAY).any_gone());
    }

    // `rustup toolchain uninstall stage1` removes the link, and the build
    // itself is still nowhere to be asked.
    std::fs::remove_file(&link).unwrap();
    assert!(!machine.refresh(&[&stable], START + 5 * DAY).any_gone());
}

#[test]
fn a_version_found_at_two_paths_is_gone_once_it_left_both() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let beta = machine.install("beta", BETA);
    let dated = machine.install("beta-2026-11-20", BETA);
    machine.refresh(&[&stable, &beta, &dated], START);

    machine.uninstall(&beta);
    for day in 1..=3 {
        assert!(!machine.refresh(&[&stable], START + day * DAY).any_gone());
    }

    machine.uninstall(&dated);
    assert!(!machine.refresh(&[&stable], START + 4 * DAY).any_gone());
    assert!(machine.refresh(&[&stable], START + 5 * DAY).is_gone(BETA));
}

#[test]
fn a_preview_judges_as_a_collection_would_and_records_nothing() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let beta = machine.install("beta", BETA);
    assert!(!machine.preview(&[&stable, &beta], START).any_gone());
    assert!(!state_path(&machine.root()).exists());

    machine.refresh(&[&stable, &beta], START);
    machine.uninstall(&beta);
    machine.refresh(&[&stable], START + HOUR);
    let before = machine.record();

    assert!(machine.preview(&[&stable], START + 2 * DAY).is_gone(BETA));
    assert_eq!(machine.record(), before);
}

#[test]
fn a_compiler_that_left_is_forgotten_in_the_end() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    let beta = machine.install("beta", BETA);
    machine.refresh(&[&stable, &beta], START);
    machine.uninstall(&beta);
    machine.refresh(&[&stable], START + HOUR);

    assert!(machine.refresh(&[&stable], START + 89 * DAY).is_gone(BETA));
    // Ninety days after it was last found, it is judged one last time.
    assert!(machine.refresh(&[&stable], START + 90 * DAY).is_gone(BETA));
    assert_eq!(machine.asked.borrow().as_slice(), [beta, stable.clone()]);
    let state = read(&machine.root());
    assert_eq!(state.versions.keys().collect::<Vec<_>>(), [STABLE]);

    let later = machine.refresh(&[&stable], START + 91 * DAY);
    assert!(!later.any_gone());
    assert_eq!(machine.asked.borrow().as_slice(), [stable]);
}

#[test]
fn a_record_that_cannot_be_read_names_no_compiler() {
    let machine = Machine::new();
    let stable = machine.install("stable", STABLE);
    std::fs::create_dir_all(state_path(&machine.root()).parent().unwrap()).unwrap();
    std::fs::write(
        state_path(&machine.root()),
        b"{\"version\":9,\"versions\":{",
    )
    .unwrap();
    assert!(!machine.preview(&[&stable], START).any_gone());

    // A record another version of mbx wrote says nothing to this one, the
    // one an earlier build of this cleanup wrote included.
    for version in [1, 9] {
        std::fs::write(
            state_path(&machine.root()),
            format!(
                r#"{{"version":{version},"paths":{{}},"versions":{{"{BETA}":{{"seen_secs":1,"missing_since":2}}}}}}"#
            ),
        )
        .unwrap();
        assert!(!machine.preview(&[&stable], START).any_gone());
    }
}

#[test]
fn only_a_compiler_answers_for_its_version() {
    // What a rustup proxy or a wrapper script would print is not asked for:
    // `installed` keeps only a toolchain's own compiler.
    let directory = tempfile::tempdir().unwrap();
    let shim = directory.path().join("rustc");
    std::fs::write(
        &shim,
        b"#!/bin/sh\necho 'rustc 9.9.9 (ffffffff 2030-01-01)'\n",
    )
    .unwrap();
    assert!(crate::rustc::compiler_driver_library(&shim).is_none());
}
