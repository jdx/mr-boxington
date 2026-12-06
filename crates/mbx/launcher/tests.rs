use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use super::*;

const IDENTITY: &str = "0123456789abcdef";

fn executable_name(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::EXE_SUFFIX)
}

fn touch(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"").unwrap();
}

/// The two places Cargo puts a build-script executable below a profile.
fn build_script_directories(profile: &Path) -> [PathBuf; 2] {
    [
        profile.join("build").join("package-0a1b2c"),
        profile
            .join("build")
            .join("package")
            .join("0a1b2c")
            .join("out"),
    ]
}

#[test]
fn the_names_shared_with_mbx_match() {
    assert_eq!(SHIM_PATH_ENV, crate::session::BUILD_SCRIPT_SHIM_PATH_ENV);
    assert_eq!(REAL_SUFFIX, crate::session::BUILD_SCRIPT_REAL_SUFFIX);
}

#[test]
fn a_trailer_names_its_pinned_directory() {
    let mut installed = b"launcher bytes".to_vec();
    installed.extend_from_slice(&trailer(IDENTITY).unwrap());
    assert_eq!(trailer_identity(&installed), Some(IDENTITY));
}

#[test]
fn a_launcher_without_a_trailer_names_no_pinned_directory() {
    assert_eq!(trailer_identity(b""), None);
    assert_eq!(
        trailer_identity(b"launcher bytes with no trailer at all"),
        None
    );
    let mut wrong_magic = trailer(IDENTITY).unwrap();
    *wrong_magic.last_mut().unwrap() = b'2';
    assert_eq!(trailer_identity(&wrong_magic), None);
}

#[test]
fn a_trailer_cannot_name_a_path_outside_the_shims_directory() {
    for identity in [
        "../../../../etc/",
        "0123456789ABCDEF",
        "0123456789abcde",
        "0123456789abcdef0",
    ] {
        assert_eq!(trailer(identity), None, "{identity}");
    }
    let mut damaged = trailer(IDENTITY).unwrap();
    damaged[..3].copy_from_slice(b"../");
    assert_eq!(trailer_identity(&damaged), None);
}

#[test]
fn the_pinned_mbx_is_found_from_either_cargo_layout() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("target").join("debug");
    let pinned = profile
        .join(SHIMS_DIRECTORY)
        .join(IDENTITY)
        .join(executable_name("mbx"));
    touch(&pinned);
    for build in build_script_directories(&profile) {
        let launcher = build.join(executable_name("build-script-build"));
        assert_eq!(pinned_mbx(&launcher, IDENTITY), Some(pinned.clone()));
        assert_eq!(pinned_mbx(&launcher, "fedcba9876543210"), None);
    }
}

#[test]
fn a_pinned_mbx_above_the_profile_is_not_used() {
    let directory = tempfile::tempdir().unwrap();
    touch(
        &directory
            .path()
            .join(SHIMS_DIRECTORY)
            .join(IDENTITY)
            .join(executable_name("mbx")),
    );
    let launcher = directory
        .path()
        .join("a/b/c/d/e/f")
        .join(executable_name("build-script-build"));
    assert_eq!(pinned_mbx(&launcher, IDENTITY), None);
}

#[test]
fn the_preserved_build_script_is_found_as_mbx_finds_it() {
    let directory = tempfile::tempdir().unwrap();
    let build = directory.path().join("build");
    let hashed = build.join(executable_name("build_script_build-0a1b2c"));
    let preserved = PathBuf::from(format!("{}{REAL_SUFFIX}", hashed.display()));
    touch(&preserved);
    let unhashed = build.join(executable_name("build-script-build"));
    let other = build.join(executable_name("build-script-main"));
    for launcher in [&hashed, &unhashed, &other] {
        assert_eq!(
            real_build_script(launcher),
            crate::session::find_build_script_real_path(launcher),
            "{}",
            launcher.display()
        );
    }
    assert_eq!(real_build_script(&hashed), Some(preserved.clone()));
    assert_eq!(real_build_script(&unhashed), Some(preserved));
    assert_eq!(real_build_script(&other), None);

    // A second preserved script of the same name makes the un-hashed name
    // ambiguous.
    touch(&build.join(format!(
        "{}{REAL_SUFFIX}",
        executable_name("build_script_build-ffffff")
    )));
    assert_eq!(real_build_script(&unhashed), None);
    assert_eq!(crate::session::find_build_script_real_path(&unhashed), None);
}

fn rustc(source: &Path, output: &Path) {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compiled = Command::new(rustc)
        .args(["--edition", "2024", "-C", "panic=abort", "-o"])
        .arg(output)
        .arg(source)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
}

struct Programs {
    _directory: tempfile::TempDir,
    launcher: Vec<u8>,
    mbx: PathBuf,
    real: PathBuf,
}

