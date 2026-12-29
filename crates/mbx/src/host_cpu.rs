//! Name the processor a compiler means by `native`.
//!
//! `-Ctarget-cpu=native` compiles for whichever machine runs the compiler, and
//! the argument reads the same on all of them. Keyed as text alone, a result
//! built on one machine is restored on another that may lack its
//! instructions, where the program dies with an illegal instruction.
//!
//! So a key that depends on `native` also names what the compiler resolves it
//! to. LLVM's name for the processor is not enough: two hosts with one name
//! can differ in features a hypervisor or firmware turned off, and those
//! decide the generated code as well.

use crate::materialize::resolve_executable;
use crate::session;
use jdx_err::{Context, Result, bail};
use mbx_cache_core::{AgentRequest, AgentResponse};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The key entry holding a fingerprint. No variable has `=` in its name, so
/// this cannot collide with one a crate reads.
pub(crate) const KEY: &str = "mbx=host-cpu";

/// One function, so LLVM writes the attributes it compiled it with. It needs
/// nothing beyond `core`.
const PROBE: &[u8] = b"#![no_std]\npub fn probe() {}\n";

/// The processor and features `rustc` compiles for under `target-cpu=native`.
///
/// The host answers for every target: `native` asks LLVM about the machine it
/// runs on, whatever `--target` says.
pub(crate) fn fingerprint(rustc: &OsStr) -> Result<String> {
    // Several steps of one compilation build a key, all for one compiler.
    static FINGERPRINT: OnceLock<(OsString, String)> = OnceLock::new();
    if let Some((known, fingerprint)) = FINGERPRINT.get()
        && known.as_os_str() == rustc
    {
        return Ok(fingerprint.clone());
    }
    let fingerprint = query(rustc)?;
    let _ = FINGERPRINT.set((rustc.to_os_string(), fingerprint.clone()));
    Ok(fingerprint)
}

/// Whether flags for a Rust or C compiler, as an environment variable holds
/// them, generate code for the machine the compiler runs on.
pub(crate) fn selects_native(flags: &str) -> bool {
    flags
        // Cargo separates `CARGO_ENCODED_RUSTFLAGS` with a unit separator.
        .split(|c: char| c.is_whitespace() || c == '\u{1f}')
        .any(|flag| {
            // A shell, or Clang reading a file, drops quotes wherever they are.
            flag.replace(['"', '\''], "")
                .rsplit_once('=')
                .is_some_and(|(name, cpu)| {
                    let name = name.replace('_', "-");
                    // The option may itself be a value, as in `RUSTFLAGS=-C…`.
                    let option = name.rsplit('=').next().unwrap_or(&name);
                    // A C compiler takes extensions after the name, and
                    // Clang ignores its letter case.
                    let cpu = cpu.split('+').next().unwrap_or(cpu);
                    (cpu.eq_ignore_ascii_case("native") || cpu.eq_ignore_ascii_case("host"))
                        && (matches!(
                            option,
                            "-Ctarget-cpu" | "-Ztune-cpu" | "-march" | "-mcpu" | "-mtune"
                        ) || name.ends_with("--codegen=target-cpu")
                            // After a separate `-C` or `-Z`. Behind anything
                            // else it is only text, as in a macro's value.
                            || matches!(name.as_str(), "target-cpu" | "tune-cpu"))
                })
        })
}

fn query(rustc: &OsStr) -> Result<String> {
    let executable = resolve_executable(rustc)?;
    // Kept apart from the compiler's own identity, which is asked for under
    // the same executable and toolchain variables.
    let mut environment = ["RUSTUP_HOME", "RUSTUP_TOOLCHAIN"]
        .into_iter()
        .map(|name| (name.into(), std::env::var(name).ok()))
        .collect::<BTreeMap<String, _>>();
    environment.insert("MBX_HOST_CPU".into(), Some("1".into()));
    let responses = session::request_agent(&[AgentRequest::FindExecutableIdentity {
        executable: executable.clone(),
        environment: environment.clone(),
    }])?;
    match responses.into_iter().next() {
        Some(AgentResponse::ExecutableIdentity {
            stdout: Some(stdout),
        }) => {
            return String::from_utf8(stdout).wrap_err("host processor is not UTF-8");
        }
        Some(AgentResponse::ExecutableIdentity { stdout: None }) => {}
        Some(AgentResponse::Error { message }) => bail!(message),
        _ => bail!("cache agent did not return the host processor"),
    }
    let fingerprint = probe(Command::new(&executable), &executable)?;
    session::request_agent(&[AgentRequest::StoreExecutableIdentity {
        executable,
        environment,
        stdout: fingerprint.clone().into_bytes(),
        // Pins would keep the answer beyond this session, and a store can
        // move to another machine while the compiler it holds stays the same.
        pins: Vec::new(),
    }])?;
    Ok(fingerprint)
}

