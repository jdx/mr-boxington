use std::process::Command;

#[test]
fn doctor_json_distinguishes_s3_throttling_from_other_failures() {
    let root = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new();
    for (status, code, throttled) in [
        (503, "SlowDown", true),
        (429, "TooManyRequests", true),
        (503, "ServiceUnavailable", false),
        (403, "InvalidAccessKeyId", false),
    ] {
        let probe = server
            .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
            .with_status(status)
            .with_body(format!("<Error><Code>{code}</Code></Error>"))
            .expect(1)
            .create();
        let output = Command::new(env!("CARGO_BIN_EXE_mbx"))
            .args(["doctor", "--json"])
            .current_dir(root.path())
            .env_clear()
            .envs(
                ["PATH", "SystemRoot", "CARGO", "CARGO_HOME", "RUSTUP_HOME"]
                    .into_iter()
                    .filter_map(|name| Some((name, std::env::var_os(name)?))),
            )
            .env("HOME", root.path())
            .env("USERPROFILE", root.path())
            .env("APPDATA", root.path())
            .envs([
                ("AWS_ACCESS_KEY_ID", "test-key"),
                ("AWS_SECRET_ACCESS_KEY", "test-secret"),
                ("MBX_REMOTE_URL", "s3://cache-bucket"),
                ("MBX_REMOTE_NAMESPACE", "acme"),
                ("MBX_REMOTE_MODE", "read-only"),
                ("MBX_REMOTE_S3_REGION", "us-east-1"),
                ("MBX_HTTP_RETRIES", "0"),
            ])
            .env("MBX_CACHE_DIR", root.path().join("cache"))
            .env("MBX_REMOTE_S3_ENDPOINT", server.url())
            .output()
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let remote = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == "remote")
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(remote["severity"], "fail", "{remote}");
        if throttled {
            assert_eq!(remote["reason"], "throttled", "{remote}");
        } else {
            assert!(remote.get("reason").is_none(), "{remote}");
        }
        probe.assert();
    }
}
