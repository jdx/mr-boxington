use std::path::Path;
use std::process::Command;

/// The exit code and checks of `mbx doctor` against a bucket at `endpoint`.
fn s3_doctor(
    root: &Path,
    endpoint: &str,
    environment: &[(&str, &str)],
) -> (Option<i32>, Vec<serde_json::Value>) {
    let output = Command::new(env!("CARGO_BIN_EXE_mbx"))
        .args(["doctor", "--json"])
        .current_dir(root)
        .env_clear()
        .envs(
            ["PATH", "SystemRoot", "CARGO", "CARGO_HOME", "RUSTUP_HOME"]
                .into_iter()
                .filter_map(|name| Some((name, std::env::var_os(name)?))),
        )
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("APPDATA", root)
        .envs([
            ("MBX_REMOTE_URL", "s3://cache-bucket"),
            ("MBX_REMOTE_NAMESPACE", "acme"),
            ("MBX_REMOTE_S3_REGION", "us-east-1"),
            ("MBX_HTTP_RETRIES", "0"),
        ])
        .env("MBX_CACHE_DIR", root.join("cache"))
        .env("MBX_REMOTE_S3_ENDPOINT", endpoint)
        .envs(environment.iter().copied())
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let checks = report["checks"].as_array().unwrap().clone();
    (output.status.code(), checks)
}

fn check<'a>(checks: &'a [serde_json::Value], name: &str) -> &'a serde_json::Value {
    checks.iter().find(|check| check["name"] == name).unwrap()
}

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
        let (exit, checks) = s3_doctor(
            root.path(),
            &server.url(),
            &[
                ("AWS_ACCESS_KEY_ID", "test-key"),
                ("AWS_SECRET_ACCESS_KEY", "test-secret"),
                ("MBX_REMOTE_MODE", "read-only"),
            ],
        );
        let remote = check(&checks, "remote");
        assert_eq!(exit, Some(1));
        assert_eq!(remote["severity"], "fail", "{remote}");
        if throttled {
            assert_eq!(remote["reason"], "throttled", "{remote}");
        } else {
            assert!(remote.get("reason").is_none(), "{remote}");
        }
        probe.assert();
    }
}

#[test]
fn doctor_reads_an_anonymous_bucket_without_the_credentials_it_could_have_sent() {
    let root = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new();
    let probe = server
        .mock("GET", "/cache-bucket/acme/v1/connectivity-probe")
        .match_header("authorization", mockito::Matcher::Missing)
        .match_header("x-amz-security-token", mockito::Matcher::Missing)
        .with_status(404)
        .with_body("<Error><Code>NoSuchKey</Code></Error>")
        .expect(1)
        .create();

    let (_, checks) = s3_doctor(
        root.path(),
        &server.url(),
        &[
            ("AWS_ACCESS_KEY_ID", "test-key"),
            ("AWS_SECRET_ACCESS_KEY", "test-secret"),
            ("AWS_SESSION_TOKEN", "test-token"),
            ("MBX_REMOTE_S3_ANONYMOUS", "true"),
            ("MBX_REMOTE_TRUST_WRITES", "true"),
        ],
    );

    assert_eq!(check(&checks, "remote")["severity"], "pass", "{checks:?}");
    let detail = |name| check(&checks, name).to_string();
    assert!(detail("policy").contains("effective read-only"));
    assert!(detail("credentials").contains("remote.s3_anonymous"));
    probe.assert();
}