/// The same answer from the compiler a workspace selects, outside a build.
pub(crate) fn of_workspace(root: &Path) -> Result<String> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let mut command = Command::new(&rustc);
    command.current_dir(root);
    probe(command, Path::new(&rustc))
}

fn probe(mut command: Command, executable: &Path) -> Result<String> {
    if executable.file_stem() == Some(OsStr::new("clippy-driver")) {
        command.arg("--rustc");
    }
    command
        .args([
            "--crate-name=mbx_host_cpu",
            "--crate-type=lib",
            "-Ctarget-cpu=native",
            "--emit=llvm-ir=-",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = crate::phase_timing::measure("compiler", || {
        let mut child = command.spawn()?;
        if let Some(mut stdin) = child.stdin.take()
            && let Err(error) = stdin.write_all(PROBE)
            && error.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(error);
        }
        child.wait_with_output()
    })
    .wrap_err("failed to ask rustc for the host processor")?;
    if !output.status.success() {
        bail!(
            "rustc could not describe the host processor: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    parse(&String::from_utf8_lossy(&output.stdout))
        .ok_or_else(|| jdx_err::err!("rustc did not name the host processor"))
}

/// Read the processor and features from a function's LLVM attributes.
///
/// `native` left unresolved names no processor, so it is refused.
fn parse(ir: &str) -> Option<String> {
    let attribute = |name: &str| {
        let start = ir.find(&format!("\"{name}\"=\""))? + name.len() + 4;
        let value = &ir[start..];
        Some(&value[..value.find('"')?])
    };
    let cpu = attribute("target-cpu").filter(|cpu| !cpu.is_empty() && *cpu != "native")?;
    let features = attribute("target-features").unwrap_or_default();
    Some(format!("{cpu} {features}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_processor_and_its_features() {
        let ir = r#"define void @probe() #0 {
attributes #0 = { nounwind "probe-stack"="inline-asm" "target-cpu"="znver4" "target-features"="+avx2,-sse4a" }
"#;
        assert_eq!(parse(ir).as_deref(), Some("znver4 +avx2,-sse4a"));
        assert_eq!(
            parse(r#"attributes #0 = { "target-cpu"="apple-m1" }"#).as_deref(),
            Some("apple-m1 ")
        );
    }

    #[test]
    fn refuses_output_that_names_no_processor() {
        assert_eq!(parse("define void @probe() #0 {"), None);
        assert_eq!(parse(r#"{ "target-cpu"="native" }"#), None);
        assert_eq!(parse(r#"{ "target-cpu"="znver4"#), None);
    }

    #[test]
    fn finds_native_code_generation_in_flags() {
        for flags in [
            "-Ctarget-cpu=native",
            "-C\u{1f}target_cpu=native\u{1f}--cfg=a",
            "-O2 -march=native",
            "'-mcpu=native'",
            "-mtune=native -g",
            "-mcpu=native+crc",
            "-mcpu=Native",
            "-C target-cpu=native",
            "--codegen=target-cpu=native",
            "--codegen target_cpu=native",
            "-Ztune-cpu=native",
            "RUSTFLAGS=-Ctarget-cpu=native",
            "RUSTFLAGS=--codegen=target-cpu=native",
            "-Z tune-cpu=native",
        ] {
            assert!(selects_native(flags), "{flags}");
        }
        for flags in [
            "",
            "native",
            "-march=x86-64-v3",
            "-Ctarget-cpu=znver4",
            "-Lnative=/usr/lib",
            "--cfg=backend=native",
            "-Dtarget_cpu=\\\"native\\\"",
            "-Dtarget_cpu=native",
            "-DVALUE=target_cpu=native",
            "-D VALUE=target_cpu=native",
        ] {
            assert!(!selects_native(flags), "{flags}");
        }
    }

    #[test]
    fn the_installed_compiler_names_this_processor() {
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let rustc = resolve_executable(&rustc).unwrap();
        let ask = || probe(Command::new(&rustc), &rustc).unwrap();
        let fingerprint = ask();
        assert!(!fingerprint.starts_with("native"), "{fingerprint}");
        assert_eq!(fingerprint, ask());
    }
}
