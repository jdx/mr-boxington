//! End-to-end coverage for cargo-nextest's per-test scheduler integration.

#[cfg(unix)]
mod support;

#[cfg(unix)]
mod unix {
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    use std::fs::{self, File};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::support;

    fn project(root: &Path, name: &str, library: &str) {
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname = '{name}'\nversion = '0.0.0'\nedition = '2021'\n\n[workspace]\n"
            ),
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), library).unwrap();
    }

    fn mbx(root: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mbx"));
        command.env_clear();
        for name in [
            "PATH",
            "HOME",
            "RUSTUP_HOME",
            "CARGO_HOME",
            "RUSTUP_TOOLCHAIN",
            "SystemRoot",
            "TEMP",
            "TMP",
            "TMPDIR",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        support::isolate_host(&mut command);
        command
            .current_dir(root)
            .env("CARGO_HOME", root.join("cargo-home"))
            .env("MBX_CACHE_DIR", root.join("cache"))
            .env("MBX_LINKER", "system")
            .env("CI", "1")
            .env("MBX_SUMMARY", "off");
        command
    }

    fn nextest(root: &Path, cache: &Path) -> Command {
        let mut command = mbx(root);
        command
            .env("MBX_CACHE_DIR", cache)
            .env("MBX_SCHEDULER", "1")
            .env("MBX_SCHEDULER_TESTS", "1")
            .env("MBX_SCHEDULER_CPUS", "2")
            .env("MBX_SCHEDULER_MEMORY", "none")
            .arg("nextest");
        command
    }

    fn nextest_available() -> bool {
        match Command::new("cargo")
            .args(["nextest", "--version"])
            .output()
        {
            Ok(output) if output.status.success() => true,
            Ok(output) => {
                eprintln!(
                    "skipping native nextest scheduling test: `cargo nextest --version` failed: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                false
            }
            Err(error) => {
                eprintln!(
                    "skipping native nextest scheduling test: `cargo nextest --version` is not runnable: {error}"
                );
                false
            }
        }
    }

    fn prepare_nextest(root: &Path, cache: &Path) {
        let output = nextest(root, cache)
            .env("MBX_SCHEDULER_TESTS", "0")
            .args(["run", "--offline", "--no-run"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "fixture prebuild failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn output_text(output: &std::process::Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    fn wait_for(path: &Path, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if path.exists() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("{} was not created within {timeout:?}", path.display());
    }

    fn wait_child(child: &mut Child, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child did not exit within {timeout:?}");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    struct LoggedChild {
        child: Child,
        stdout: PathBuf,
        stderr: PathBuf,
    }

    impl LoggedChild {
        fn spawn(command: &mut Command, root: &Path, name: &str) -> Self {
            let stdout = root.join(format!("{name}.stdout"));
            let stderr = root.join(format!("{name}.stderr"));
            command
                .stdout(Stdio::from(File::create(&stdout).unwrap()))
                .stderr(Stdio::from(File::create(&stderr).unwrap()));
            let child = command.spawn().unwrap();
            Self {
                child,
                stdout,
                stderr,
            }
        }

        fn wait(mut self, timeout: Duration) -> (ExitStatus, String) {
            let status = wait_child(&mut self.child, timeout);
            let stdout = fs::read_to_string(self.stdout).unwrap_or_default();
            let stderr = fs::read_to_string(self.stderr).unwrap_or_default();
            (status, format!("{stdout}{stderr}"))
        }
    }

    struct Reservation {
        child: Option<Child>,
        release: PathBuf,
    }

    impl Reservation {
        fn start(root: &Path, cache: &Path, cpus: u64, name: &str) -> Self {
            let ready = root.join(format!("{name}.ready"));
            let release = root.join(format!("{name}.release"));
            let cpus = cpus.to_string();
            let mut command = mbx(root);
            command
                .env("MBX_CACHE_DIR", cache)
                .env("MBX_SCHEDULER", "1")
                .env("MBX_SCHEDULER_CPUS", &cpus)
                .env("MBX_SCHEDULER_MEMORY", "none")
                .args([
                    "reserve",
                    "--cpus",
                    &cpus,
                    "--",
                    "sh",
                    "-c",
                    "touch \"$RESERVATION_READY\"; while [ ! -e \"$RESERVATION_RELEASE\" ]; do sleep 0.02; done",
                ])
                .env("RESERVATION_READY", &ready)
                .env("RESERVATION_RELEASE", &release)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let child = command.spawn().unwrap();
            wait_for(&ready, Duration::from_secs(5));
            Self {
                child: Some(child),
                release,
            }
        }

        fn release(&mut self) {
            fs::write(&self.release, "release").unwrap();
            let status = wait_child(self.child.as_mut().unwrap(), Duration::from_secs(5));
            assert!(status.success(), "reserve exited with {status}");
            self.child = None;
        }
    }

    impl Drop for Reservation {
        fn drop(&mut self) {
            if self.child.is_some() {
                let _ = fs::write(&self.release, "release");
                let mut child = self.child.take().unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    if child.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn lease_dir(cache: &Path) -> PathBuf {
        cache.join("scheduler/leases")
    }

    fn lease_files(directory: &Path) -> Vec<PathBuf> {
        fs::read_dir(directory)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_file())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn all_leases_are_lockable(cache: &Path) -> bool {
        locked_lease_files(cache).is_empty()
    }

    fn locked_lease_files(cache: &Path) -> Vec<PathBuf> {
        locked_files_in(&lease_dir(cache))
    }

    fn locked_files_in(directory: &Path) -> Vec<PathBuf> {
        lease_files(directory)
            .into_iter()
            .filter(|path| {
                let Ok(file) = File::open(path) else {
                    return true;
                };
                // SAFETY: flock only borrows the live descriptor; it is unlocked
                // before the file is dropped.
                let locked =
                    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if locked != 0 {
                    return true;
                }
                // SAFETY: this releases the lock acquired above.
                (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) }) != 0
            })
            .collect()
    }

    fn assert_no_live_leases(cache: &Path, stage: &str) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if all_leases_are_lockable(cache) {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let live = locked_lease_files(cache);
        panic!("scheduler leases are still locked {stage}: {live:?}");
    }

    fn timestamp() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    #[test]
    fn independent_nextest_invocations_share_capacity_and_allow_overlap() {
        if !nextest_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let cache = temp.path().join("shared-cache");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let source = r#"
#[allow(dead_code)]
fn event(kind: &str) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::path::PathBuf::from(std::env::var_os("MBX_SCHEDULE_LOG").unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let name = format!("{}-{}-{kind}", env!("CARGO_PKG_NAME"), std::env::var("NEXTEST_TEST_NAME").unwrap());
    std::fs::write(dir.join(name), now.to_string()).unwrap();
}
#[allow(dead_code)]
fn work() { event("start"); std::thread::sleep(std::time::Duration::from_millis(650)); event("end"); }
#[test] fn one() { work(); }
#[test] fn two() { work(); }
#[test] fn three() { work(); }
#[test] fn four() { work(); }
"#;
        project(&first, "schedule-first", source);
        project(&second, "schedule-second", source);
        prepare_nextest(&first, &cache);
        prepare_nextest(&second, &cache);

        let log = temp.path().join("events.log");
        let mut a = nextest(&first, &cache);
        a.env("MBX_SCHEDULE_LOG", &log)
            .args(["run", "--offline", "--test-threads", "4"]);
        let mut b = nextest(&second, &cache);
        b.env("MBX_SCHEDULE_LOG", &log)
            .args(["run", "--offline", "--test-threads", "4"]);
        let a = a.spawn().unwrap();
        let b = b.spawn().unwrap();
        let a_output = a.wait_with_output().unwrap();
        let b_output = b.wait_with_output().unwrap();
        assert!(a_output.status.success(), "{}", output_text(&a_output));
        assert!(b_output.status.success(), "{}", output_text(&b_output));
        let overlap = max_overlap(&log);
        assert!(
            overlap > 1 && overlap <= 2,
            "scheduled overlap must exceed one without exceeding capacity: {overlap}"
        );

        fs::remove_dir_all(&log).unwrap();
        let mut a = nextest(&first, &cache);
        a.env("MBX_SCHEDULER_TESTS", "0")
            .env("MBX_SCHEDULE_LOG", &log)
            .args(["run", "--offline", "--test-threads", "4"]);
        let mut b = nextest(&second, &cache);
        b.env("MBX_SCHEDULER_TESTS", "0")
            .env("MBX_SCHEDULE_LOG", &log)
            .args(["run", "--offline", "--test-threads", "4"]);
        let a = a.spawn().unwrap();
        let b = b.spawn().unwrap();
        let a_output = a.wait_with_output().unwrap();
        let b_output = b.wait_with_output().unwrap();
        assert!(a_output.status.success(), "{}", output_text(&a_output));
        assert!(b_output.status.success(), "{}", output_text(&b_output));
        assert!(
            max_overlap(&log) > 2,
            "unscheduled control did not exceed capacity"
        );
    }

    fn max_overlap(path: &Path) -> usize {
        let mut events: Vec<(u128, bool)> = fs::read_dir(path)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                let start = name.ends_with("-start");
                let time = fs::read_to_string(entry.path()).unwrap().parse().unwrap();
                (time, start)
            })
            .collect();
        events.sort_by_key(|(time, start)| (*time, *start));
        let mut active = 0usize;
        let mut peak = 0usize;
        for (_, start) in events {
            if start {
                active += 1;
                peak = peak.max(active);
            } else {
                active -= 1;
            }
        }
        peak
    }

    /// Lets a held test finish even when an assertion fails first.
    struct ReleaseOnDrop(PathBuf);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, "release");
        }
    }

    #[test]
    fn a_nextest_run_inside_an_enclosing_reservation_takes_no_lease_of_its_own() {
        if !nextest_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        fs::create_dir_all(&root).unwrap();
        let cache = temp.path().join("shared-cache");
        project(
            &root,
            "schedule-enclosed",
            r#"#[test] fn holds_until_released() {
    let scheduler = std::env::var("MBX_SCHEDULER").unwrap_or_default();
    let run = std::env::var("MBX_NEXTEST_RUN").unwrap_or_else(|_| "unset".into());
    std::fs::write(std::env::var_os("TEST_RUNNING").unwrap(), format!("{scheduler}|{run}")).unwrap();
    let release = std::path::PathBuf::from(std::env::var_os("TEST_RELEASE").unwrap());
    for _ in 0..600 {
        if release.exists() { return; }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("the harness never released this test");
}"#,
        );
        prepare_nextest(&root, &cache);
        let scheduled = |command: &mut Command| {
            command
                .env("MBX_CACHE_DIR", &cache)
                .env("MBX_SCHEDULER", "1")
                .env("MBX_SCHEDULER_TESTS", "1")
                .env("MBX_SCHEDULER_CPUS", "2")
                .env("MBX_SCHEDULER_MEMORY", "none");
        };

        // (name, cores the enclosing lease holds, extra nextest arguments,
        // whether a separate `mbx reserve` holds the lease, as a wrapper does)
        let cases: [(&str, u64, &[&str], bool); 3] = [
            ("one-of-two", 1, &["--test-threads", "1"], false),
            ("whole-pool", 2, &[], false),
            ("sibling", 2, &["--test-threads", "2"], true),
        ];
        // An outer run's reservation directory, as a process an outer scheduled
        // `mbx nextest run` started would pass down. Nothing may post to it.
        let inherited = temp.path().join("outer-nextest-run");
        fs::create_dir_all(&inherited).unwrap();
        for (name, cpus, extra, sibling) in cases {
            let running = temp.path().join(format!("{name}.running"));
            let release = temp.path().join(format!("{name}.release"));
            let _release = ReleaseOnDrop(release.clone());
            let cpus_text = cpus.to_string();
            let mut holder = None;
            let mut run = mbx(&root);
            scheduled(&mut run);
            if sibling {
                holder = Some(Reservation::start(
                    temp.path(),
                    &cache,
                    cpus,
                    &format!("{name}-holder"),
                ));
                run.env("MBX_SCHED_DISABLE", "1")
                    .env("MBX_RESERVED_CPUS", &cpus_text);
            } else {
                run.args(["reserve", "--cpus", &cpus_text, "--"])
                    .arg(env!("CARGO_BIN_EXE_mbx"));
            }
            run.env("MBX_NEXTEST_RUN", &inherited)
                .env("TEST_RUNNING", &running)
                .env("TEST_RELEASE", &release)
                .args(["nextest", "run", "--offline"])
                .args(extra);
            let child = LoggedChild::spawn(&mut run, temp.path(), name);
            let deadline = Instant::now() + Duration::from_secs(20);
            while !running.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if !running.exists() {
                fs::write(&release, "release").unwrap();
                let (_, output) = child.wait(Duration::from_secs(5));
                panic!("{name}: the test did not start within 20s:\n{output}");
            }
            // Only the enclosing lease is held: the run took none of its own.
            let held = locked_lease_files(&cache);
            assert_eq!(held.len(), 1, "{name}: leases held: {held:?}");
            // `0` shows the test ran through mbx's runner; the empty run
            // directory shows the outer run's was not passed on.
            assert_eq!(fs::read_to_string(&running).unwrap(), "0|", "{name}");
            fs::write(&release, "release").unwrap();
            let (status, output) = child.wait(Duration::from_secs(20));
            assert!(status.success(), "{name}: {output}");
            assert!(
                !output.contains("waiting for machine-wide scheduler capacity"),
                "{name}: {output}"
            );
            if let Some(mut holder) = holder {
                holder.release();
            }
            assert_no_live_leases(&cache, &format!("after {name}"));
            let posted: Vec<_> = fs::read_dir(&inherited).unwrap().flatten().collect();
            assert!(
                posted.is_empty(),
                "{name}: posted to the inherited run directory: {posted:?}"
            );
        }
    }

    #[test]
    fn listing_never_waits_for_a_permit_but_execution_does() {
        if !nextest_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        fs::create_dir_all(&root).unwrap();
        let cache = temp.path().join("shared-cache");
        project(
            &root,
            "schedule-listing",
            r#"#[test] fn starts_after_release() {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    std::fs::write(std::env::var_os("TEST_STARTED").unwrap(), now.to_string()).unwrap();
}"#,
        );
        prepare_nextest(&root, &cache);
        let mut reservation = Reservation::start(temp.path(), &cache, 2, "list-reservation");
        let mut list = nextest(&root, &cache);
        list.args(["list", "--offline"]);
        let (status, output) =
            LoggedChild::spawn(&mut list, temp.path(), "list").wait(Duration::from_secs(4));
        assert!(status.success(), "{output}");

        let started = temp.path().join("started");
        let release_time = temp.path().join("release-time");
        let mut run = nextest(&root, &cache);
        run.env("TEST_STARTED", &started).args([
            "run",
            "--offline",
            "-E",
            "test(starts_after_release)",
        ]);
        let running = LoggedChild::spawn(&mut run, temp.path(), "queued-run");
        thread::sleep(Duration::from_millis(2500));
        assert!(
            !started.exists(),
            "test started while reserve held the pool"
        );
        fs::write(&release_time, timestamp().to_string()).unwrap();
        reservation.release();
        let (status, output) = running.wait(Duration::from_secs(8));
        assert!(status.success(), "{output}");
        wait_for(&started, Duration::from_secs(2));
        let released: u128 = fs::read_to_string(release_time).unwrap().parse().unwrap();
        let start: u128 = fs::read_to_string(&started).unwrap().parse().unwrap();
        assert!(
            start >= released,
            "test started at {start} before release at {released}"
        );
    }

    #[test]
    fn a_run_reserves_for_the_width_its_nextest_profile_states() {
        if !nextest_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        fs::create_dir_all(root.join(".config")).unwrap();
        let cache = temp.path().join("shared-cache");
        project(
            &root,
            "schedule-profile-width",
            r#"#[test] fn records_the_reservation() {
    let run = std::path::PathBuf::from(std::env::var_os("MBX_NEXTEST_RUN").unwrap());
    let granted = std::fs::read_to_string(run.join("granted")).unwrap();
    std::fs::write(std::env::var_os("TEST_GRANTED").unwrap(), granted).unwrap();
}"#,
        );
        fs::write(
            root.join(".config/nextest.toml"),
            "[profile.default]\ntest-threads = 1\n[profile.wide]\ntest-threads = 2\n",
        )
        .unwrap();
        prepare_nextest(&root, &cache);
        for (extra, expected) in [
            (&[][..], "1 0"),
            (&["--profile", "wide"], "2 0"),
            (&["--test-threads", "3"], "3 0"),
        ] {
            let granted = temp.path().join("granted");
            let output = nextest(&root, &cache)
                .env("MBX_SCHEDULER_CPUS", "4")
                .env("TEST_GRANTED", &granted)
                .args(["run", "--offline"])
                .args(extra)
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", output_text(&output));
            // The pool never reserves more cores than the machine has.
            let cpus = thread::available_parallelism().map_or(1, |count| count.get());
            let cores: usize = expected.split_once(' ').unwrap().0.parse().unwrap();
            assert_eq!(
                fs::read_to_string(&granted).unwrap(),
                format!("{} 0 0", cores.min(cpus)),
                "{extra:?}"
            );
        }
    }

    #[test]
    fn a_cargo_alias_for_nextest_is_scheduled() {
        if !nextest_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        fs::create_dir_all(root.join(".cargo")).unwrap();
        let cache = temp.path().join("shared-cache");
        project(
            &root,
            "schedule-alias",
            r#"#[test] fn through_the_alias() {
    // Only mbx's runner turns scheduling off for the test's own children.
    assert_eq!(std::env::var("MBX_SCHEDULER").unwrap(), "0");
}"#,
        );
        fs::write(
            root.join(".cargo/config.toml"),
            "[alias]\nnt = \"nextest run\"\n",
        )
        .unwrap();
        prepare_nextest(&root, &cache);
        let output = mbx(&root)
            .env("MBX_CACHE_DIR", &cache)
            .env("MBX_SCHEDULER", "1")
            .env("MBX_SCHEDULER_TESTS", "1")
            .env("MBX_SCHEDULER_CPUS", "2")
            .env("MBX_SCHEDULER_MEMORY", "none")
            .args(["nt", "--offline"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", output_text(&output));
    }

    #[test]
    fn nextest_history_is_per_test_and_cargo_test_keeps_suite_history() {
        if !nextest_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        fs::create_dir_all(root.join("tests")).unwrap();
        let cache = temp.path().join("shared-cache");
        let history_log = temp.path().join("observed.jsonl");
        project(
            &root,
            "schedule_identity",
            r#"
pub fn observe(name: &str, heavy: bool) {
    use std::{fs::OpenOptions, io::Write};
    let Ok(test) = std::env::var("NEXTEST_TEST_NAME") else { return };
    let binary = std::env::var("NEXTEST_BINARY_ID").unwrap();
    assert_eq!(std::env::var("NEXTEST_TEST_PHASE").unwrap(), "run");
    assert_eq!(std::env::var("MBX_SCHEDULER").unwrap(), "0");
    assert_eq!(std::env::var("MBX_SCHED_DIR").unwrap(), "");
    assert_eq!(std::env::var("MBX_CONTROL_CHILD").unwrap(), "1");
    let cache = std::path::PathBuf::from(std::env::var_os("MBX_CACHE_DIR").unwrap());
    // The run holds one reservation on the machine; this test's own lease
    // is drawn from it.
    let machine = std::fs::read_dir(cache.join("scheduler/leases")).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(machine.len(), 1, "only the run's reservation should hold a machine lease: {machine:?}");
    let run = std::path::PathBuf::from(std::env::var_os("MBX_NEXTEST_RUN").unwrap());
    let leases = std::fs::read_dir(run.join("pool/leases")).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(leases.len(), 1, "only this test should hold a lease in the run: {leases:?}");
    let lease = std::fs::read_to_string(leases[0].path()).unwrap();
    let weight = lease.split("\"weight\":").nth(1).unwrap().split(|ch: char| !ch.is_ascii_digit()).next().unwrap();
    let mut file = OpenOptions::new().create(true).append(true).open(std::env::var_os("MBX_TEST_WEIGHT_LOG").unwrap()).unwrap();
    writeln!(file, "{binary}\t{test}\t{name}\t{heavy}\t{weight}").unwrap();
}
#[cfg(test)] mod unit {
    #[test] fn unit_heavy() {
        super::observe("unit_heavy", true);
        let mut data = vec![0u8; 256 * 1024 * 1024];
        for page in data.iter_mut().step_by(4096) { *page = 1; }
        std::hint::black_box(&data);
        std::thread::sleep(std::time::Duration::from_millis(1200));
    }
    #[test] fn unit_light() {
        super::observe("unit_light", false);
        std::thread::sleep(std::time::Duration::from_millis(1200));
    }
}
"#,
        );
        fs::write(
            root.join("tests/it.rs"),
            r#"#[test] fn integration_light() {
    schedule_identity::observe("integration_light", false);
    std::thread::sleep(std::time::Duration::from_millis(1200));
}"#,
        )
        .unwrap();
        prepare_nextest(&root, &cache);
        let memory_path = cache.join("scheduler/memory.json");
        let suite_ledger_before = fs::read(&memory_path).ok();
        let first = nextest(&root, &cache)
            .env("MBX_SCHEDULER_CPUS", "1")
            .env("MBX_TEST_WEIGHT_LOG", &history_log)
            .args(["run", "--offline", "--test-threads", "1"])
            .output()
            .unwrap();
        assert!(first.status.success(), "{}", output_text(&first));

        let observations = read_observations(&history_log);
        let heavy_id = observation(&observations, "unit_heavy").binary.clone();
        let light_id = observation(&observations, "integration_light")
            .binary
            .clone();
        assert_ne!(
            heavy_id, light_id,
            "unit and integration targets need distinct binary IDs"
        );

        let histories = history_entries(&cache);
        let mut peaks = BTreeMap::new();
        for name in ["unit_heavy", "unit_light", "integration_light"] {
            let observation = observation(&observations, name);
            let binary_id = &observation.binary;
            let test = &observation.test;
            assert!(test.contains(name), "{test:?} does not identify {name}");
            let binary_key = history_binary_key(&root, binary_id);
            if let Some((repo_id, history_id)) = binary_key.split_once('/') {
                assert_eq!(repo_id.len(), 12, "repo identity is not 12 hex chars");
                assert!(repo_id.bytes().all(|byte| byte.is_ascii_hexdigit()));
                assert_eq!(history_id, binary_id);
            } else {
                assert_eq!(binary_key, *binary_id);
            }
            let history_name = history_file_name(&binary_key);
            let test_hash = history_test_hash(test);
            let history = histories
                .iter()
                .find(|history| {
                    history.name == history_name
                        && history.binary_tag == history_binary_tag(&binary_key)
                        && history
                            .records
                            .iter()
                            .any(|record| record.hash == test_hash)
                })
                .unwrap_or_else(|| {
                    panic!("missing per-test history for {binary_id}/{test}: {histories:?}")
                });
            let history = history
                .records
                .iter()
                .find(|record| record.hash == test_hash)
                .unwrap();
            peaks.insert(name, history.peak);
            assert!(history.cores > 0, "history did not record a core count");
            if name == "unit_heavy" {
                assert!(history.peak > 200 * 1024 * 1024, "{history:?}");
            }
        }
        assert!(
            peaks["unit_heavy"] > peaks["unit_light"],
            "heavy peak {} did not exceed trivial peak {}",
            peaks["unit_heavy"],
            peaks["unit_light"]
        );
        for name in ["unit_heavy", "integration_light"] {
            let selected = nextest(&root, &cache)
                .env("MBX_SCHEDULER_CPUS", "8")
                .env("MBX_SCHEDULER_MEMORY", "512MiB")
                .env("MBX_TEST_WEIGHT_LOG", &history_log)
                .args([
                    "run",
                    "--offline",
                    "--test-threads",
                    "8",
                    "-E",
                    &format!("test({name})"),
                ])
                .output()
                .unwrap();
            assert!(selected.status.success(), "{}", output_text(&selected));
        }
        let observations = read_observations(&history_log);
        let heavy_weight = latest_weight(&observations, "unit_heavy");
        let light_weight = latest_weight(&observations, "integration_light");
        assert!(
            heavy_weight > light_weight,
            "heavy={heavy_weight}, light={light_weight}"
        );
        assert_eq!(
            suite_ledger_before,
            fs::read(&memory_path).ok(),
            "nextest runs must not update the suite ledger"
        );

        let before_suite = history_files(&cache);
        let suite = mbx(&root)
            .env("MBX_CACHE_DIR", &cache)
            .env("MBX_SCHEDULER", "1")
            .env("MBX_SCHEDULER_TESTS", "1")
            .env("MBX_SCHEDULER_CPUS", "8")
            .env("MBX_SCHEDULER_MEMORY", "none")
            .args(["test", "--offline"])
            .output()
            .unwrap();
        assert!(suite.status.success(), "{}", output_text(&suite));
        assert_eq!(
            before_suite,
            history_files(&cache),
            "cargo test must not update per-test history"
        );
        let ledger: Value = serde_json::from_slice(&fs::read(&memory_path).unwrap()).unwrap();
        assert!(
            ledger["cpus"]
                .as_object()
                .is_some_and(|cpus| cpus.keys().any(|key| key.contains("schedule_identity"))),
            "cargo test did not record suite CPU history: {ledger}"
        );
    }

    #[test]
    fn a_measured_run_reserves_memory_for_its_largest_test_on_every_thread() {
        if !nextest_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::create_dir_all(root.join("src/bin")).unwrap();
        let cache = temp.path().join("shared-cache");
        let log = temp.path().join("reserved");
        project(
            &root,
            "measured_run",
            r#"
pub fn observe() {
    let cache = std::path::PathBuf::from(std::env::var_os("MBX_CACHE_DIR").unwrap());
    let lease = std::fs::read_dir(cache.join("scheduler/leases")).unwrap().next().unwrap().unwrap();
    std::fs::copy(lease.path(), std::env::var_os("RESERVED_LOG").unwrap()).unwrap();
}
#[test] fn small() { observe(); }
"#,
        );
        // Never measured, because it has no tests.
        fs::write(root.join("src/bin/untested.rs"), "fn main() {}").unwrap();
        fs::write(
            root.join("tests/larger.rs"),
            r#"#[test] fn larger() {
    let mut data = vec![0u8; 128 * 1024 * 1024];
    for page in data.iter_mut().step_by(4096) { *page = 1; }
    std::hint::black_box(&data);
    measured_run::observe();
}"#,
        )
        .unwrap();
        prepare_nextest(&root, &cache);
        const MIB: u64 = 1024 * 1024;
        let reserved = || -> u64 {
            let output = nextest(&root, &cache)
                .env("MBX_SCHEDULER_CPUS", "4")
                .env("MBX_SCHEDULER_MEMORY", "8GiB")
                .env("RESERVED_LOG", &log)
                .args(["run", "--offline", "--test-threads", "4"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", output_text(&output));
            let lease: Value = serde_json::from_slice(&fs::read(&log).unwrap()).unwrap();
            lease["memory_bytes"].as_u64().unwrap()
        };
        let cold = reserved();
        let measured = reserved();
        assert!(
            (4 * 128 * MIB..4 * 256 * MIB).contains(&measured),
            "reserved {} MiB, {} MiB before any measurement",
            measured / MIB,
            cold / MIB
        );
        assert!(measured < cold);
    }

    #[derive(Debug)]
    struct Observation {
        binary: String,
        test: String,
        name: String,
        weight: u64,
    }

    fn read_observations(path: &Path) -> Vec<Observation> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| {
                let mut fields = line.split('\t');
                let binary = fields.next().unwrap().to_owned();
                let test = fields.next().unwrap().to_owned();
                let name = fields.next().unwrap().to_owned();
                let _heavy = fields.next().unwrap().parse::<bool>().unwrap();
                Observation {
                    binary,
                    test,
                    name,
                    weight: fields.next().unwrap().parse().unwrap(),
                }
            })
            .collect()
    }

    fn observation<'a>(observations: &'a [Observation], name: &str) -> &'a Observation {
        observations
            .iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("missing observation for {name}: {observations:?}"))
    }

    fn latest_weight(observations: &[Observation], name: &str) -> u64 {
        observations
            .iter()
            .rev()
            .find(|entry| entry.name == name)
            .unwrap()
            .weight
    }

    fn history_file_name(binary: &str) -> String {
        let digest = Sha256::digest(binary.as_bytes());
        format!("{}.hist", hex::encode(&digest[..8]))
    }

    fn history_test_hash(test: &str) -> u64 {
        let digest = Sha256::digest(test.as_bytes());
        u64::from_le_bytes(digest[..8].try_into().unwrap())
    }

    fn history_binary_tag(binary: &str) -> u64 {
        let digest = Sha256::digest(binary.as_bytes());
        u64::from_le_bytes(digest[8..16].try_into().unwrap())
    }

    fn history_binary_key(workspace_root: &Path, binary_id: &str) -> String {
        let Some(checkout) = workspace_root
            .ancestors()
            .find(|directory| directory.join(".git").exists())
        else {
            return binary_id.to_owned();
        };
        let dot_git = checkout.join(".git");
        let common = if dot_git.is_dir() {
            dot_git
        } else {
            let pointer = fs::read_to_string(&dot_git).unwrap();
            let git_dir = checkout.join(pointer.strip_prefix("gitdir:").unwrap().trim());
            match fs::read_to_string(git_dir.join("commondir")) {
                Ok(common) => git_dir.join(common.trim()),
                Err(_) => git_dir,
            }
        }
        .canonicalize()
        .unwrap();
        let digest = Sha256::digest(common.as_os_str().as_encoded_bytes());
        format!("{}/{}", hex::encode(&digest[..6]), binary_id)
    }

    fn read_history_u64(bytes: &[u8]) -> u64 {
        u64::from_le_bytes(bytes.try_into().unwrap())
    }

    #[derive(Debug)]
    struct HistoryRecord {
        hash: u64,
        peak: u64,
        cores: u64,
    }

    #[derive(Debug)]
    struct HistoryFile {
        name: String,
        binary_tag: u64,
        records: Vec<HistoryRecord>,
    }

    fn history_entries(cache: &Path) -> Vec<HistoryFile> {
        let dir = cache.join("scheduler/tests");
        let mut entries = Vec::new();
        for file in fs::read_dir(dir).unwrap() {
            let file = file.unwrap().path();
            if file.extension().is_none_or(|extension| extension != "hist") {
                continue;
            }
            let bytes = fs::read(&file).unwrap();
            assert!(bytes.len() >= 32, "short history file: {}", file.display());
            assert_eq!(&bytes[..8], b"mbxtest\x01");
            assert_eq!(
                (bytes.len() - 32) % 24,
                0,
                "partial record in {}",
                file.display()
            );
            let max_peak = read_history_u64(&bytes[16..24]);
            let max_cores = read_history_u64(&bytes[24..32]);
            let records: Vec<_> = bytes[32..]
                .as_chunks::<24>()
                .0
                .iter()
                .map(|record| HistoryRecord {
                    hash: read_history_u64(&record[..8]),
                    peak: read_history_u64(&record[8..16]),
                    cores: read_history_u64(&record[16..24]),
                })
                .collect();
            assert_eq!(
                records.iter().map(|record| record.peak).max().unwrap_or(0),
                max_peak
            );
            assert_eq!(
                records.iter().map(|record| record.cores).max().unwrap_or(0),
                max_cores
            );
            assert!(records.windows(2).all(|pair| pair[0].hash < pair[1].hash));
            entries.push(HistoryFile {
                name: file.file_name().unwrap().to_string_lossy().into_owned(),
                binary_tag: read_history_u64(&bytes[8..16]),
                records,
            });
        }
        entries
    }

    fn history_files(cache: &Path) -> BTreeMap<String, Vec<u8>> {
        let dir = cache.join("scheduler/tests");
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| {
                        (
                            entry.file_name().to_string_lossy().into_owned(),
                            fs::read(entry.path()).unwrap(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn nextest_timeout_queue_and_signal_release_every_permit() {
        if !nextest_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        fs::create_dir_all(root.join(".config")).unwrap();
        let cache = temp.path().join("shared-cache");
        project(
            &root,
            "schedule_cancel",
            r#"
#[test] fn hangs() {
    if let Some(path) = std::env::var_os("TEST_STARTED") { std::fs::write(path, "started").unwrap(); }
    std::thread::sleep(std::time::Duration::from_secs(60));
}
#[test] fn quick() {
    if let Some(path) = std::env::var_os("TEST_STARTED") { std::fs::write(path, "started").unwrap(); }
}
#[test] fn signal_hold() {
    let marker = std::env::var_os("TEST_STARTED").unwrap();
    let mut run = marker.clone();
    run.push(".run");
    std::fs::write(run, std::env::var("MBX_NEXTEST_RUN").unwrap()).unwrap();
    std::fs::write(marker, std::process::id().to_string()).unwrap();
    loop { std::thread::sleep(std::time::Duration::from_secs(1)); }
}
"#,
        );
        fs::write(
            root.join(".config/nextest.toml"),
            "[profile.default]\nslow-timeout = { period = '1s', terminate-after = 2 }\n",
        )
        .unwrap();
        prepare_nextest(&root, &cache);

        let mut timeout = nextest(&root, &cache);
        timeout
            .env("TEST_STARTED", temp.path().join("timeout-started"))
            .args(["run", "--offline", "-E", "test(hangs)"]);
        let timeout = LoggedChild::spawn(&mut timeout, temp.path(), "timeout-run");
        let (status, output) = timeout.wait(Duration::from_secs(8));
        assert!(
            !status.success(),
            "timed out test unexpectedly passed: {output}"
        );
        assert!(
            output.contains("TIMEOUT"),
            "missing nextest timeout report:\n{output}"
        );
        assert_no_live_leases(&cache, "after nextest timeout");

        // A full pool holds the run back while nextest lists, which nextest
        // does not time, so a test is never timed out before it starts.
        let mut reservation = Reservation::start(temp.path(), &cache, 2, "queued-reservation");
        let queued_started = temp.path().join("queued-started");
        let mut queued = nextest(&root, &cache);
        queued
            .env("TEST_STARTED", &queued_started)
            .args(["run", "--offline", "-E", "test(quick)"]);
        let mut queued = LoggedChild::spawn(&mut queued, temp.path(), "queued-run");
        // Start the clock once the run is actually waiting, then hold longer
        // than the profile's 1s period and its 2s kill.
        let waiting = Instant::now() + Duration::from_secs(15);
        while !fs::read_to_string(&queued.stderr)
            .unwrap_or_default()
            .contains("before running tests")
        {
            assert!(Instant::now() < waiting, "the run never reported waiting");
            thread::sleep(Duration::from_millis(50));
        }
        thread::sleep(Duration::from_millis(3500));
        assert!(
            queued.child.try_wait().unwrap().is_none(),
            "the run did not wait for the full pool"
        );
        assert!(
            !queued_started.exists(),
            "queued test executed despite the full pool"
        );
        reservation.release();
        let (status, output) = queued.wait(Duration::from_secs(10));
        assert!(
            status.success(),
            "queued test failed once capacity returned:\n{output}"
        );
        assert!(
            !output.contains("TIMEOUT") && !output.contains("SLOW"),
            "the wait for capacity counted toward the test's clock:\n{output}"
        );
        assert!(
            output.contains("before running tests"),
            "missing scheduler wait note:\n{output}"
        );
        assert!(queued_started.exists(), "queued test never ran");
        assert_no_live_leases(&cache, "after queued run");

        fs::write(
            root.join(".config/nextest.toml"),
            "[profile.default]\nslow-timeout = { period = '30s', terminate-after = 2 }\n",
        )
        .unwrap();
        let signal_started = temp.path().join("signal-started");
        let mut signal = nextest(&root, &cache);
        signal.env("TEST_STARTED", &signal_started).args([
            "run",
            "--offline",
            "-E",
            "test(signal_hold)",
        ]);
        signal.process_group(0);
        let mut signal = signal.spawn().unwrap();
        wait_for(&signal_started, Duration::from_secs(5));
        // The run holds one machine lease; the test's own is drawn from it.
        assert_eq!(
            locked_lease_files(&cache).len(),
            1,
            "expected one machine lease for the run"
        );
        let run_pool =
            PathBuf::from(fs::read_to_string(signal_started.with_extension("run")).unwrap())
                .join("pool/leases");
        let active_leases = locked_files_in(&run_pool);
        assert_eq!(active_leases.len(), 1, "expected one active test lease");
        let test_runner = active_leases[0]
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.split('-').next())
            .and_then(|pid| pid.parse::<i32>().ok())
            .expect("test lease filename should start with the runner PID");
        // Nextest runs each test command in its own process group. The command
        // is mbx-test-runner, which owns the lease while it waits on the test.
        // SAFETY: the lease confirms this runner is live and the group's PID
        // equals the command PID for Nextest's Unix process-per-test mode.
        let test_group = unsafe { libc::getpgid(test_runner) };
        assert_eq!(
            test_group, test_runner,
            "unexpected Nextest test process group"
        );
        let result = unsafe { libc::kill(-test_group, libc::SIGTERM) };
        assert_eq!(
            result, 0,
            "failed to send SIGTERM to the Nextest test group"
        );
        let deadline = Instant::now() + Duration::from_secs(4);
        let status = loop {
            if let Some(status) = signal.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(20));
        };
        let lease_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < lease_deadline && !all_leases_are_lockable(&cache) {
            thread::sleep(Duration::from_millis(25));
        }
        let leases_clear_after_signal =
            all_leases_are_lockable(&cache) && locked_files_in(&run_pool).is_empty();
        let mut live_after_signal = locked_lease_files(&cache);
        live_after_signal.extend(locked_files_in(&run_pool));

        // If cancellation failed, terminate the isolated fixture groups after
        // saving the state the regression assertion needs to report.
        if status.is_none() || !leases_clear_after_signal {
            unsafe {
                libc::kill(-test_group, libc::SIGKILL);
                libc::kill(-(signal.id() as i32), libc::SIGKILL);
            }
            if let Ok(pid) = fs::read_to_string(&signal_started)
                .and_then(|pid| pid.trim().parse::<i32>().map_err(std::io::Error::other))
            {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            let _ = signal.kill();
            let _ = signal.wait();
        }
        let status = status.expect("SIGTERM did not stop nextest within four seconds");
        assert!(!status.success(), "SIGTERM did not interrupt nextest");
        assert!(
            leases_clear_after_signal,
            "SIGTERM left live scheduler leases: {live_after_signal:?}"
        );
    }

    #[test]
    fn configured_and_environment_runners_compose_and_filters_remain_intact() {
        if !nextest_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        let cache = temp.path().join("shared-cache");
        fs::create_dir_all(root.join(".cargo")).unwrap();
        let runner = root.join("runner.sh");
        fs::write(
            &runner,
            "#!/bin/sh\nmarker=$1\nshift\nif [ -n \"${RUNNER_LOG:-}\" ]; then\nprintf '%s %s %s\\n' \"${NEXTEST_TEST_PHASE:-none}\" \"$marker\" \"$*\" >> \"$RUNNER_LOG\"\nfi\nexec \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();
        let host = Command::new("rustc").args(["-vV"]).output().unwrap();
        assert!(host.status.success(), "rustc -vV failed");
        let host = String::from_utf8_lossy(&host.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .unwrap()
            .to_owned();
        fs::write(
            root.join(".cargo/config.toml"),
            format!(
                "[target.\"{host}\"]\nrunner = [{:?}, '--configured']\n",
                runner.to_string_lossy()
            ),
        )
        .unwrap();
        fs::create_dir_all(&root).unwrap();
        project(
            &root,
            "schedule_runner",
            r#"
fn record(name: &str) {
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(std::env::var_os("TEST_EXECUTIONS").unwrap()).unwrap();
    use std::io::Write;
    writeln!(file, "{name}").unwrap();
    assert_eq!(std::env::var("MBX_SCHEDULER").unwrap(), "0");
    assert_eq!(std::env::var("MBX_SCHED_DIR").unwrap(), "");
    assert_eq!(std::env::var("MBX_CONTROL_CHILD").unwrap(), "1");
    assert_eq!(std::env::var("MBX_USER_VALUE").unwrap(), "reached");
}
#[test] fn selected() { record("selected"); }
#[test] fn environment_runner() { record("environment_runner"); }
#[test] fn filtered_out() { panic!("filter did not exclude this test"); }
#[test] fn failure_for_exit() { panic!("intentional nextest failure"); }
"#,
        );
        let runner_log = temp.path().join("runner.log");
        let executions = temp.path().join("executions.log");
        prepare_nextest(&root, &cache);
        fs::write(&runner_log, "").unwrap();
        fs::write(&executions, "").unwrap();
        let selected = nextest(&root, &cache)
            .env("RUNNER_LOG", &runner_log)
            .env("TEST_EXECUTIONS", &executions)
            .env("MBX_USER_VALUE", "reached")
            .args(["run", "--offline", "selected"])
            .output()
            .unwrap();
        assert!(selected.status.success(), "{}", output_text(&selected));
        assert_eq!(fs::read_to_string(&executions).unwrap(), "selected\n");
        let config_log = fs::read_to_string(&runner_log).unwrap();
        let invocations: Vec<_> = config_log.lines().collect();
        assert!(
            invocations.iter().any(|line| {
                line.starts_with("list --configured ")
                    && line.contains("--list")
                    && line.contains("--format")
                    && line.contains("terse")
            }),
            "configured runner missed or corrupted nextest listing args:\n{config_log}"
        );
        assert!(
            invocations.iter().any(|line| {
                line.starts_with("run --configured ")
                    && line.contains("--exact selected --nocapture")
            }),
            "configured runner missed or corrupted execution args:\n{config_log}"
        );
        assert!(!config_log.contains("--exact filtered_out"), "{config_log}");

        let host_key = format!(
            "CARGO_TARGET_{}_RUNNER",
            host.replace('-', "_").to_ascii_uppercase()
        );
        let mut environment_runner = nextest(&root, &cache);
        environment_runner
            .env("RUNNER_LOG", &runner_log)
            .env("TEST_EXECUTIONS", &executions)
            .env("MBX_USER_VALUE", "reached")
            .env(host_key, format!("{} --environment", runner.display()))
            .args(["run", "--offline", "-E", "test(environment_runner)"]);
        let environment_runner = environment_runner.output().unwrap();
        assert!(
            environment_runner.status.success(),
            "{}",
            output_text(&environment_runner)
        );
        let environment_log = fs::read_to_string(&runner_log).unwrap();
        assert!(
            environment_log.lines().any(|line| {
                line.starts_with("run --environment ")
                    && line.contains("--exact environment_runner --nocapture")
            }),
            "environment runner did not replace the configured runner:\n{environment_log}"
        );
        assert_eq!(
            fs::read_to_string(&executions).unwrap(),
            "selected\nenvironment_runner\n"
        );

        let failing = nextest(&root, &cache)
            .env("RUNNER_LOG", &runner_log)
            .env("TEST_EXECUTIONS", &executions)
            .env("MBX_USER_VALUE", "reached")
            .args(["run", "--offline", "-E", "test(failure_for_exit)"])
            .output()
            .unwrap();
        let failure = output_text(&failing);
        assert!(!failing.status.success(), "failing test passed:\n{failure}");
        assert!(
            failure.contains("FAIL"),
            "missing nextest FAIL line:\n{failure}"
        );
        assert!(
            failure.contains("failure_for_exit"),
            "failure does not name the test:\n{failure}"
        );
        let log = fs::read_to_string(&runner_log).unwrap();
        assert!(
            log.contains("--exact failure_for_exit --nocapture"),
            "{log}"
        );
    }
}
