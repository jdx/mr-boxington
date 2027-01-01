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
    for (source, success) in [("fn main() {}", true), ("fn broken(", false)] {
        fs::write(root.join("src/main.rs"), source).unwrap();
        let mut cmd = Command::new("sh");
        support::isolate_host(&mut cmd);
        let output = cmd
            .current_dir(root)
            .args(["-c", r#"exec 9>&1; exec "$0" check --offline >/dev/null"#])
            .arg(env!("CARGO_BIN_EXE_mbx"))
            .env("MBX_CACHE_DIR", root.join("cache"))
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("CLX_PROGRESS_FD", "9")
            .env("CLX_PROTOCOL_VERSION", "1")
            .env("CLX_PARENT_ID", "compile")
            .env_remove("CLX_NO_PROGRESS")
            .env_remove("CARGO_TERM_PROGRESS_WHEN")
            .env_remove("RUST_LOG")
            .output()
            .unwrap();
        assert_eq!(output.status.success(), success, "{output:?}");
        let wire = String::from_utf8(output.stdout).unwrap();
        assert!(!wire.contains("private-project"));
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
