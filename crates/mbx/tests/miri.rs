#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

mod support;

/// cargo-miri replaces mbx's compiler wrapper, so the summary has to say that
/// its compilations are not cached. A script stands in for cargo-miri.
#[test]
fn cargo_miri_says_it_is_not_cached() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("cargo-home/bin")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='miri-fixture'\nversion='0.0.0'\nedition='2021'\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "").unwrap();
    let miri = root.join("cargo-home/bin/cargo-miri");
    std::fs::write(&miri, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&miri, std::fs::Permissions::from_mode(0o755)).unwrap();

    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::write(
        root.join(".cargo/config.toml"),
        "[alias]\nmt = 'miri test'\nmtq = 'miri test --quiet'\n",
    )
    .unwrap();

    for (arguments, summary, said) in [
        (&["miri", "test"][..], "short", true),
        (&["miri", "test"], "off", false),
        (&["mt"], "short", true),
        (&["mtq"], "short", false),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mbx"));
        command.env_clear();
        for name in ["PATH", "HOME", "RUSTUP_HOME", "CARGO", "RUSTUP_TOOLCHAIN"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        // rustup's proxies need its home, which defaults to the real HOME.
        support::isolate_host(&mut command);
        let output = command
            .current_dir(&root)
            .env("CARGO_HOME", root.join("cargo-home"))
            .env("MBX_CACHE_DIR", root.join("cache"))
            .env("MBX_LINKER", "system")
            .env("MBX_SUMMARY", summary)
            .args(arguments)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(
            stderr.contains("cargo miri compilations are not cached"),
            said,
            "{stderr}"
        );
    }
}
