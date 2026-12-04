//! Compiles the build-script launcher that mbx embeds on Windows.
//!
//! On Windows mbx leaves a small program, `launcher/main.rs`, at each Cargo
//! build-script path. It has to be an executable of its own, and stable Cargo
//! cannot make a package depend on a binary, so this script compiles it with
//! the rustc that is compiling mbx and names the result for `include_bytes!`.
//!
//! If the launcher does not compile, mbx is built without it and copies itself
//! to each build-script path as it did before, which works but is slow. A
//! build that sets `MBX_REQUIRE_BUILD_SCRIPT_LAUNCHER`, as the release build
//! does, fails instead. Other targets have no launcher executable and this
//! script does nothing for them.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Set by a build that must not fall back to an mbx without the launcher.
const REQUIRE: &str = "MBX_REQUIRE_BUILD_SCRIPT_LAUNCHER";

fn main() {
    println!("cargo::rustc-check-cfg=cfg(mbx_build_script_launcher)");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=launcher/main.rs");
    println!("cargo::rerun-if-env-changed=RUSTC_LINKER");
    println!("cargo::rerun-if-env-changed={REQUIRE}");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    match compile_launcher() {
        Ok(launcher) => {
            println!("cargo::rustc-cfg=mbx_build_script_launcher");
            println!(
                "cargo::rustc-env=MBX_BUILD_SCRIPT_LAUNCHER={}",
                launcher.display()
            );
        }
        Err(reason) if std::env::var_os(REQUIRE).is_some() => {
            println!("cargo::error=the build-script launcher did not compile: {reason}");
            std::process::exit(1);
        }
        Err(reason) => println!(
            "cargo::warning=this mbx will copy itself to every build script's path, \
             which slows builds down, because its small launcher did not compile: {reason}"
        ),
    }
}

fn compile_launcher() -> Result<PathBuf, String> {
    let variable = |name: &str| std::env::var(name).map_err(|_| format!("{name} is not set"));
    let manifest = PathBuf::from(variable("CARGO_MANIFEST_DIR")?);
    let output = Path::new(&variable("OUT_DIR")?).join("mbx-build-script-launcher.exe");

    let mut command = Command::new(variable("RUSTC")?);
    // The flags Cargo compiles mbx with come first. They carry what a
    // cross-compiling setup needs to link for the target, and whether the C
    // runtime is linked statically, so the launcher runs wherever this mbx
    // does. The launcher's own choices follow and win where the two differ.
    if let Ok(flags) = std::env::var("CARGO_ENCODED_RUSTFLAGS") {
        command.args(flags.split('\x1f').filter(|flag| !flag.is_empty()));
    }
    if let Some(linker) = std::env::var_os("RUSTC_LINKER") {
        let mut flag = std::ffi::OsString::from("linker=");
        flag.push(linker);
        command.arg("-C").arg(flag);
    }
    command
        .args(["--edition", "2024", "--crate-type", "bin"])
        .args(["--crate-name", "mbx_build_script_launcher"])
        .args(["--target", &variable("TARGET")?])
        // Windows scans each new launcher before its first run, so its size is
        // paid once per build script. Nothing in it is hot.
        .args(["-C", "opt-level=s", "-C", "codegen-units=1"])
        .args(["-C", "panic=abort", "-C", "debuginfo=0"])
        .args(["-C", "strip=symbols"])
        // A lint a newer rustc adds must not cost the launcher.
        .args(["-A", "warnings"])
        // Keep the checkout's path out of the embedded bytes.
        .arg(format!("--remap-path-prefix={}=mbx", manifest.display()))
        .arg("-o")
        .arg(&output)
        .arg(manifest.join("launcher").join("main.rs"));
    let compiled = command
        .output()
        .map_err(|error| format!("rustc did not start: {error}"))?;
    if !compiled.status.success() {
        let stderr = String::from_utf8_lossy(&compiled.stderr);
        // Cargo prints a warning as one line.
        let reason = stderr
            .lines()
            .find(|line| line.starts_with("error"))
            .unwrap_or("rustc failed");
        return Err(reason.to_owned());
    }
    Ok(output)
}
