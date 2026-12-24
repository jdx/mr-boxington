use super::spawn;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DIRECTORY: &str = "MBX_TEST_DETACHED_DIR";
const ADDED: &str = "MBX_TEST_DETACHED_ADDED";
const REMOVED: &str = "MBX_TEST_DETACHED_REMOVED";

/// This test binary, running only `test`.
fn test_process(test: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .arg(format!("detached::tests::{test}"))
        .args(["--exact", "--nocapture"]);
    command
}

fn test_directory() -> Option<PathBuf> {
    std::env::var_os(DIRECTORY).map(PathBuf::from)
}

/// Whether `path` appeared within `limit`.
fn appears(path: &Path, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while !path.exists() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

// Run by the test below, as the build that starts the detached process.
#[test]
fn starting_subprocess() {
    let Some(directory) = test_directory() else {
        return;
    };
    let log = std::fs::File::create(directory.join("log")).unwrap();
    let mut command = test_process("detached_subprocess");
    command
        // A verbatim path on Windows.
        .current_dir(directory.canonicalize().unwrap())
        .env(ADDED, "a value")
        // Windows names are the same in any case.
        .env_remove(if cfg!(windows) {
            REMOVED.to_ascii_lowercase()
        } else {
            REMOVED.to_owned()
        });
    spawn(&mut command, Some(log)).unwrap();
}

// Run by the process above, detached from it.
#[test]
fn detached_subprocess() {
    let (Some(directory), Some(added)) = (test_directory(), std::env::var_os(ADDED)) else {
        return;
    };
    assert_eq!(added, "a value");
    assert_eq!(std::env::var_os(REMOVED), None);
    let current = std::env::current_dir().unwrap();
    assert!(
        !current.to_string_lossy().starts_with(r"\\?\"),
        "{current:?}"
    );
    assert_eq!(
        current.canonicalize().unwrap(),
        directory.canonicalize().unwrap()
    );
    eprintln!("detached process started");
    std::fs::write(directory.join("started"), "").unwrap();
    // Bounded, so that a reader waiting for this process fails the test
    // instead of hanging it.
    appears(&directory.join("release"), Duration::from_secs(30));
    std::fs::write(directory.join("finished"), "").unwrap();
}

#[test]
fn a_detached_process_does_not_hold_the_output_of_the_one_that_started_it() {
    let directory = tempfile::tempdir().unwrap();
    let finished = directory.path().join("finished");
    // Returns once both pipes are closed by every process that has them.
    let output = test_process("starting_subprocess")
        .env(DIRECTORY, directory.path())
        .env(REMOVED, "inherited")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let waited = finished.exists();
    let started = appears(&directory.path().join("started"), Duration::from_secs(30));
    std::fs::write(directory.path().join("release"), "").unwrap();
    let log = std::fs::read_to_string(directory.path().join("log")).unwrap_or_default();

    assert!(output.status.success(), "{output:?}");
    assert!(started, "the detached process should run: {log}");
    assert!(log.contains("detached process started"), "{log}");
    assert!(!waited, "the output should end before the detached process");
    // It works in the directory about to be removed.
    assert!(appears(&finished, Duration::from_secs(30)));
}

#[cfg(windows)]
#[test]
fn a_working_directory_loses_its_verbatim_prefix_only_when_it_names_the_same_place() {
    let plain = |path: &str| {
        super::windows::working_directory(Path::new(path))
            .into_os_string()
            .into_string()
            .unwrap()
    };
    assert_eq!(plain(r"\\?\C:\cache\mbx"), r"C:\cache\mbx");
    assert_eq!(plain(r"\\?\UNC\server\share\mbx"), r"\\server\share\mbx");
    for kept in [
        r"C:\cache\mbx",
        r"\\?\C:\cache\mbx.",
        r"\\?\C:\cache\mbx ",
        r"\\?\C:\cache\..\mbx",
        r"\\?\C:\cache/mbx",
        r"\\?\Volume{0}\mbx",
    ] {
        assert_eq!(plain(kept), kept);
    }
}