/// The launcher compiled from this directory's source, and two programs that
/// report how they were started: one standing in for mbx, one for a build
/// script.
fn programs() -> &'static Programs {
    static PROGRAMS: OnceLock<Programs> = OnceLock::new();
    PROGRAMS.get_or_init(|| {
        let directory = tempfile::tempdir().unwrap();
        let reporter = |name: &str, code: i32| {
            let source = directory.path().join(format!("{name}.rs"));
            std::fs::write(
                &source,
                format!(
                    r#"fn main() {{
    println!("program={name}");
    println!("shim={{}}", std::env::var("{SHIM_PATH_ENV}").unwrap_or_default());
    println!("arguments={{:?}}", std::env::args().skip(1).collect::<Vec<_>>());
    std::process::exit({code});
}}
"#
                ),
            )
            .unwrap();
            let output = directory.path().join(executable_name(name));
            rustc(&source, &output);
            output
        };
        let mbx = reporter("mbx", 7);
        let real = reporter("real", 3);
        let launcher = directory.path().join(executable_name("launcher"));
        rustc(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("launcher/main.rs"),
            &launcher,
        );
        Programs {
            launcher: std::fs::read(launcher).unwrap(),
            mbx,
            real,
            _directory: directory,
        }
    })
}

/// A Cargo profile holding one build script with a launcher installed over
/// it, in either layout.
struct Installed {
    _directory: tempfile::TempDir,
    launcher: PathBuf,
    pinned: PathBuf,
    preserved: PathBuf,
}

fn install(build: fn(&Path) -> PathBuf, trailer_identity: Option<&str>) -> Installed {
    let programs = programs();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("target").join("debug");
    let build = build(&profile);
    std::fs::create_dir_all(&build).unwrap();

    let hashed = build.join(executable_name("build_script_build-0a1b2c"));
    let preserved = PathBuf::from(format!("{}{REAL_SUFFIX}", hashed.display()));
    // Linked, not copied: the launcher runs these two itself, and a copy
    // could still be open for writing in a child another test forked.
    std::fs::hard_link(&programs.real, &preserved).unwrap();

    let pinned = profile
        .join(SHIMS_DIRECTORY)
        .join(IDENTITY)
        .join(executable_name("mbx"));
    std::fs::create_dir_all(pinned.parent().unwrap()).unwrap();
    std::fs::hard_link(&programs.mbx, &pinned).unwrap();

    let mut bytes = programs.launcher.clone();
    if let Some(identity) = trailer_identity {
        bytes.extend_from_slice(&trailer(identity).unwrap());
    }
    std::fs::write(&hashed, bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hashed, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Cargo runs the build script through an un-hashed hard link.
    let launcher = build.join(executable_name("build-script-build"));
    std::fs::hard_link(&hashed, &launcher).unwrap();
    Installed {
        _directory: directory,
        launcher,
        pinned,
        preserved,
    }
}

fn old_layout(profile: &Path) -> PathBuf {
    build_script_directories(profile)[0].clone()
}

fn new_layout(profile: &Path) -> PathBuf {
    build_script_directories(profile)[1].clone()
}

fn run(installed: &Installed) -> Output {
    let mut command = Command::new(&installed.launcher);
    command
        .args(["one", "two words"])
        // A launcher started inside another build script inherits that
        // script's value.
        .env(SHIM_PATH_ENV, "inherited");
    // Linux refuses to run a file that is open for writing, and a test that
    // forks while this one writes its launcher hands the child that
    // descriptor until the child reaches its own exec.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match command.output() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            output => break output.unwrap(),
        }
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n")
}

#[test]
fn the_launcher_starts_the_pinned_mbx_as_the_build_script() {
    for layout in [old_layout, new_layout] {
        let installed = install(layout, Some(IDENTITY));
        assert_eq!(
            plan(&installed.launcher),
            Some(Plan::Mbx(installed.pinned.clone()))
        );
        let output = run(&installed);
        let stdout = stdout(&output);
        let mut lines = stdout.lines();
        assert_eq!(lines.next(), Some("program=mbx"));
        let shim = lines.next().unwrap().strip_prefix("shim=").unwrap();
        // mbx finds the preserved build script from the path it is given.
        assert_eq!(
            crate::session::find_build_script_real_path(Path::new(shim)),
            Some(installed.preserved.clone()),
            "{shim}"
        );
        assert_eq!(lines.next(), Some(r#"arguments=["one", "two words"]"#));
        assert_eq!(output.status.code(), Some(7));
    }
}

#[test]
fn the_launcher_runs_the_build_script_when_the_pinned_mbx_is_gone() {
    let installed = install(new_layout, Some(IDENTITY));
    std::fs::remove_file(&installed.pinned).unwrap();
    assert_eq!(
        plan(&installed.launcher),
        Some(Plan::Real(installed.preserved.clone()))
    );
    let output = run(&installed);
    assert_eq!(
        stdout(&output),
        "program=real\nshim=\narguments=[\"one\", \"two words\"]\n"
    );
    assert_eq!(output.status.code(), Some(3));
}

#[test]
fn the_launcher_runs_the_build_script_when_it_names_no_pinned_mbx() {
    let installed = install(old_layout, None);
    assert_eq!(
        plan(&installed.launcher),
        Some(Plan::Real(installed.preserved.clone()))
    );
    let output = run(&installed);
    assert!(stdout(&output).starts_with("program=real\n"));
    assert_eq!(output.status.code(), Some(3));
}

#[test]
fn the_launcher_fails_when_the_preserved_build_script_is_gone() {
    let installed = install(new_layout, Some(IDENTITY));
    std::fs::remove_file(&installed.preserved).unwrap();
    assert_eq!(plan(&installed.launcher), None);
    let output = run(&installed);
    assert_eq!(stdout(&output), "");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim_end(),
        "mbx[error]: the preserved build script is missing"
    );
    assert_eq!(output.status.code(), Some(1));
}
