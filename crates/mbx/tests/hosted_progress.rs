#![cfg(unix)]

mod support;

use std::{fs, process::Command};

#[test]
fn compiler_cache_reports_public_counters_and_preserves_cargo_outcome() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='private-project'\nversion='0.0.1'\nedition='2024'\n",
    )
    .unwrap();
    fs::create_dir(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        r#"[alias]
c = "check --quiet"
chk = "check"
app = "run"
"#,
    )
    .unwrap();
    let application =
        r#"fn main() {assert_eq!(std::env::var("CLX_PARENT_ID").unwrap(), "compile");}"#;
    for (command, source, success) in [
        ("c", "fn main() {}", true),
        ("chk", "fn main() {}", true),
        ("check", "fn main() {}", true),
        ("run", application, true),
        ("app", application, true),
        (
            "check",
            r#"compile_error!("private-diagnostic"); fn main() {}"#,
            false,
        ),
    ] {
        fs::write(root.join("src/main.rs"), source).unwrap();
        let mut cmd = Command::new("sh");
        support::isolate_host(&mut cmd);
        let output = cmd
            .current_dir(root)
            .args(["-c", r#"exec 9>&1; exec "$0" "$1" --offline >/dev/null"#])
            .arg(env!("CARGO_BIN_EXE_mbx"))
            .arg(command)
            .env("MBX_CACHE_DIR", root.join("cache"))
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("CLX_PROGRESS_FD", "9")
            .env("CLX_PROTOCOL_VERSION", "1")
            .env("CLX_PARENT_ID", "compile")
            .env_remove("MBX_CLX_TARGETS")
            .env_remove("CLX_NO_PROGRESS")
            .env("CARGO_TERM_PROGRESS_WHEN", "auto")
            .env("CARGO_TERM_VERBOSE", "false")
            .env("CARGO_TERM_QUIET", "false")
            .env("MBX_LOG", "info")
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(if success { 0 } else { 101 }),
            "{output:?}"
        );
        if !success {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("private-diagnostic"), "{stderr}");
        }
        let wire = String::from_utf8(output.stdout).unwrap();
        if command == "c" {
            assert!(wire.is_empty(), "quiet alias emitted {wire}");
            continue;
        }
        assert!(!wire.contains("private-project"));
        assert!(!wire.contains("private-diagnostic"));
        let events: Vec<serde_json::Value> = wire
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert!(
            events.len() >= 3,
            "{output_stderr}",
            output_stderr = String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(events[0]["parent"], "compile");
        let metrics = &events[events.len() - 2]["metrics"];
        for field in [
            "hits",
            "misses",
            "remote_hits",
            "downloaded_bytes",
            "uploaded_bytes",
            "saved_ms",
        ] {
            assert!(metrics[field].is_u64(), "{wire}");
        }
        assert_eq!(
            events.last().unwrap()["outcome"],
            if success { "success" } else { "failure" }
        );
    }
}

#[test]
fn build_reports_cargo_units_and_keeps_explicit_formats_intact() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='private-build'\nversion='0.0.1'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    // Give Cargo enough time to emit a real progress frame, even on a warm runner.
    fs::write(
        root.join("build.rs"),
        r#"fn main() {
        println!("cargo:warning=private-warning");
        std::thread::sleep(std::time::Duration::from_millis(2500));
    }"#,
    )
    .unwrap();
    for extra in ["", "--message-format=json", "-q", "-v"] {
        let mut cmd = Command::new("sh");
        support::isolate_host(&mut cmd);
        let output = cmd
            .current_dir(root)
            .args([
                "-c",
                r#"exec 9>&1; exec "$0" build --offline "$@" >"$STDOUT""#,
            ])
            .arg(env!("CARGO_BIN_EXE_mbx"))
            .args(extra.split_whitespace())
            .env("STDOUT", root.join("output"))
            .env("MBX_CACHE_DIR", root.join("cache"))
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("CLX_PROTOCOL_VERSION", "1")
            .env("CLX_PARENT_ID", "compile")
            .env("CLX_PROGRESS_FD", "9")
            .env("CI", "true")
            .env("CARGO_TERM_COLOR", "never")
            .env("MBX_LOG", "info")
            .env_remove("MBX_CLX_TARGETS")
            .env_remove("CLX_NO_PROGRESS")
            .env("CARGO_TERM_PROGRESS_WHEN", "auto")
            .env("CARGO_TERM_VERBOSE", "false")
            .env("CARGO_TERM_QUIET", "false")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        let wire = String::from_utf8(output.stdout).unwrap();
        if !extra.is_empty() {
            assert!(wire.is_empty(), "{wire}");
            assert!(!stderr.contains("mbx[build]"), "{stderr}");
            if extra.starts_with("--message-format") {
                assert!(
                    fs::read_to_string(root.join("output"))
                        .unwrap()
                        .contains("compiler-artifact")
                );
            }
            continue;
        }
        assert!(stderr.contains("private-warning"), "{stderr}");
        assert!(!stderr.contains("Compiling private-build"), "{stderr}");
        assert!(!stderr.contains("Building ["), "{stderr}");
        assert!(stderr.contains("mbx[build]: finished"), "{stderr}");
        assert!(!wire.contains("private"), "{wire}");
        let events: Vec<serde_json::Value> = wire
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let target = events
            .iter()
            .find(|row| {
                row["label"]
                    .as_str()
                    .is_some_and(|label| label.starts_with("Cargo target #"))
            })
            .unwrap_or_else(|| panic!("missing anonymous target: {wire}"));
        assert_eq!(target["parent"], events[0]["id"]);
        assert!(
            events
                .iter()
                .any(|row| row["event"] == "finish" && row["id"] == target["id"])
        );
        let counts: Vec<_> = events
            .iter()
            .filter(|v| v["event"] == "progress")
            .map(|v| {
                let done = v["done"].as_u64().expect("numeric completed unit count");
                let total = v["total"].as_u64().expect("numeric total unit count");
                assert!(total > 0 && done <= total, "{wire}");
                assert_eq!(v["id"], events[0]["id"]);
                (done, total)
            })
            .collect();
        assert!(counts.iter().any(|(done, total)| done < total), "{wire}");
        let (done, total) = counts.last().unwrap();
        assert_eq!(done, total);
    }
}
