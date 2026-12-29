use super::*;

/// The specifications are cut down from what rustc prints for each host.
#[test]
fn the_host_link_is_read_from_the_target_specification() {
    let link = |specification: &str| parse_host_link(specification.as_bytes()).ok();
    for (host, specification, bundled_lld, static_libc, static_pie, machine) in [
        (
            "x86_64-unknown-linux-gnu",
            r#"{
                "linker-flavor": "gnu-lld-cc",
                "pre-link-args": {"gnu-cc": ["-m64"], "gnu-lld-cc": ["-m64"]},
                "static-position-independent-executables": true
            }"#,
            true,
            false,
            true,
            &["-m64"][..],
        ),
        (
            "aarch64-unknown-linux-gnu",
            r#"{"linker-flavor": "gnu-cc"}"#,
            false,
            false,
            false,
            &[],
        ),
        (
            "i686-unknown-linux-musl",
            r#"{
                "linker-flavor": "gnu-cc",
                "pre-link-args": {"gnu-cc": ["-m32", "-Wl,-melf_i386"]},
                "crt-static-default": true
            }"#,
            false,
            true,
            false,
            &["-m32"],
        ),
    ] {
        let expected = HostLink {
            bundled_lld,
            static_libc,
            static_pie,
            machine: machine.iter().map(|&option| option.to_owned()).collect(),
        };
        assert_eq!(link(specification), Some(expected), "{host}");
    }
    for silent in [
        "",
        "error: unknown print request",
        "{}",
        r#"{"linker-flavor": 1}"#,
    ] {
        assert_eq!(link(silent), None, "{silent:?}");
    }
}

/// Only a toolchain's own compiler is pinned: a proxy or shim has no
/// `rustc_driver` beside it, and its bytes say nothing about the toolchain
/// it will pick.
#[test]
fn compiler_pins_name_a_toolchain_rustc_and_nothing_else() {
    let directory = tempfile::tempdir().unwrap();
    let bin = directory.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let rustc = bin.join("rustc");
    std::fs::write(&rustc, "dispatcher").unwrap();
    assert!(compiler_identity_pins(&rustc).is_empty());

    let lib = directory.path().join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    let driver = lib.join("librustc_driver-0123456789abcdef.so");
    std::fs::write(&driver, "compiler library").unwrap();
    let pins = compiler_identity_pins(&rustc);
    assert_eq!(
        pins.iter().map(|pin| pin.path.clone()).collect::<Vec<_>>(),
        vec![rustc, driver]
    );
    assert!(pins.iter().all(|pin| pin.state.is_some()));
}

#[test]
fn compiler_identity_hashes_sysroot_codegen_backends() {
    let directory = tempfile::tempdir().unwrap();
    let bin = directory.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let rustc = bin.join("rustc");
    std::fs::write(&rustc, "compiler").unwrap();
    let rustlib = directory.path().join("lib/rustlib");
    let backends = rustlib.join("aarch64-apple-darwin/codegen-backends");
    // Another target's backends are never loaded, so they stay out.
    let other = rustlib.join("x86_64-pc-windows-msvc/codegen-backends");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("librustc_codegen_other.dll"), "unused").unwrap();
    let probe = || codegen_backends(rustc.as_os_str(), "aarch64-apple-darwin").unwrap();

    let (absent, identity) = probe();
    assert!(identity.is_empty());
    assert_eq!(absent.len(), 1);
    assert!(absent[0].state.is_none());

    std::fs::create_dir_all(&backends).unwrap();
    let library = backends.join("librustc_codegen_cranelift-1.99.0-nightly.dylib");
    std::fs::write(&library, "backend one").unwrap();
    assert!(!absent[0].holds());
    let (pins, first) = probe();
    assert!(
        first.contains("mbx-codegen-backend: \"librustc_codegen_cranelift-1.99.0-nightly.dylib\" ")
    );
    assert_eq!(
        pins.iter().map(|pin| pin.path.clone()).collect::<Vec<_>>(),
        vec![backends.clone(), library.clone()]
    );

    // A new length: Windows can keep the write time of an immediate rewrite.
    std::fs::write(&library, "backend 2").unwrap();
    assert_ne!(probe().1, first);
    assert!(!pins[1].holds());

    #[cfg(unix)]
    {
        let store = directory.path().join("store/librustc_codegen_gcc.so");
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        std::fs::write(&store, "linked backend").unwrap();
        std::os::unix::fs::symlink(&store, backends.join("librustc_codegen_gcc.so")).unwrap();
        std::os::unix::fs::symlink("missing", backends.join("librustc_codegen_gone.so")).unwrap();
        let (_, linked) = probe();
        assert!(linked.contains("mbx-codegen-backend: \"librustc_codegen_gcc.so\" "));
        assert!(!linked.contains("librustc_codegen_gone.so"));
    }
}

/// `RUSTC_BOOTSTRAP` enters the key only when set, so builds that never set
/// it keep their existing keys.
#[test]
fn compiler_environment_keys_only_what_is_set() {
    assert!(compiler_environment(&[], |_| None).is_empty());
    assert_eq!(
        compiler_environment(&[], |name| (name == "RUSTC_BOOTSTRAP").then(|| "1".into())),
        BTreeMap::from([("RUSTC_BOOTSTRAP".into(), Some("1".into()))])
    );
}

/// rustc writes the deployment target into every object, so the variable the
/// target reads is part of the key, and the others, which rustc ignores for
/// that target, are not.
#[test]
fn compiler_environment_keys_the_deployment_target_the_target_reads() {
    let set = |name: &str| match name {
        "IPHONEOS_DEPLOYMENT_TARGET" => Some("16.0".to_owned()),
        "MACOSX_DEPLOYMENT_TARGET" => Some("12.0".to_owned()),
        _ => None,
    };
    assert_eq!(
        compiler_environment(&["IPHONEOS_DEPLOYMENT_TARGET"], set),
        BTreeMap::from([("IPHONEOS_DEPLOYMENT_TARGET".into(), Some("16.0".into()))])
    );
    assert_eq!(
        compiler_environment(&["MACOSX_DEPLOYMENT_TARGET"], set),
        BTreeMap::from([("MACOSX_DEPLOYMENT_TARGET".into(), Some("12.0".into()))])
    );
    assert!(compiler_environment(&[], set).is_empty());
}

/// A result stored before deployment targets were keyed may have been built
/// with any value. An unset variable is therefore recorded as unset, which
/// gives the compilation a key no such result has.
#[test]
fn compiler_environment_records_an_unset_deployment_target() {
    assert_eq!(
        compiler_environment(&["MACOSX_DEPLOYMENT_TARGET"], |_| None),
        BTreeMap::from([("MACOSX_DEPLOYMENT_TARGET".into(), None)])
    );
    assert_ne!(
        compiler_environment(&["MACOSX_DEPLOYMENT_TARGET"], |_| None),
        compiler_environment(&[], |_| None)
    );
}

#[test]
fn action_diagnostics_name_key_parts_without_retaining_their_values() {
    let bytes = br#"{"adapter_version":1,"arguments":["--crate-name=example","--codegen=metadata=unit-a","--codegen=opt-level=2","--cfg=feature=\"secret-feature\""],"compiler":{"host":"host","rustc_version":"version","toolchain":"toolchain"},"environment":{"SECRET":"do-not-record"},"inputs":[{"digest":{"algorithm":"blake3","hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","size":7},"path":"${workspace}/src/lib.rs"}],"kind":"rustc","version":1}"#.to_vec();
    let diagnostic = action_diagnostic(
        &RustcAction {
            digest: CacheDigest::blake3(&bytes),
            bytes,
        },
        "${workspace}/src/lib.rs",
    )
    .unwrap();

    assert!(diagnostic.components.contains_key("compiler toolchain"));
    assert!(diagnostic.components.contains_key("compilation unit"));
    assert!(
        diagnostic
            .components
            .contains_key("argument --codegen opt-level")
    );
    assert!(diagnostic.components.contains_key("environment SECRET"));
    assert!(diagnostic.inputs.contains_key("${workspace}/src/lib.rs"));
    let recorded = serde_json::to_string(&diagnostic).unwrap();
    assert!(!recorded.contains("do-not-record"));
    assert!(!recorded.contains("secret-feature"));
}

#[test]
fn cargo_metadata_changes_are_diffs_within_one_compilation_unit() {
    let action = |metadata: &str| {
        let bytes = format!(
            r#"{{"adapter_version":1,"arguments":["--crate-name=example","--crate-type=lib","--codegen=metadata={metadata}"],"compiler":{{"host":"host","rustc_version":"version","toolchain":"toolchain"}},"environment":{{}},"inputs":[],"kind":"rustc","version":1}}"#
        )
        .into_bytes();
        action_diagnostic(
            &RustcAction {
                digest: CacheDigest::blake3(&bytes),
                bytes,
            },
            "${workspace}/src/lib.rs",
        )
        .unwrap()
    };

    let previous = action("old");
    let current = action("new");
    assert_eq!(
        previous.components["compilation unit"],
        current.components["compilation unit"]
    );
    assert_ne!(
        previous.components["argument --codegen metadata"],
        current.components["argument --codegen metadata"]
    );
}
use crate::materialize::{apply_file_mode, make_owner_writable, stage_verified_cached_output_with};
use std::sync::{Arc, Mutex};

/// A forwarding destination a test can read back after the compiler exits.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Sink {
    fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A destination that stops accepting bytes after the first line.
struct ClosedAfterOneLine {
    seen: Sink,
    lines: usize,
}

impl Write for ClosedAfterOneLine {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.lines >= 1 {
            return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        }
        self.lines += 1;
        self.seen.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn forwarded_lines_are_the_captured_bytes() {
    let mut sink = Sink::default();
    let captured = forward_stream(&b"one\ntwo\n\nthree"[..], &mut sink).unwrap();
    assert_eq!(captured, b"one\ntwo\n\nthree");
    assert_eq!(
        sink.bytes(),
        captured,
        "a final line without a newline is forwarded too"
    );
    assert!(forward_stream(&b""[..], &mut sink).unwrap().is_empty());
}

/// rustc prints the placeholder it was told to remap to; Cargo and tools such
/// as trybuild need the real path, in what is forwarded and what is returned.
#[test]
fn forwarded_diagnostics_name_real_paths_not_placeholders() {
    let mappings = [PathMapping::new(
        "/work/target/debug/build/x/out",
        "out_dir",
    )];
    let mut sink = Sink::default();
    let captured = forward_stream_mapped(
        &b"{\"file_name\":\"${out_dir}/gen.rs\"}\n --> ${out_dir}/gen.rs:1:29"[..],
        &mut sink,
        &mappings,
    )
    .unwrap();
    let expected = &b"{\"file_name\":\"/work/target/debug/build/x/out/gen.rs\"}\n --> /work/target/debug/build/x/out/gen.rs:1:29"[..];
    assert_eq!(captured, expected);
    assert_eq!(sink.bytes(), expected);
}

/// A Windows root or a quote in a path must not break a JSON diagnostic.
#[test]
fn json_diagnostics_stay_valid_with_windows_and_quoted_roots() {
    for root in ["C:\\work\\target\\out", "/work/\"odd\"/out"] {
        let mappings = [PathMapping::new(root, "out_dir")];
        let mut sink = Sink::default();
        let captured = forward_stream_mapped(
            &b"{\"file_name\":\"${out_dir}/gen.rs\"}\n --> ${out_dir}/gen.rs\n"[..],
            &mut sink,
            &mappings,
        )
        .unwrap();
        let text = String::from_utf8(captured).unwrap();
        let (json, plain) = text.split_once('\n').unwrap();
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(value["file_name"], format!("{root}/gen.rs"));
        assert_eq!(plain, format!(" --> {root}/gen.rs\n"));
    }
}
#[test]
fn a_closed_forwarding_destination_still_drains_the_compiler() {
    let seen = Sink::default();
    let sink = ClosedAfterOneLine {
        seen: seen.clone(),
        lines: 0,
    };
    let captured = forward_stream(&b"first\nsecond\nthird\n"[..], sink).unwrap();
    assert_eq!(captured, b"first\nsecond\nthird\n");
    assert_eq!(seen.bytes(), b"first\n");
}

/// Both streams of a real child, interleaved, with a partial final line on
/// each: what Cargo receives is byte for byte what the cache entry keeps.
#[cfg(unix)]
#[test]
fn a_forwarded_compiler_run_captures_what_it_forwards() {
    let script = concat!(
        "printf 'out one\\n'; ",
        "printf '{\"$message_type\":\"artifact\",\"emit\":\"metadata\"}\\n' >&2; ",
        "printf 'out two\\n'; ",
        "printf 'warning: x\\n' >&2; ",
        "printf 'tail without newline'; ",
        "printf 'err tail' >&2; ",
        "exit 3"
    );
    let mut command = Command::new("sh");
    command.arg("-c").arg(script);
    let stdout_sink = Sink::default();
    let stderr_sink = Sink::default();
    let output = run_compiler_forwarding(
        &mut command,
        stdout_sink.clone(),
        stderr_sink.clone(),
        None,
        &[],
    )
    .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(
        output.stdout, b"out one\nout two\ntail without newline",
        "standard output is captured whole"
    );
    assert_eq!(
        output.stderr,
        b"{\"$message_type\":\"artifact\",\"emit\":\"metadata\"}\nwarning: x\nerr tail",
        "standard error is captured whole"
    );
    assert_eq!(stdout_sink.bytes(), output.stdout);
    assert_eq!(stderr_sink.bytes(), output.stderr);
    // The plain path returns the same thing Cargo would have seen at the end.
    let mut command = Command::new("sh");
    command.arg("-c").arg(script);
    let held = run_compiler(&mut command, false, false, &[]).unwrap();
    assert_eq!(held.stdout, output.stdout);
    assert_eq!(held.stderr, output.stderr);
    assert_eq!(held.status.code(), Some(3));
}

/// A line is handed on as soon as it is complete, not once the process exits:
/// the child prints its notification, then waits for a file the test creates
/// only after the line has been seen.
#[cfg(unix)]
#[test]
fn a_notification_is_forwarded_before_the_compiler_exits() {
    let root = tempfile::tempdir().unwrap();
    let release = root.path().join("release");
    let mut command = Command::new("sh");
    command.arg("-c").arg(format!(
        "printf 'metadata ready\\n' >&2; while [ ! -e '{}' ]; do sleep 0.02; done; printf 'done\\n' >&2",
        release.display()
    ));
    struct Releasing {
        seen: Sink,
        release: PathBuf,
    }
    impl Write for Releasing {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let written = self.seen.write(buf)?;
            if self.seen.bytes() == b"metadata ready\n" {
                std::fs::write(&self.release, b"").unwrap();
            }
            Ok(written)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let seen = Sink::default();
    let sink = Releasing {
        seen: seen.clone(),
        release,
    };
    // Bounded: if forwarding regressed, the child would wait for a file
    // nobody creates. The worker is released and the test fails instead.
    let (done, finished) = std::sync::mpsc::channel();
    let release_on_timeout = root.path().join("release");
    let worker = std::thread::spawn(move || {
        let output = run_compiler_forwarding(&mut command, Sink::default(), sink, None, &[]);
        let _ = done.send(());
        output
    });
    if finished
        .recv_timeout(std::time::Duration::from_secs(30))
        .is_err()
    {
        std::fs::write(&release_on_timeout, b"").unwrap();
        let _ = worker.join();
        panic!("the notification was not forwarded while the compiler was still running");
    }
    let output = worker.join().unwrap().unwrap();
    assert!(
        output.status.success(),
        "the child only exits once its first line was forwarded"
    );
    assert_eq!(output.stderr, b"metadata ready\ndone\n");
    assert_eq!(seen.bytes(), output.stderr);
}

fn churn(sources: &str, streak: u32) -> ChurnState {
    ChurnState {
        version: CHURN_STATE_VERSION,
        sources: CacheDigest::blake3(sources.as_bytes()).key(),
        streak,
        dep_info: None,
        restored: None,
    }
}

/// Cargo empties a unit's output directory before recompiling it, so the
/// dep-info kept in the record has to survive the rewrite that follows every
/// compilation.
#[test]
fn rewriting_a_churn_record_keeps_the_dep_info_it_carries() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("unit.json");
    let mut state = churn("before", 1);
    state.dep_info = Some("out/p: src/main.rs\n".to_owned());
    std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();

    write_churn_state(&path, &CacheDigest::blake3(b"after"), 1, None, None).unwrap();

    let rewritten = read_churn_state(&path).unwrap();
    assert_eq!(rewritten.dep_info.as_deref(), Some("out/p: src/main.rs\n"));
    assert_ne!(rewritten.sources, state.sources);
}

#[test]
fn recording_an_edit_replaces_the_dep_info_alongside_its_source_digest() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("unit.json");
    let sources = CacheDigest::blake3(b"changed");
    let plan = LearnedPlan {
        record: Some((path.clone(), sources.clone())),
        streak: 2,
        ..Default::default()
    };
    let dep_info = "out/p: src/main.rs src/added.rs\n";
    assert!(plan.record_compiled(Some(dep_info.into())));
    let state = read_churn_state(&path).unwrap();
    assert_eq!(state.sources, sources.key());
    assert_eq!(state.streak, 2);
    assert_eq!(state.dep_info.as_deref(), Some(dep_info));
    assert!(!plan.record_compiled(None));
    assert_eq!(read_churn_state(&path).unwrap().dep_info, state.dep_info);
}

#[test]
fn only_a_units_own_build_directory_is_an_output_directory() {
    assert!(is_unit_output_directory(Path::new(
        "/t/debug/build/p/0123456789abcdef/out"
    )));
    assert!(!is_unit_output_directory(Path::new("/t/debug/deps")));
    assert!(!is_unit_output_directory(Path::new(
        "/t/debug/build/p/0123456789abcdef/fingerprint"
    )));
}

/// The streak is what separates a crate someone is editing from one that merely
/// lost its result, and it only counts while that crate's own sources move.
#[test]
fn only_a_run_of_changed_sources_earns_incremental_state() {
    let now = CacheDigest::blake3(b"current sources");

    // Nothing recorded here yet: a first compilation in a checkout is not
    // evidence of anything, and neither is a wiped target directory.
    assert_eq!(
        learned_plan(None, &now, true, HOT_STREAK_THRESHOLD).streak,
        0
    );

    // Recorded against the sources this compilation already has, so nobody
    // edited it -- something else lost the result, and recompiling normally
    // restores it for everyone.
    let unchanged = churn("current sources", HOT_STREAK_THRESHOLD);
    let plan = learned_plan(Some(&unchanged), &now, true, HOT_STREAK_THRESHOLD);
    assert_eq!(plan.streak, 0);
    assert!(!plan.hot);

    // Changed sources climb the streak, and only its last step is hot.
    for previous in 0..HOT_STREAK_THRESHOLD - 1 {
        let recorded = churn("older sources", previous);
        let plan = learned_plan(Some(&recorded), &now, true, HOT_STREAK_THRESHOLD);
        assert_eq!(plan.streak, previous + 1);
        assert!(!plan.hot);
    }
    let recorded = churn("older sources", HOT_STREAK_THRESHOLD - 1);
    assert!(learned_plan(Some(&recorded), &now, true, HOT_STREAK_THRESHOLD).hot);

    // The streak is a state rather than a tally, so it stops at the threshold.
    let saturated = churn("older sources", HOT_STREAK_THRESHOLD);
    assert_eq!(
        learned_plan(Some(&saturated), &now, true, HOT_STREAK_THRESHOLD).streak,
        HOT_STREAK_THRESHOLD
    );

    // Disabled, the streak is still tracked so that enabling it later works.
    let plan = learned_plan(Some(&saturated), &now, false, HOT_STREAK_THRESHOLD);
    assert_eq!(plan.streak, HOT_STREAK_THRESHOLD);
    assert!(!plan.hot);
}

#[test]
fn one_changed_workspace_source_is_hot() {
    let now = CacheDigest::blake3(b"current sources");
    let recorded = churn("older sources", 0);

    let plan = learned_plan(Some(&recorded), &now, true, WORKSPACE_HOT_STREAK_THRESHOLD);

    assert_eq!(plan.streak, 1);
    assert!(plan.hot);
}

/// A marker names the artifact it was written for and is withdrawn before the
/// artifact is replaced, so only what a hot compilation wrote reads as private.
#[test]
fn private_artifacts_are_recognized_only_while_marked() {
    let root = tempfile::tempdir().unwrap();
    let deps = root.path().join("target/debug/deps");
    let outputs = RustcOutputs {
        directory: deps.clone(),
        files: vec![deps.join("libbase-1.rlib"), deps.join("libbase-1.rmeta")],
        dep_info: deps.join("base-1.d"),
    };
    let links = vec![
        root.path().join("above/src/lib.rs"),
        deps.join("libbase-1.rmeta"),
    ];
    assert!(!links_private_artifact_in(root.path(), &links));

    record_private_artifacts(root.path(), &outputs, "base").unwrap();
    assert!(links_private_artifact_in(root.path(), &links));
    assert_eq!(
        private_artifact_inputs_in(root.path(), &links).1,
        vec!["base"]
    );
    let marker_path = private_artifact_path(root.path(), &deps.join("libbase-1.rmeta")).unwrap();
    let mut old: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("producer");
    std::fs::write(&marker_path, serde_json::to_vec(&old).unwrap()).unwrap();
    assert_eq!(
        private_artifact_inputs_in(root.path(), &links),
        (true, vec![], None)
    );
    assert!(
        !links_private_artifact_in(root.path(), &[deps.join("libother-1.rlib")]),
        "a marker must not vouch for an artifact it was not written for"
    );

    forget_private_artifacts(root.path(), &outputs);
    assert!(!links_private_artifact_in(root.path(), &links));
    forget_private_artifacts(root.path(), &outputs);
}

/// The record belongs to one checkout, so a sibling worktree that cannot read
/// it simply starts over rather than inheriting somebody else's edit loop.
#[test]
fn an_unreadable_record_is_no_record() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state.json");
    let sources = CacheDigest::blake3(b"sources");

    write_churn_state(&path, &sources, 2, None, None).unwrap();
    assert_eq!(read_churn_state(&path).unwrap().streak, 2);

    std::fs::write(&path, br#"{"version":99,"sources":"x","streak":3}"#).unwrap();
    assert!(read_churn_state(&path).is_none());

    std::fs::write(&path, b"not json").unwrap();
    assert!(read_churn_state(&path).is_none());
}

#[test]
fn compiler_timing_survives_a_changed_action_key() {
    let invocation = CacheDigest::blake3(b"invocation");
    let timing = RustcInputPrediction {
        version: 6,
        inputs: Vec::new(),
        environment: Vec::new(),
        compiler_duration_ns: 42,
        compiler_cpu_ns: 99,
        crate_name: "demo".into(),
        prefetch_group: "1111111111111111".into(),
    };
    let prediction = ActionPrediction {
        invocation: invocation.clone(),
        action: CacheDigest::blake3(b"old action"),
        adapter: "rustc".into(),
        payload: String::from_utf8(canonical_json(&timing).unwrap()).unwrap(),
    };

    let decoded = decode_prediction_timing(&prediction, &invocation).unwrap();
    assert_eq!(decoded.cpu_ns, 99);
    assert_eq!(decoded.crate_name, "demo");
    assert_eq!(decoded.duration_ns, 42);
}

#[test]
fn a_restored_older_prediction_is_re_recorded_with_its_prefetch_group() {
    let invocation = RustcInvocation::parse(&[
        "--crate-name".into(),
        "demo".into(),
        "src/lib.rs".into(),
        "--crate-type".into(),
        "lib".into(),
        "--emit=dep-info,metadata,link".into(),
        "-C".into(),
        "opt-level=3".into(),
        "--out-dir".into(),
        "/work/target/release/deps".into(),
    ])
    .unwrap();
    let restored = RustcInputPrediction {
        version: 4,
        inputs: vec!["${workspace}/src/lib.rs".into()],
        environment: vec!["OUT_DIR".into()],
        compiler_duration_ns: 42,
        compiler_cpu_ns: 0,
        crate_name: "demo".into(),
        prefetch_group: String::new(),
    };

    let payload = grouped_prediction_payload(&restored, &invocation).unwrap();
    let grouped: RustcInputPrediction = serde_json::from_str(&payload).unwrap();
    assert_eq!(
        grouped,
        RustcInputPrediction {
            version: mbx_cache_rustc::PREDICTION_VERSION,
            prefetch_group: invocation.prefetch_group(),
            ..restored.clone()
        }
    );

    // A prediction that already names its group is re-recorded exactly as it
    // was restored.
    assert_eq!(grouped_prediction_payload(&grouped, &invocation), None);

    // Versions 2 and 3, which encode inputs uncompacted, convert as well.
    for version in [2, 3] {
        let older = RustcInputPrediction {
            version,
            ..restored.clone()
        };
        let payload = grouped_prediction_payload(&older, &invocation).unwrap();
        let grouped: RustcInputPrediction = serde_json::from_str(&payload).unwrap();
        assert_eq!(grouped.version, mbx_cache_rustc::PREDICTION_VERSION);
        assert_eq!(grouped.prefetch_group, invocation.prefetch_group());
        assert_eq!(grouped.inputs, restored.inputs);
    }

    // Version 2 read a native-directory entry as a plain path; version 3 gave
    // that prefix a meaning, so such a prediction stays as it was.
    let ambiguous = RustcInputPrediction {
        version: 2,
        inputs: vec!["@native-directory:${workspace}/native".into()],
        ..restored
    };
    assert_eq!(grouped_prediction_payload(&ambiguous, &invocation), None);
}

#[test]
fn prediction_v1_does_not_supply_timing() {
    let invocation = CacheDigest::blake3(b"invocation");
    let timing = RustcInputPrediction {
        version: 1,
        inputs: Vec::new(),
        environment: Vec::new(),
        compiler_duration_ns: 42,
        compiler_cpu_ns: 0,
        crate_name: "demo".into(),
        prefetch_group: String::new(),
    };
    let prediction = ActionPrediction {
        invocation: invocation.clone(),
        action: CacheDigest::blake3(b"old action"),
        adapter: "rustc".into(),
        payload: String::from_utf8(canonical_json(&timing).unwrap()).unwrap(),
    };

    assert!(decode_prediction_timing(&prediction, &invocation).is_err());
}

fn staged_outputs(root: &Path, entries: Vec<(&[u8], PathBuf)>) -> StagedOutputs {
    let directory = tempfile::tempdir_in(root).unwrap();
    let files = entries
        .into_iter()
        .enumerate()
        .map(|(index, (contents, destination))| {
            let path = directory.path().join(format!("output-{index}"));
            std::fs::write(&path, contents).unwrap();
            (
                tempfile::TempPath::try_from_path(path).unwrap(),
                destination,
            )
        })
        .collect();
    StagedOutputs { directory, files }
}

fn test_outputs(root: &Path) -> RustcOutputs {
    let directory = root.join("out");
    RustcOutputs {
        files: vec![directory.join("libdemo.rlib")],
        dep_info: directory.join("demo.d"),
        directory,
    }
}

fn test_file(name: &str) -> CacheFileNode {
    CacheFileNode {
        digest: CacheDigest::blake3(b"artifact"),
        executable: false,
        mode: if cfg!(unix) { 0o644 } else { 0 },
        name: name.into(),
    }
}

fn test_directory(files: Vec<CacheFileNode>) -> CacheDirectory {
    CacheDirectory {
        directories: Vec::new(),
        files,
        symlinks: Vec::new(),
        version: 1,
    }
}

fn test_output_directory(file: CacheFileNode) -> CacheDirectory {
    test_directory(vec![file, test_file("demo.d")])
}

#[test]
fn parses_verbose_rustc_identity() {
    let verbose = "rustc 1.97.0 (abc 2026-08-01)\n\
                       binary: rustc\n\
                       commit-hash: abc\n\
                       commit-date: 2026-08-01\n\
                       host: x86_64-unknown-linux-gnu\n\
                       release: 1.97.0\n\
                       LLVM version: 22.0.0\n";
    assert_eq!(identity_field(verbose, "release").unwrap(), "1.97.0");
    assert_eq!(
        identity_field(verbose, "host").unwrap(),
        "x86_64-unknown-linux-gnu"
    );
}

#[test]
fn mappings_do_not_duplicate_home_placeholders() {
    let directory = tempfile::tempdir().unwrap();
    let mappings = path_mappings(directory.path(), None, None);
    let placeholders = mappings
        .iter()
        .map(|mapping| &mapping.placeholder)
        .collect::<BTreeSet<_>>();
    assert_eq!(placeholders.len(), mappings.len());
}

#[test]
fn standalone_workspace_mapping_wins_beneath_home() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let workspace = home.join("src/project");
    let mappings = path_mappings_with_env(&workspace, None, None, |name| match name {
        "HOME" => Some(home.as_os_str().to_owned()),
        _ => None,
    });

    assert!(
        mappings
            .iter()
            .any(|mapping| { mapping.placeholder == "workspace" && mapping.root == workspace })
    );
    assert!(
        mappings
            .iter()
            .any(|mapping| mapping.placeholder == "home" && mapping.root == home)
    );
}

#[test]
fn standalone_workspace_mapping_uses_the_outer_workspace_for_members() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    let member = workspace.join("crates/widget");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(workspace.join("Cargo.lock"), "").unwrap();
    std::fs::write(member.join("Cargo.toml"), "[package]\nname = \"widget\"\n").unwrap();

    let mappings = path_mappings_with_env(&member, None, None, |_| None);

    assert!(
        mappings
            .iter()
            .any(|mapping| { mapping.placeholder == "workspace" && mapping.root == workspace })
    );
}

#[test]
fn standalone_registry_mapping_uses_the_default_cargo_home() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let dependency = home.join(".cargo/registry/src/index/widget-1.0.0");
    std::fs::create_dir_all(&dependency).unwrap();
    std::fs::write(
        dependency.join("Cargo.toml"),
        "[package]\nname = \"widget\"\n",
    )
    .unwrap();

    let mappings = path_mappings_with_env(&dependency, None, None, |name| match name {
        "HOME" => Some(home.as_os_str().to_owned()),
        _ => None,
    });

    assert!(mappings.iter().any(|mapping| {
        mapping.placeholder == "cargo_home" && mapping.root == home.join(".cargo")
    }));
    assert!(mappings.iter().any(|mapping| {
        mapping.placeholder == "cargo_registry" && mapping.root == home.join(".cargo/registry")
    }));
    assert!(
        !mappings
            .iter()
            .any(|mapping| mapping.placeholder == "workspace")
    );
}

#[cfg(unix)]
#[test]
fn target_mapping_matches_the_spelling_of_the_output_directory() {
    let dir = tempfile::tempdir().unwrap();
    let physical = dir.path().canonicalize().unwrap().join("managed");
    std::fs::create_dir(&physical).unwrap();
    let logical = dir.path().join("target");
    std::os::unix::fs::symlink(&physical, &logical).unwrap();
    for (output, expected) in [
        (None, &logical),
        (Some(logical.join("debug/deps")), &logical),
        (Some(physical.join("debug/deps")), &physical),
    ] {
        let mappings = path_mappings_with_env(dir.path(), output.as_deref(), None, |name| {
            (name == session::TARGET_DIR_ENV).then(|| logical.clone().into_os_string())
        });
        assert!(
            mappings
                .iter()
                .any(|m| m.placeholder == "target" && m.root == *expected)
        );
    }
}

/// Session mappings for a compilation of `manifest_dir`, with `home` as home.
fn session_mappings(
    workspace: &Path,
    home: &Path,
    manifest_dir: &Path,
    working_dir: &Path,
) -> Vec<PathMapping> {
    PathMapping::ordered(&path_mappings_with_env(
        working_dir,
        None,
        None,
        |name| match name {
            "HOME" => Some(home.as_os_str().to_owned()),
            "CARGO_MANIFEST_DIR" => Some(manifest_dir.as_os_str().to_owned()),
            session::WORKSPACE_ROOT_ENV => Some(workspace.as_os_str().to_owned()),
            _ => None,
        },
    ))
}

#[test]
fn path_dependency_outside_the_workspace_and_home_maps_to_its_package() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let workspace = directory.path().join("checkout/app");
    let dependency = directory.path().join("checkout/dep");
    std::fs::create_dir_all(dependency.join("src")).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(dependency.join("src/lib.rs"), "").unwrap();

    let mappings = session_mappings(&workspace, &home, &dependency, &dependency);

    assert_eq!(
        normalize_mapped_path(&dependency.join("src/lib.rs"), &dependency, &mappings).unwrap(),
        "${package}/src/lib.rs"
    );
}

#[test]
fn path_dependency_below_home_maps_to_its_package() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let workspace = home.join("src/app");
    let dependency = home.join("src/dep");
    std::fs::create_dir_all(dependency.join("src")).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(dependency.join("src/lib.rs"), "").unwrap();

    let mappings = session_mappings(&workspace, &home, &dependency, &dependency);

    assert_eq!(
        normalize_mapped_path(&dependency.join("src/lib.rs"), &dependency, &mappings).unwrap(),
        "${package}/src/lib.rs"
    );
    assert_eq!(
        normalize_mapped_path(&home.join("notes.txt"), &dependency, &mappings).unwrap(),
        "${home}/notes.txt"
    );
}

#[test]
fn workspace_members_and_registry_crates_keep_their_roots() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let workspace = directory.path().join("app");
    let member = workspace.join("crates/widget");
    let registry = home.join(".cargo/registry/src/index/widget-1.0.0");

    for manifest_dir in [&member, &registry] {
        let mappings = session_mappings(&workspace, &home, manifest_dir, manifest_dir);
        assert!(
            !mappings
                .iter()
                .any(|mapping| mapping.placeholder == "package"),
            "{}",
            manifest_dir.display()
        );
    }
}

#[cfg(unix)]
#[test]
fn cargo_registry_mapping_follows_a_child_symlink() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let cargo_home = directory.path().join("cargo-home");
    let physical_registry = directory.path().join("host-cargo-registry");
    std::fs::create_dir_all(&cargo_home).unwrap();
    std::fs::create_dir_all(&physical_registry).unwrap();
    symlink(&physical_registry, cargo_home.join("registry")).unwrap();
    let source = physical_registry.join("src/index/widget-1.0.0/src/lib.rs");

    let mappings = PathMapping::ordered(&path_mappings_with_env(
        directory.path(),
        None,
        None,
        |name| match name {
            "CARGO_HOME" => Some(cargo_home.as_os_str().to_owned()),
            _ => None,
        },
    ));

    assert_eq!(
        normalize_mapped_path(&source, directory.path(), &mappings).unwrap(),
        "${cargo_registry}/src/index/widget-1.0.0/src/lib.rs"
    );
}

#[test]
fn standalone_target_mapping_covers_the_profile_tree() {
    assert_eq!(
        standalone_target_root(Path::new("/tmp/target/debug/deps"), None),
        Path::new("/tmp/target")
    );
    assert_eq!(
        standalone_target_root(
            Path::new("/tmp/target/x86_64-unknown-linux-gnu/release/deps"),
            Some("x86_64-unknown-linux-gnu"),
        ),
        Path::new("/tmp/target")
    );
    assert_eq!(
        standalone_target_root(
            Path::new("/tmp/target/custom/release/deps"),
            Some("/tmp/targets/custom.json"),
        ),
        Path::new("/tmp/target")
    );
    // Cargo 1.100 gives every unit its own directory below `build/`.
    assert_eq!(
        standalone_target_root(
            Path::new("/tmp/target/debug/build/widget/0123456789abcdef/out"),
            None,
        ),
        Path::new("/tmp/target")
    );
    assert_eq!(
        standalone_target_root(
            Path::new(
                "/tmp/target/x86_64-unknown-linux-gnu/debug/build/widget/0123456789abcdef/out"
            ),
            Some("x86_64-unknown-linux-gnu"),
        ),
        Path::new("/tmp/target")
    );
    // A pre-1.100 build script's OUT_DIR is not a unit output directory.
    assert_eq!(
        standalone_target_root(
            Path::new("/tmp/target/debug/build/widget-0123456789abcdef/out"),
            None,
        ),
        Path::new("/tmp/target/debug/build/widget-0123456789abcdef/out")
    );
}

#[test]
fn a_units_profile_directory_is_its_own_placeholder() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("target");
    let key = |output: &Path, target_name: Option<&str>| {
        let mappings = PathMapping::ordered(&path_mappings_with_env(
            directory.path(),
            Some(output),
            target_name,
            |name| match name {
                crate::session::TARGET_DIR_ENV => Some(target.as_os_str().to_owned()),
                _ => None,
            },
        ));
        normalize_mapped_path(&output.join("libwidget.rlib"), directory.path(), &mappings).unwrap()
    };

    assert_eq!(
        key(&target.join("debug/deps"), None),
        key(&target.join("alt/deps"), None)
    );
    assert_eq!(
        key(&target.join("alt/deps"), None),
        "${profile}/deps/libwidget.rlib"
    );
    // The `--target` layout nests the profile beneath the triple.
    let triple = "x86_64-unknown-linux-gnu";
    assert_eq!(
        key(&target.join(triple).join("debug/deps"), Some(triple)),
        key(&target.join(triple).join("alt/deps"), Some(triple))
    );
    // Host artifacts beside the triple directory are keyed the same way.
    let mappings = PathMapping::ordered(&path_mappings_with_env(
        directory.path(),
        Some(&target.join(triple).join("alt/deps")),
        Some(triple),
        |name| match name {
            crate::session::TARGET_DIR_ENV => Some(target.as_os_str().to_owned()),
            _ => None,
        },
    ));
    assert_eq!(
        normalize_mapped_path(
            &target.join("alt/deps/libmacro.so"),
            directory.path(),
            &mappings
        )
        .unwrap(),
        "${host_profile}/deps/libmacro.so"
    );
    // A directory outside Cargo's layout keeps naming itself under the target.
    assert_eq!(
        key(&target.join("doc"), None),
        "${target}/doc/libwidget.rlib"
    );
}

#[test]
fn validates_exact_rustc_output_set() {
    let root = tempfile::tempdir().unwrap();
    let outputs = test_outputs(root.path());
    let files =
        validated_outputs(test_output_directory(test_file("libdemo.rlib")), &outputs).unwrap();

    assert_eq!(files.len(), 2);
    assert!(files.iter().any(|(_, path)| path == &outputs.files[0]));
    assert!(files.iter().any(|(_, path)| path == &outputs.dep_info));
}

#[test]
fn split_dwarf_only_accepts_unique_sidecars_for_the_linked_unit() {
    let root = tempfile::tempdir().unwrap();
    let mut outputs = test_outputs(root.path());
    outputs.files = vec![outputs.directory.join("demo-abc123")];
    let mut file = test_file("demo-abc123");
    file.executable = true;
    let mut directory = test_output_directory(file);
    assert!(validated_outputs_with_dwarf(directory.clone(), &outputs, true).is_err());
    let valid = "demo-abc123.demo.0123456789abcdef-cgu.0.rcgu.dwo";
    for other in [
        "../demo-abc123.demo.rcgu.dwo",
        "demo-abc123../outside.rcgu.dwo",
        "other-abc123.demo.rcgu.dwo",
        "demo-abc123..rcgu.dwo",
    ] {
        let mut invalid = directory.clone();
        invalid.files.push(test_file(other));
        invalid.files.push(test_file(valid));
        assert!(validated_outputs_with_dwarf(invalid, &outputs, true).is_err());
    }
    directory.files.push(test_file(valid));
    assert!(validated_outputs(directory.clone(), &outputs).is_err());
    assert!(validated_outputs_with_dwarf(directory.clone(), &outputs, true).is_ok());
    directory.files.push(test_file(valid));
    assert!(validated_outputs_with_dwarf(directory, &outputs, true).is_err());
}

#[test]
fn rejects_cached_output_path_traversal() {
    let root = tempfile::tempdir().unwrap();
    let outputs = test_outputs(root.path());
    assert!(
        validated_outputs(
            test_output_directory(test_file("../libdemo.rlib")),
            &outputs,
        )
        .is_err()
    );
}

#[test]
fn rejects_executable_rustc_outputs() {
    let root = tempfile::tempdir().unwrap();
    let outputs = test_outputs(root.path());
    let mut file = test_file("libdemo.rlib");
    file.executable = true;
    assert!(validated_outputs(test_output_directory(file), &outputs).is_err());
}

#[test]
fn accepts_wasm_executable_rustc_outputs() {
    let root = tempfile::tempdir().unwrap();
    let mut outputs = test_outputs(root.path());
    outputs.files = vec![outputs.directory.join("demo.wasm")];
    let mut file = test_file("demo.wasm");
    file.executable = true;

    assert!(validated_outputs(test_output_directory(file), &outputs).is_ok());
}

/// A native program has no extension to recognize it by, so the contract has to
/// be what the invocation declared rather than what the name looks like.
#[test]
fn accepts_native_executable_rustc_outputs() {
    let root = tempfile::tempdir().unwrap();
    let mut outputs = test_outputs(root.path());
    outputs.files = vec![outputs.directory.join("demo-abc123")];
    let mut file = test_file("demo-abc123");
    file.executable = true;

    assert!(validated_outputs(test_output_directory(file), &outputs).is_ok());

    // A library artifact under the same roof is still not a program.
    outputs.files = vec![outputs.directory.join("libdemo.rlib")];
    let mut library = test_file("libdemo.rlib");
    library.executable = true;
    assert!(validated_outputs(test_output_directory(library), &outputs).is_err());
}

#[cfg(unix)]
#[test]
fn restores_declared_executable_permissions() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    std::fs::write(&source, b"wasm").unwrap();
    let node = CacheFileNode {
        digest: CacheDigest::blake3(b"wasm"),
        executable: true,
        mode: 0o644,
        name: "fixture.wasm".into(),
    };

    // Asked of the cloning path specifically: a restore that has to hard link
    // cannot give one destination a mode of its own, and keeps the object's
    // read-only one instead. That case is covered beside the link itself.
    let (staged, _) =
        stage_verified_cached_output_with(root.path(), 0, &source, &node, |source, destination| {
            std::fs::copy(source, destination).map(|_| ())
        })
        .unwrap();
    assert_eq!(
        std::fs::metadata(staged).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[test]
fn rejects_group_or_world_writable_rustc_outputs() {
    let root = tempfile::tempdir().unwrap();
    let outputs = test_outputs(root.path());
    let mut file = test_file("libdemo.rlib");
    file.mode = 0o666;
    assert!(validated_outputs(test_output_directory(file), &outputs).is_err());
}

#[cfg(unix)]
#[test]
fn publication_masks_unsafe_rustc_output_permissions() {
    use std::os::unix::fs::PermissionsExt as _;

    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o666))
        .unwrap();
    assert_eq!(file_mode(&file.as_file().metadata().unwrap()), 0o644);
}

#[test]
fn rolls_back_outputs_after_a_partial_persist() {
    let root = tempfile::tempdir().unwrap();
    let first_destination = root.path().join("first.rlib");
    let blocked_destination = root.path().join("blocked.rmeta");
    std::fs::create_dir(&blocked_destination).unwrap();
    let staged = staged_outputs(
        root.path(),
        vec![
            (b"first", first_destination.clone()),
            (b"second", blocked_destination.clone()),
        ],
    );

    assert!(persist_outputs(staged).is_err());
    assert!(!first_destination.exists());
    assert!(blocked_destination.is_dir());
}

#[test]
fn qualification_does_not_publish_cached_outputs() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("cached.rlib");
    let staged = staged_outputs(root.path(), vec![(b"cached", destination.clone())]);

    finalize_restored_outputs(staged, false).unwrap();

    assert!(!destination.exists());
}

/// Nothing a build does to a restored output can reach the object the cache
/// kept, whichever way the output got there. A clone and a copy are private
/// files that happen to have started as the object; a hard link is the object,
/// and is read-only precisely so that the write is refused instead.
#[test]
fn a_cloned_output_is_a_private_file_the_build_may_rewrite() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("cas-blob");
    std::fs::write(&source, b"artifact").unwrap();
    let staging = tempfile::tempdir_in(root.path()).unwrap();
    let node = test_file("artifact.rlib");

    let (output, _) = stage_verified_cached_output_with(
        staging.path(),
        0,
        &source,
        &node,
        |source, destination| std::fs::copy(source, destination).map(|_| ()),
    )
    .unwrap();
    std::fs::write(&output, b"modified").unwrap();

    assert_eq!(std::fs::read(source).unwrap(), b"artifact");
    assert_eq!(std::fs::read(output).unwrap(), b"modified");
}

#[cfg(unix)]
#[test]
fn a_linked_output_refuses_the_write_rather_than_sharing_it() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("cas-blob");
    std::fs::write(&source, b"artifact").unwrap();
    let staging = tempfile::tempdir_in(root.path()).unwrap();
    let node = test_file("artifact.rlib");

    let (output, materialization) =
        stage_verified_cached_output_with(staging.path(), 0, &source, &node, |_, _| {
            Err(std::io::ErrorKind::Unsupported.into())
        })
        .unwrap();

    assert_eq!(
        materialization,
        crate::materialize::Materialization::Hardlink
    );
    if write_permission_is_enforced(root.path()) {
        assert_eq!(
            std::fs::write(&output, b"modified").unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
    assert_eq!(std::fs::read(source).unwrap(), b"artifact");
    assert_eq!(std::fs::read(output).unwrap(), b"artifact");
}

/// Whether a read-only file actually refuses a write here.
///
/// Asked by doing one rather than by checking who is running: root ignores the
/// mode bits, and a suite run in a container as root would otherwise fail on
/// the one protection it cannot observe. What the read-only mode is *for* is
/// still asserted above wherever it is enforced.
#[cfg(unix)]
fn write_permission_is_enforced(directory: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    let probe = directory.join("write-permission-probe");
    if std::fs::write(&probe, b"probe").is_err() {
        return false;
    }
    if std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o444)).is_err() {
        return false;
    }
    let refused = std::fs::write(&probe, b"again").is_err();
    let _ = std::fs::remove_file(&probe);
    refused
}

/// Direct and build-script input mutations invalidate compiler results, while
/// cache-service failures leave the successful local outputs usable.
#[test]
fn only_compiler_input_mutations_invalidate_local_outputs() {
    let path = PathBuf::from("src/lib.rs");
    let identity = FileIdentity {
        path: path.clone(),
        len: 6,
        modified: SystemTime::UNIX_EPOCH,
        changed: Some((1, 2)),
        object: None,
    };
    let snapshot = FileSnapshot::from(identity);
    let snapshots = Ok(BTreeMap::from([(path.clone(), snapshot)]));
    let changed = jdx_err::Report::new(BypassReason::InputChanged(path.clone()))
        .wrap_err("publication failed");
    let overlapping = jdx_err::Report::new(BypassReason::InputModifiedDuringCompilation(path));

    assert!(compiler_input_was_modified(&changed, &snapshots));
    assert!(compiler_input_was_modified(
        &jdx_err::Report::new(BypassReason::BuildScriptInputsChanged(
            "target/debug/build/fixture/output".into()
        )),
        &snapshots
    ));
    // Windows moves the change time without a write, so it proves nothing there.
    assert_eq!(
        compiler_input_was_modified(&overlapping, &snapshots),
        !cfg!(windows)
    );
    assert!(!compiler_input_was_modified(
        &jdx_err::err!("the cache is unavailable"),
        &snapshots
    ));
}

#[test]
fn timestamp_only_input_overlap_does_not_invalidate_local_outputs() {
    let overlapping = jdx_err::Report::new(BypassReason::InputModifiedDuringCompilation(
        "src/module.rs".into(),
    ));

    assert!(!compiler_input_was_modified(
        &overlapping,
        &Ok(BTreeMap::new())
    ));
}

#[test]
fn discards_every_modeled_compiler_output() {
    let directory = tempfile::tempdir().unwrap();
    let metadata = directory.path().join("libfixture.rmeta");
    let library = directory.path().join("libfixture.rlib");
    let dep_info = directory.path().join("fixture.d");
    for path in [&metadata, &library, &dep_info] {
        std::fs::write(path, b"output").unwrap();
    }
    let outputs = RustcOutputs {
        directory: directory.path().to_path_buf(),
        files: vec![metadata.clone(), library.clone()],
        dep_info: dep_info.clone(),
    };

    discard_compiler_outputs(&outputs).unwrap();

    assert!(!metadata.exists());
    assert!(!library.exists());
    assert!(!dep_info.exists());
    discard_compiler_outputs(&outputs).unwrap();
}

#[test]
fn rejects_cached_outputs_with_the_wrong_size() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("cas-blob");
    std::fs::write(&source, b"short").unwrap();
    let staging = tempfile::tempdir_in(root.path()).unwrap();
    let node = test_file("artifact.rlib");

    assert!(stage_verified_cached_output(staging.path(), 0, &source, &node, true).is_err());
}

#[test]
fn materializes_read_only_cached_outputs() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("cas-blob");
    std::fs::write(&source, b"artifact").unwrap();
    let mut permissions = std::fs::metadata(&source).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&source, permissions).unwrap();
    let staging = tempfile::tempdir_in(root.path()).unwrap();
    let node = test_file("artifact.rlib");

    let (output, _) =
        stage_verified_cached_output(staging.path(), 0, &source, &node, true).unwrap();

    assert_eq!(std::fs::read(output).unwrap(), b"artifact");
    assert!(std::fs::metadata(&source).unwrap().permissions().readonly());
    make_owner_writable(&source).unwrap();
}

#[test]
fn rejects_same_size_corrupt_cached_metadata() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("cas-blob");
    std::fs::write(&source, b"corrupt!").unwrap();
    let digest = CacheDigest::blake3(b"artifact");

    assert!(read_verified_blob(&source, &digest, "test blob").is_err());
}

#[test]
#[ignore = "local materialization benchmark"]
fn benchmark_cached_output_materialization() {
    let size_mib = std::env::var("MBX_BENCH_MIB")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(128);
    let iterations = std::env::var("MBX_BENCH_ITERATIONS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(4);
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("cas-blob");
    let mut source_file = std::fs::File::create(&source).unwrap();
    let chunk = vec![0x5a; 1024 * 1024];
    for _ in 0..size_mib {
        source_file.write_all(&chunk).unwrap();
    }
    source_file.sync_all().unwrap();
    drop(source_file);
    let digest = CacheDigest::blake3_file(&source).unwrap();
    let node = CacheFileNode {
        digest: digest.clone(),
        executable: false,
        mode: if cfg!(unix) { 0o644 } else { 0 },
        name: "artifact.rlib".into(),
    };

    let staging = tempfile::tempdir_in(root.path()).unwrap();
    let started = std::time::Instant::now();
    for _ in 0..iterations {
        let temporary = staging.path().join("legacy-output");
        reflink_copy::reflink_or_copy(&source, &temporary).unwrap();
        let temporary = tempfile::TempPath::try_from_path(temporary).unwrap();
        make_owner_writable(&temporary).unwrap();
        assert!(digest.matches_file(&temporary).unwrap());
        apply_file_mode(&temporary, node.mode, node.executable).unwrap();
    }
    let legacy = started.elapsed();

    let staging = tempfile::tempdir_in(root.path()).unwrap();
    let started = std::time::Instant::now();
    let mut method = None;
    for _ in 0..iterations {
        let (_, observed) =
            stage_verified_cached_output(staging.path(), 0, &source, &node, true).unwrap();
        method = Some(observed);
    }
    let materialized = started.elapsed();

    println!(
        "materialized {iterations} x {size_mib} MiB with {method:?}: legacy_reverify={legacy:.2?}, verified_cas={materialized:.2?}, speedup={:.2}x",
        legacy.as_secs_f64() / materialized.as_secs_f64()
    );
}

/// The dep-info writes a path literally; stderr is JSON, where a Windows
/// separator arrives doubled. Both spellings have to round-trip, or every
/// artifact notification on Windows keeps the publishing checkout's path.
#[test]
fn both_spellings_of_a_root_round_trip_through_a_placeholder() {
    let mappings = vec![PathMapping::new(
        if cfg!(windows) {
            r"D:\work\target"
        } else {
            "/work/target"
        },
        "target",
    )];
    let root = mappings[0].root.to_str().unwrap().to_string();
    let escaped = root.replace('\\', r"\\");

    // A dep-info rule and a JSON artifact notification, as rustc writes them.
    let original = format!("{root}/deps/lib.rlib: src/lib.rs\n{{\"artifact\":\"{escaped}\"}}\n");
    let normalized = normalize_output_text(original.as_bytes(), &mappings);

    assert!(
        !String::from_utf8_lossy(&normalized).contains(&root),
        "the literal root survived normalization: {}",
        String::from_utf8_lossy(&normalized)
    );
    if escaped != root {
        assert!(
            !String::from_utf8_lossy(&normalized).contains(&escaped),
            "the escaped root survived normalization: {}",
            String::from_utf8_lossy(&normalized)
        );
    }
    assert_eq!(
        denormalize_output_text(&normalized, &mappings),
        original.as_bytes(),
        "a normalized output did not come back as it went in"
    );
}

/// A restore happens on a machine whose roots differ from the one that
/// published, which is the whole point of the placeholder.
#[test]
fn a_placeholder_is_rewritten_into_the_restoring_checkouts_root() {
    let published = vec![PathMapping::new(
        if cfg!(windows) {
            r"D:\one\target"
        } else {
            "/one/target"
        },
        "target",
    )];
    let restoring = vec![PathMapping::new(
        if cfg!(windows) {
            r"D:\two\target"
        } else {
            "/two/target"
        },
        "target",
    )];
    let published_root = published[0].root.to_str().unwrap();
    let restoring_root = restoring[0].root.to_str().unwrap();

    let original = format!("{published_root}/deps/lib.rlib: src/lib.rs\n");
    let stored = normalize_output_text(original.as_bytes(), &published);
    let restored = denormalize_output_text(&stored, &restoring);

    let restored = String::from_utf8_lossy(&restored).into_owned();
    assert!(
        restored.contains(restoring_root),
        "restore should name the restoring root: {restored}"
    );
    assert!(
        !restored.contains(published_root),
        "restore still names the publishing root: {restored}"
    );
}

/// rustc writes a path with the platform separator in some places and forward
/// slashes in others, which is why `carries` searches both, and stderr is JSON
/// where a Windows separator arrives doubled. A spelling missed here is a path
/// from the publishing checkout left in place.
///
/// The root is spelled the Windows way whatever this platform is, because a
/// unix root has only one spelling and the test would prove nothing there.
#[test]
fn every_spelling_of_a_root_is_normalized() {
    let mappings = vec![PathMapping::new(r"D:\work\target", "target")];
    let root = r"D:\work\target";
    let spellings = [
        root.to_string(),
        root.replace('\\', r"\\"),
        root.replace('\\', "/"),
    ];
    assert_eq!(
        spellings
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3,
        "the fixture should exercise three distinct spellings"
    );

    for spelling in &spellings {
        let original = format!("{spelling}/deps/lib.rlib: src/lib.rs\n");
        let normalized = normalize_output_text(original.as_bytes(), &mappings);
        assert!(
            !String::from_utf8_lossy(&normalized).contains(spelling.as_str()),
            "{spelling} survived normalization: {}",
            String::from_utf8_lossy(&normalized)
        );
        assert_eq!(
            denormalize_output_text(&normalized, &mappings),
            original.as_bytes(),
            "{spelling} did not come back as it went in"
        );
    }
}

/// A root is a directory, not a text prefix. `/work/target` has nothing to do
/// with `/work/target-backup`, and rewriting the second would hand a restore a
/// directory that never existed.
#[test]
fn a_sibling_sharing_a_prefix_is_left_alone() {
    let mappings = vec![PathMapping::new(
        if cfg!(windows) {
            r"D:\work\target"
        } else {
            "/work/target"
        },
        "target",
    )];
    let root = mappings[0].root.to_str().unwrap().to_string();
    let separator = if cfg!(windows) { '\\' } else { '/' };
    let sibling = format!("{root}-backup{separator}keep.rlib");
    let inside = format!("{root}{separator}deps{separator}lib.rlib");

    let original = format!("{sibling}\n{inside}\n");
    let normalized = normalize_output_text(original.as_bytes(), &mappings);
    let normalized = String::from_utf8_lossy(&normalized).into_owned();

    assert!(
        normalized.contains(&sibling),
        "the sibling directory was rewritten: {normalized}"
    );
    assert!(
        !normalized.contains(&inside),
        "the root itself was not rewritten: {normalized}"
    );
}

/// A root arrives however its environment variable was written, and a
/// trailing separator must not stop the rewrite: the byte after the match
/// would then be a child's first letter rather than the separator before it.
#[test]
fn a_root_written_with_a_trailing_separator_still_rewrites() {
    let plain = vec![PathMapping::new("/work/target", "target")];
    let trailing = vec![PathMapping::new("/work/target/", "target")];
    let original = "/work/target/deps/lib.rlib: src/lib.rs\n";

    let from_trailing = normalize_output_text(original.as_bytes(), &trailing);
    assert!(
        !String::from_utf8_lossy(&from_trailing).contains("/work/target/deps"),
        "a trailing separator left the path unrewritten: {}",
        String::from_utf8_lossy(&from_trailing)
    );
    assert_eq!(
        from_trailing,
        normalize_output_text(original.as_bytes(), &plain),
        "how the root was written should not change what is stored"
    );
    assert_eq!(
        denormalize_output_text(&from_trailing, &trailing),
        original.as_bytes()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn the_shim_appends_an_oso_prefix_for_cached_links() {
    // Test the standalone fallback in a subprocess without racing other tests' environment.
    if std::env::var_os("MBX_TEST_OSO_FALLBACK").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("the_shim_appends_an_oso_prefix_for_cached_links")
            .env("MBX_TEST_OSO_FALLBACK", "1")
            .env_remove(session::TARGET_DIR_ENV)
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let arguments = |values: &[&str]| values.iter().map(OsString::from).collect::<Vec<_>>();
    let base = arguments(&[
        "--crate-name=app",
        "--crate-type=bin",
        "--emit=dep-info,link",
        "--out-dir",
        "/work/target/debug/deps",
        "src/main.rs",
    ]);
    let extended = with_oso_prefix(&base, true);
    assert_eq!(
        extended.last().unwrap(),
        &OsString::from("-Clink-arg=-Wl,-oso_prefix,/work/target/debug/"),
    );
    let example = arguments(&["--out-dir=/work/target/debug/examples", "examples/app.rs"]);
    assert_eq!(with_oso_prefix(&example, true).last(), extended.last());
    let build_script = arguments(&[
        "--out-dir=/work/target/debug/build/package-hash",
        "build.rs",
    ]);
    assert_eq!(with_oso_prefix(&build_script, true).last(), extended.last());
    // Off when links are not cached, when the caller chose a prefix, and when
    // there is no output directory to cover.
    assert_eq!(with_oso_prefix(&base, false).len(), base.len());
    let mut chosen = base.clone();
    chosen.push("-Clink-arg=-Wl,-oso_prefix,/elsewhere/".into());
    assert_eq!(with_oso_prefix(&chosen, true).len(), chosen.len());
    let query = arguments(&["--print=cfg"]);
    assert_eq!(with_oso_prefix(&query, true).len(), query.len());
    // An explicit `--target` is never a host link, so nothing is appended:
    // handing a wasm link this flag would bypass it as unmodeled.
    let wasm = arguments(&[
        "--crate-type=bin",
        "--emit=dep-info,link",
        "--target=wasm32-unknown-unknown",
        "--out-dir",
        "/work/target/wasm32-unknown-unknown/debug/deps",
        "src/main.rs",
    ]);
    assert_eq!(with_oso_prefix(&wasm, true).len(), wasm.len());
    let split_target = arguments(&[
        "--target",
        "wasm32-unknown-unknown",
        "--out-dir=/work/target/debug/deps",
        "src/main.rs",
    ]);
    assert_eq!(
        with_oso_prefix(&split_target, true).len(),
        split_target.len()
    );
    let relative = arguments(&["--out-dir", "target/debug/deps", "src/main.rs"]);
    assert_eq!(with_oso_prefix(&relative, true).len(), relative.len());
    let split = arguments(&["--out-dir=/work/target/debug/deps", "src/main.rs"]);
    assert_eq!(
        with_oso_prefix(&split, true).last().unwrap(),
        &OsString::from("-Clink-arg=-Wl,-oso_prefix,/work/target/debug/"),
    );
}

fn in_place_node(bytes: &[u8], executable: bool) -> CacheFileNode {
    CacheFileNode {
        digest: CacheDigest::blake3(bytes),
        executable,
        mode: if executable { 0o755 } else { 0o644 },
        name: "libdep.rlib".into(),
    }
}

#[test]
fn an_output_holding_the_cached_bytes_is_already_in_place() {
    use mbx_cache_core::NoFileDigestCache;
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("libdep.rlib");
    let bytes = b"cached artifact bytes";
    std::fs::write(&destination, bytes).unwrap();

    assert!(output_already_in_place(
        &in_place_node(bytes, false),
        &destination,
        &NoFileDigestCache,
    ));
    assert!(
        !output_already_in_place(
            &in_place_node(b"different artifact bytes!", false),
            &destination,
            &NoFileDigestCache,
        ),
        "content that hashes differently must be rewritten"
    );
    assert!(
        !output_already_in_place(
            &in_place_node(b"cached artifact byte", false),
            &destination,
            &NoFileDigestCache,
        ),
        "a length mismatch must refuse before reading"
    );
    assert!(
        !output_already_in_place(
            &in_place_node(bytes, false),
            &directory.path().join("absent.rlib"),
            &NoFileDigestCache,
        ),
        "a missing output must be materialized"
    );
    #[cfg(unix)]
    assert!(
        !output_already_in_place(
            &in_place_node(bytes, true),
            &destination,
            &NoFileDigestCache
        ),
        "an executable node must not keep a non-executable file"
    );
}

#[test]
fn a_ledger_answer_decides_in_place_without_reading() {
    use mbx_cache_core::{FileDigestCache, FileDigestScope, FileIdentity, RecordedFileDigest};

    /// Vouches one digest for every identity it is asked about.
    struct FixedLedger(CacheDigest);
    impl FileDigestCache for FixedLedger {
        fn find(
            &self,
            _scope: FileDigestScope,
            files: &[FileIdentity],
        ) -> Vec<Option<CacheDigest>> {
            vec![Some(self.0.clone()); files.len()]
        }
        fn record(&self, _scope: FileDigestScope, _entries: Vec<RecordedFileDigest>) {}
    }

    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("libdep.rlib");
    let bytes = b"cached artifact bytes";
    std::fs::write(&destination, bytes).unwrap();
    let node = in_place_node(bytes, false);

    assert!(output_already_in_place(
        &node,
        &destination,
        &FixedLedger(node.digest.clone()),
    ));
    // A ledger that names other bytes of the same length refuses the keep
    // without falling back to a read that would say otherwise: the recorded
    // identity is the fresher claim about what is on disk.
    let mut other = CacheDigest::blake3(b"other bytes entirely here");
    other.size = node.digest.size;
    assert!(!output_already_in_place(
        &node,
        &destination,
        &FixedLedger(other),
    ));

    // When hashing is disabled (for fast hardlink replacement), a ledger hit
    // still reuses the output in place while a ledger miss returns false
    // without reading the file from disk.
    assert!(output_already_in_place_checked(
        &node,
        &destination,
        &FixedLedger(node.digest.clone()),
        false,
    ));
    assert!(!output_already_in_place_checked(
        &node,
        &destination,
        &mbx_cache_core::NoFileDigestCache,
        false,
    ));
}

/// The aggregate backstop changes compilation policy without deleting state.
#[test]
fn oversized_incremental_state_is_left_for_gc() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("unit");
    let session = directory.join("crate-id/s-session");
    std::fs::create_dir_all(&session).unwrap();
    let graph = session.join("dep-graph.bin");
    std::fs::write(&graph, vec![0_u8; 4096]).unwrap();
    assert!(!incremental_state_exceeds_backstop(&directory, None));
    assert!(!incremental_state_exceeds_backstop(&directory, Some(8192)));
    assert!(incremental_state_exceeds_backstop(&directory, Some(8191)));
    assert!(incremental_state_exceeds_backstop(&directory, Some(0)));
    assert!(graph.exists());
    assert!(!incremental_state_exceeds_backstop(
        &root.path().join("missing"),
        Some(1)
    ));
    // A file a later session links counts once, as collection counts it.
    let next = directory.join("crate-id/s-next");
    std::fs::create_dir_all(&next).unwrap();
    std::fs::hard_link(&graph, next.join("dep-graph.bin")).unwrap();
    assert!(!incremental_state_exceeds_backstop(&directory, Some(8192)));
    assert!(incremental_state_exceeds_backstop(&directory, Some(8191)));
}

/// A bare `--target` is a custom specification when rustc would find a file
/// for it: in the sysroot given by `--sysroot`, in the one implied by the
/// compiler's location, but not for a name with no such file. A path target
/// is the parser's case and never reported here.
#[test]
fn custom_target_resolution_follows_the_sysroot() {
    let directory = tempfile::tempdir().unwrap();
    let sysroot = directory.path().join("toolchain");
    std::fs::create_dir_all(sysroot.join("bin")).unwrap();
    std::fs::create_dir_all(sysroot.join("lib/rustlib/my-custom-target")).unwrap();
    std::fs::write(
        sysroot.join("lib/rustlib/my-custom-target/target.json"),
        "{}",
    )
    .unwrap();
    let rustc: OsString = sysroot.join("bin/rustc").into();
    let args = |list: &[&str]| -> Vec<OsString> { list.iter().map(OsString::from).collect() };

    assert!(custom_target_may_resolve(
        &rustc,
        &args(&["--target=my-custom-target", "src.rs"])
    ));
    assert!(custom_target_may_resolve(
        &rustc,
        &args(&["--target", "my-custom-target", "src.rs"])
    ));
    assert!(!custom_target_may_resolve(
        &rustc,
        &args(&["--target=x86_64-unknown-linux-gnu", "src.rs"])
    ));
    assert!(!custom_target_may_resolve(&rustc, &args(&["src.rs"])));
    assert!(!custom_target_may_resolve(
        &rustc,
        &args(&["--target=/somewhere/custom.json", "src.rs"])
    ));

    // A non-UTF-8 argument earlier in the line does not hide the target.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        let odd = OsString::from_vec(vec![b'-', b'-', b'c', b'f', b'g', b'=', 0xff]);
        assert!(custom_target_may_resolve(
            &rustc,
            &[odd, "--target=my-custom-target".into(), "src.rs".into()]
        ));
    }

    // The target may arrive through a response file; the shim scans the
    // expanded line, as the parser does.
    let argfile = directory.path().join("rustc.args");
    std::fs::write(&argfile, "--target=my-custom-target\n").unwrap();
    let expanded =
        RustcInvocation::expand_arguments(&args(&[&format!("@{}", argfile.display()), "src.rs"]))
            .unwrap();
    assert!(custom_target_may_resolve(&rustc, &expanded));

    // A compiler outside a toolchain directory, such as a rustup proxy, does
    // not imply a sysroot, and this one cannot be asked either. With nowhere
    // to look, the name is not proven built in.
    let elsewhere: OsString = directory.path().join("other/bin/rustc").into();
    assert!(custom_target_may_resolve(
        &elsewhere,
        &args(&["--target=my-custom-target", "src.rs"])
    ));
    // A built-in name with no spec file under an explicit sysroot is built in.
    let empty_sysroot = format!("--sysroot={}", directory.path().join("other").display());
    assert!(!custom_target_may_resolve(
        &elsewhere,
        &args(&["--target=my-custom-target", &empty_sysroot, "src.rs"])
    ));
    let sysroot_flag = format!("--sysroot={}", sysroot.display());
    assert!(custom_target_may_resolve(
        &elsewhere,
        &args(&["--target=my-custom-target", &sysroot_flag, "src.rs"])
    ));
}

#[test]
fn a_stable_out_dir_is_mapped_by_name_beneath_its_root() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("cache/out-dirs/v1");
    let out_dir = root.join("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
    let workspace = directory.path().join("src/project");
    let mappings = path_mappings_with_env(&workspace, None, None, |name| match name {
        "OUT_DIR" => Some(out_dir.as_os_str().to_owned()),
        crate::out_dir::ROOT_ENV => Some(root.as_os_str().to_owned()),
        _ => None,
    });

    assert!(
        mappings
            .iter()
            .any(|mapping| mapping.placeholder == "out_dir" && mapping.root == out_dir),
        "{mappings:?}"
    );

    // Cargo's own OUT_DIR, under the target directory, is not a root of its
    // own: it normalizes under `${target}` as it always did.
    let checkout_out_dir = workspace.join("target/debug/build/x/out");
    let mappings = path_mappings_with_env(&workspace, None, None, |name| match name {
        "OUT_DIR" => Some(checkout_out_dir.as_os_str().to_owned()),
        crate::out_dir::ROOT_ENV => Some(root.as_os_str().to_owned()),
        _ => None,
    });
    assert!(
        !mappings
            .iter()
            .any(|mapping| mapping.placeholder == "out_dir")
    );
}

#[test]
fn external_native_mappings_preserve_installation_identity() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    let native = directory.path().join("openssl/lib");
    let invocation = RustcInvocation::parse(&[
        "--crate-type=lib".into(),
        "--emit=metadata,link".into(),
        format!("-Lnative={}", native.display()).into(),
        format!("-Lnative={}", native.display()).into(),
        "src.rs".into(),
    ])
    .unwrap();
    let mut portable = Portable {
        mappings: vec![PathMapping::new(&workspace, "workspace")],
        remaps: vec![],
        build_script_inputs: None,
    };
    portable.map_external_native_paths(&invocation, &workspace);
    assert_eq!(portable.mappings.len(), 2);
    let mapped =
        normalize_mapped_path(&native.join("libssl.a"), &workspace, &portable.mappings).unwrap();
    assert!(mapped.starts_with("${native_"));
    assert!(mapped.ends_with("/libssl.a"));
    assert!(
        portable.remaps.is_empty(),
        "external paths are not remapped in compiler output"
    );
    let other = directory.path().join("other/lib");
    let invocation = RustcInvocation::parse(&[
        "--crate-type=lib".into(),
        "--emit=metadata,link".into(),
        format!("-Lnative={}", other.display()).into(),
        "src.rs".into(),
    ])
    .unwrap();
    portable.map_external_native_paths(&invocation, &workspace);
    assert_ne!(
        mapped,
        normalize_mapped_path(&other.join("libssl.a"), &workspace, &portable.mappings).unwrap()
    );
}

#[test]
fn relative_external_native_paths_are_mapped_from_the_working_directory() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    let native = directory.path().join("external/lib");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&native).unwrap();
    let invocation = RustcInvocation::parse(&[
        "--crate-type=lib".into(),
        "--emit=metadata,link".into(),
        "-Lnative=../external/lib".into(),
        "src.rs".into(),
    ])
    .unwrap();
    let mut portable = Portable {
        mappings: vec![PathMapping::new(&workspace, "workspace")],
        remaps: vec![],
        build_script_inputs: None,
    };
    portable.map_external_native_paths(&invocation, &workspace);
    assert_eq!(portable.mappings.len(), 2);
    let mapped =
        normalize_mapped_path(&native.join("libssl.a"), &workspace, &portable.mappings).unwrap();
    assert!(mapped.starts_with("${native_"));
    assert!(mapped.ends_with("/libssl.a"));
    assert_eq!(
        mapped,
        normalize_mapped_path(
            Path::new("../external/lib/libssl.a"),
            &workspace,
            &portable.mappings,
        )
        .unwrap()
    );
    assert!(portable.remaps.is_empty());
    let absolute_invocation = RustcInvocation::parse(&[
        "--crate-type=lib".into(),
        "--emit=metadata,link".into(),
        format!("-Lnative={}", native.display()).into(),
        "src.rs".into(),
    ])
    .unwrap();
    let mut absolute_portable = Portable {
        mappings: vec![PathMapping::new(&workspace, "workspace")],
        remaps: vec![],
        build_script_inputs: None,
    };
    absolute_portable.map_external_native_paths(&absolute_invocation, &workspace);
    assert_eq!(
        mapped,
        normalize_mapped_path(
            &native.join("libssl.a"),
            &workspace,
            &absolute_portable.mappings
        )
        .unwrap()
    );
}

#[test]
fn learned_incremental_demand_uses_the_flag_appended_to_the_command() {
    let args = vec![OsString::from("--emit=metadata")];
    let directory = Path::new("private-incremental");
    let (demand, flag) = compiler_demand(
        "crate",
        false,
        OsStr::new("rustc"),
        &args,
        Some(directory),
        None,
    );
    assert_eq!(
        flag,
        Some(OsString::from("-Cincremental=private-incremental"))
    );
    assert!(
        demand
            .compile_mode_key()
            .unwrap()
            .contains("incremental-on")
    );
    let (cold, flag) = compiler_demand("crate", false, OsStr::new("rustc"), &args, None, None);
    assert!(flag.is_none());
    assert!(cold.compile_mode_key().unwrap().contains("incremental-off"));
    assert_ne!(demand.compile_mode_key(), cold.compile_mode_key());
}

#[test]
fn cached_clippy_compiles_count_samples_under_their_own_mode() {
    let args = vec![OsString::from("--emit=metadata")];
    let clippy_driver = OsStr::new("clippy-driver");
    let (clippy, _) = compiler_demand(
        "crate",
        false,
        clippy_driver,
        &args,
        None,
        Some(OsStr::new("rustc")),
    );
    let (check, _) = compiler_demand("crate", false, OsStr::new("rustc"), &args, None, None);
    assert!(clippy.counts_compile_samples());
    assert!(check.counts_compile_samples());
    assert_ne!(clippy.compile_mode_key(), check.compile_mode_key());
}

/// Cargo moves a long command line into a response file. The unit whose
/// objects are cleaned up is read from the expanded line.
#[cfg(unix)]
#[test]
fn object_cleanup_reads_the_unit_from_a_response_file() {
    let directory = tempfile::tempdir().unwrap();
    let argfile = directory.path().join("rustc.args");
    std::fs::write(
        &argfile,
        format!(
            "--crate-name\nwidget\n-C\nextra-filename=-0123456789abcdef\n-C\nsplit-debuginfo=unpacked\n--out-dir\n{}\n",
            directory.path().display()
        ),
    )
    .unwrap();
    let arguments: Vec<OsString> = vec![
        format!("@{}", argfile.display()).into(),
        "src/main.rs".into(),
    ];

    assert!(
        crate::object_cleanup::ObjectSnapshot::before_compiling(&arguments, directory.path())
            .is_none(),
        "unexpanded, the unit is unknown"
    );
    assert!(
        crate::object_cleanup::ObjectSnapshot::before_compiling(
            &profile_arguments(&arguments),
            directory.path()
        )
        .is_some()
    );
}

#[test]
fn a_proc_macro_is_recognized_through_a_response_file() {
    let directory = tempfile::tempdir().unwrap();
    let argfile = directory.path().join("rustc.args");
    std::fs::write(&argfile, "--crate-type\nproc-macro\n").unwrap();
    let arguments: Vec<OsString> = vec![format!("@{}", argfile.display()).into()];

    assert!(compiles_a_proc_macro(&arguments, "macros"));
}

#[test]
fn only_a_vanished_compiler_input_is_a_quiet_prediction_miss() {
    let directory = tempfile::tempdir().unwrap();
    let present = directory.path().join("present.rs");
    std::fs::write(&present, "").unwrap();
    let input_read = |path: &Path| {
        jdx_err::Report::new(BypassReason::InputRead {
            path: path.to_path_buf(),
            message: "unreadable".into(),
        })
    };

    assert!(is_missing_compiler_input(&input_read(
        &directory.path().join("deleted.rs")
    )));
    assert!(!is_missing_compiler_input(&input_read(&present)));
    assert!(!is_missing_compiler_input(&jdx_err::err!(
        "the cache is unavailable"
    )));
}

#[test]
fn mbx_incremental_safety_tracks_optimization_lto_and_codegen_units() {
    let safe = |arguments: &[&str]| {
        mbx_incremental_is_safe(
            &arguments.iter().map(OsString::from).collect::<Vec<_>>(),
            false,
        )
    };
    assert!(safe(&["-C", "opt-level=0"]));
    for level in ["1", "2", "3", "s", "z"] {
        assert!(!safe(&["-C", &format!("opt-level={level}")]));
    }
    assert!(!safe(&["-O"]));
    assert!(safe(&[]));

    let opt_level_spellings = [
        vec!["-C", "opt-level=3"],
        vec!["-Copt-level=3"],
        vec!["--codegen", "opt-level=3"],
        vec!["--codegen=opt-level=3"],
    ];
    for arguments in opt_level_spellings {
        assert!(!safe(&arguments), "{arguments:?}");
    }
    let lto_off_spellings = [
        vec!["-C", "lto=off", "-C", "opt-level=3"],
        vec!["-Clto=n", "-Copt-level=3"],
        vec!["--codegen", "lto=no", "-Copt-level=3"],
        vec!["--codegen=lto=false", "-Copt-level=3"],
    ];
    for arguments in lto_off_spellings {
        assert!(safe(&arguments), "{arguments:?}");
    }
    for value in ["thin", "fat", "true", "yes", "y", "on"] {
        assert!(!safe(&["-Copt-level=0", &format!("-Clto={value}")]));
    }
    let lto_spellings = [
        vec!["-C", "lto=thin"],
        vec!["-Clto=fat"],
        vec!["--codegen", "lto=true"],
        vec!["--codegen=lto=yes"],
        vec!["-C", "lto=y"],
        vec!["-Clto=on"],
        vec!["-C", "lto"],
        vec!["-Clto"],
        vec!["--codegen", "lto"],
        vec!["--codegen=lto"],
    ];
    for arguments in lto_spellings {
        assert!(!safe(&arguments), "{arguments:?}");
    }
    let one_cgu_spellings = [
        vec!["-Copt-level=3", "-Ccodegen-units=1"],
        vec!["--codegen", "opt-level=3", "--codegen", "codegen-units=1"],
        vec!["--codegen=opt-level=3", "--codegen=codegen-units=1"],
    ];
    for arguments in one_cgu_spellings {
        assert!(safe(&arguments), "{arguments:?}");
    }
    assert!(!safe(&[
        "-Copt-level=3",
        "-Ccodegen-units=1",
        "-Ccodegen-units=2"
    ]));
    assert!(safe(&[
        "-Copt-level=3",
        "-Ccodegen-units=2",
        "-Ccodegen-units=1"
    ]));
    assert!(safe(&["-Copt-level=3", "-Clto=thin", "-Clto=off"]));
    assert!(!safe(&["-Copt-level=3", "-Clto=off", "-Clto=thin"]));
    assert!(safe(&["-Copt-level=3", "-Clto=false"]));
    assert!(!safe(&["-Copt-level=0", "-Clto=false", "-Clto=thin"]));
    assert!(!safe(&["-O", "-Copt-level=1"]));
    assert!(safe(&["-O", "-Copt-level=0"]));
    assert!(!safe(&["-Copt-level=0", "-O"]));
    assert!(safe(&["-Copt-level=1", "-Clto=off"]));
    assert!(safe(&["-Copt-level=1", "-Ccodegen-units=1"]));
    assert!(!safe(&["-Copt-level=1", "-O"]));
}

#[test]
fn mbx_incremental_safety_reads_underscored_option_names() {
    // rustc accepts `_` for `-` in a codegen option's name.
    let reason = |arguments: &[&str]| {
        mbx_incremental_unsafe_reason(
            &arguments.iter().map(OsString::from).collect::<Vec<_>>(),
            false,
        )
    };
    let pairs = [
        (vec!["-Copt-level=2"], vec!["-Copt_level=2"]),
        (vec!["-C", "opt-level=0"], vec!["-C", "opt_level=0"]),
        (
            vec!["-Copt-level=2", "-Ccodegen-units=1"],
            vec!["-Copt_level=2", "-Ccodegen_units=1"],
        ),
        (
            vec!["-Copt-level=2", "-Ccodegen-units=1", "-Ccodegen-units=4"],
            vec![
                "-Copt-level=2",
                "-Ccodegen_units=1",
                "--codegen=codegen_units=4",
            ],
        ),
        (vec!["-Clto=thin"], vec!["-Clto=thin"]),
        (
            vec!["-Copt-level=3", "-Clto=off"],
            vec!["--codegen", "opt_level=3", "-Clto=off"],
        ),
    ];
    for (hyphens, underscores) in pairs {
        assert_eq!(reason(&hyphens), reason(&underscores), "{underscores:?}");
    }
    assert_eq!(
        reason(&["-Copt_level=2"]),
        Some("optimized compile with local ThinLTO")
    );
    assert_eq!(reason(&["-Copt_level=2", "-Ccodegen_units=1"]), None);
}

#[test]
fn mbx_incremental_safety_refuses_linker_plugin_lto() {
    let reason = |arguments: &[&str]| {
        mbx_incremental_unsafe_reason(
            &arguments.iter().map(OsString::from).collect::<Vec<_>>(),
            false,
        )
    };
    for arguments in [
        vec!["-Clinker-plugin-lto"],
        vec!["-C", "linker-plugin-lto"],
        vec!["-Clinker-plugin-lto=yes"],
        vec!["--codegen=linker_plugin_lto=on"],
        vec!["-Clinker-plugin-lto=/usr/lib/LLVMgold.so"],
        vec!["-Clinker-plugin-lto=off", "-Clinker-plugin-lto"],
    ] {
        assert_eq!(
            reason(&arguments),
            Some("linker-plugin LTO"),
            "{arguments:?}"
        );
    }
    for off in ["n", "no", "off", "false"] {
        let arguments = [
            "-Clinker-plugin-lto".to_string(),
            format!("-Clinker-plugin-lto={off}"),
        ];
        let arguments = arguments.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(reason(&arguments), None, "{off}");
    }
}

#[cfg(unix)]
#[test]
fn mbx_incremental_safety_ignores_non_utf8_arguments() {
    use std::os::unix::ffi::OsStringExt as _;
    let arguments = vec![OsString::from_vec(vec![0xff]), "-Copt-level=0".into()];
    assert!(mbx_incremental_is_safe(&arguments, false));
    let arguments = vec![OsString::from_vec(vec![0xff]), "-Clto=thin".into()];
    assert!(!mbx_incremental_is_safe(&arguments, false));
}

#[test]
fn mbx_incremental_safety_expands_response_files() {
    let directory = tempfile::tempdir().unwrap();
    let response = directory.path().join("profile arguments.rsp");
    let mut argument = OsString::from("@");
    argument.push(&response);
    let safe = |contents: &str, overrides: &[&str]| {
        std::fs::write(&response, contents).unwrap();
        let mut arguments = vec![argument.clone()];
        arguments.extend(overrides.iter().map(OsString::from));
        mbx_incremental_is_safe(&arguments, false)
    };

    assert!(!safe("-C\nopt-level=3\n", &[]));
    assert!(!safe("-Copt-level=0\n-Clto=thin\n", &[]));
    assert!(safe("-Copt-level=3\n-Ccodegen-units=1\n", &[]));
    assert!(safe("-Copt-level=3\n", &["-Clto=off"]));
    assert!(!safe("-Copt-level=3\n", &["-Copt-level=1"]));
    assert!(!safe("-Copt-level=3\n-Ccodegen-units=1\n", &["-Clto=fat"]));
    assert!(safe("-Copt-level=0\n", &[]));
    assert!(!safe("-Copt-level=1\n", &[]));
    assert!(safe("-Copt-level=1\n", &["-Clto=off"]));
    assert!(safe("-Copt-level=1\n", &["-Ccodegen-units=1"]));
}

#[test]
fn bypassed_library_incremental_gate_keeps_safe_and_rejects_optimized_invocations() {
    let arguments = [
        "--crate-type=staticlib",
        "--crate-name=library",
        "-Copt-level=3",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    assert!(
        bypassed_library_incremental_flag(OsStr::new("rustc"), &arguments, Bypass::Other).is_none()
    );
    assert!(!bypassed_library_incremental_is_enabled(
        false, &arguments, true, false
    ));
    // `-Copt-level=3` keeps the refusal even on a compiler that builds each
    // session from scratch; opt-level 1 does not.
    assert!(!bypassed_library_incremental_is_enabled(
        true, &arguments, true, false
    ));
    let development = [
        "--crate-type=staticlib",
        "--crate-name=library",
        "-Copt-level=1",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    assert!(bypassed_library_incremental_is_enabled(
        true,
        &development,
        true,
        false
    ));

    let safe = [
        "--crate-type=staticlib",
        "--crate-name=library",
        "-Copt-level=0",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    assert!(bypassed_library_incremental_is_enabled(
        false, &safe, true, false
    ));
    assert!(!bypassed_library_incremental_is_enabled(
        false, &safe, false, false
    ));
    assert!(!bypassed_library_incremental_is_enabled(
        false, &safe, true, true
    ));
}

#[test]
fn eager_reuse_keeps_bypassed_state_unless_ci_is_sharing_it() {
    // Learned reuse alone, as a local build has by default.
    assert!(bypassed_library_reuse_requested(true, false, false, false));
    // `eager_incremental` and `shared_incremental` turn learned reuse off.
    assert!(bypassed_library_reuse_requested(false, true, false, false));
    assert!(bypassed_library_reuse_requested(false, true, true, false));
    assert!(bypassed_library_reuse_requested(false, true, false, true));
    // A CI runner starts without the state, and nothing carries it there.
    assert!(!bypassed_library_reuse_requested(false, true, true, true));
    assert!(!bypassed_library_reuse_requested(
        false, false, false, false
    ));
}

#[test]
fn a_link_bypass_keeps_state_for_any_unit_but_a_build_script() {
    let arguments = |crate_type: &str, name: &str| {
        [
            format!("--crate-type={crate_type}"),
            format!("--crate-name={name}"),
        ]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>()
    };
    // A test binary is not an uncacheable library, so only a bypass caused by
    // its link gives it state.
    let test = ["--test", "--crate-name=rind"]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    assert!(bypassed_unit_keeps_incremental_state(
        &test,
        Bypass::LinkOnly
    ));
    assert!(!bypassed_unit_keeps_incremental_state(&test, Bypass::Other));
    assert!(bypassed_unit_keeps_incremental_state(
        &arguments("bin", "tool"),
        Bypass::LinkOnly
    ));
    assert!(!bypassed_unit_keeps_incremental_state(
        &arguments("bin", "build_script_build"),
        Bypass::LinkOnly
    ));
    // Only a `bin` is a build script; another unit that shares the name is
    // not.
    assert!(bypassed_unit_keeps_incremental_state(
        &arguments("proc-macro", "build_script_helper"),
        Bypass::LinkOnly
    ));
    let named_test = ["--test", "--crate-name=build_script_helper"]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    assert!(bypassed_unit_keeps_incremental_state(
        &named_test,
        Bypass::LinkOnly
    ));
    // An uncacheable library keeps state whatever bypassed it.
    assert!(bypassed_unit_keeps_incremental_state(
        &arguments("staticlib", "library"),
        Bypass::Other
    ));
}

/// A quote in a root is escaped in JSON diagnostics; it must still normalize to
/// the placeholder, and restore as the receiving checkout's escaped spelling.
#[test]
fn json_escaped_quotes_in_a_root_round_trip() {
    let publishing = [PathMapping::new("/work/\"a\"", "workspace")];
    let receiving = [PathMapping::new("/other/b", "workspace")];
    let stored = normalize_output_text(b"{\"f\":\"/work/\\\"a\\\"/src/lib.rs\"}\n", &publishing);
    assert_eq!(stored, b"{\"f\":\"${workspace:json}/src/lib.rs\"}\n");
    assert_eq!(
        denormalize_output_text(&stored, &receiving),
        b"{\"f\":\"/other/b/src/lib.rs\"}\n"
    );
}

/// A cached JSON diagnostic stores the plain placeholder, and a receiving root
/// with a backslash must be escaped when it is restored.
#[test]
fn restored_json_diagnostics_escape_the_receiving_root() {
    let receiving = [PathMapping::new("C:\\work\\a", "workspace")];
    let restored = OutputPaths::new(&receiving)
        .denormalize(b"{\"f\":\"${workspace}/src/lib.rs\"}\n --> ${workspace}/src/lib.rs\n");
    let text = String::from_utf8(restored).unwrap();
    let (json, plain) = text.split_once('\n').unwrap();
    let value: serde_json::Value = serde_json::from_str(json).unwrap();
    assert_eq!(value["f"], "C:\\work\\a/src/lib.rs");
    assert_eq!(plain, " --> C:\\work\\a/src/lib.rs\n");
}

/// Store on one checkout and restore on another, both with roots JSON has to
/// escape: the decoded path must be the receiving root, escaped exactly once.
#[test]
fn json_diagnostics_round_trip_between_escaping_roots() {
    for (publishing, receiving) in [
        ("/work/\"a\"", "/other/\"b\""),
        ("C:\\work\\a", "D:\\other\\b"),
        ("C:\\work\\a", "/other/\"b\""),
        ("C:\\work\\a", "D:\\other\\\"b\""),
        ("/work/a", "/other/\"b\""),
        ("/work/\"a\"", "/other/b"),
    ] {
        let line = |root: &str| {
            format!(
                "{{\"f\":{}}}\n",
                serde_json::to_string(&format!("{root}/src/lib.rs")).unwrap()
            )
        };
        let stored = normalize_output_text(
            line(publishing).as_bytes(),
            &[PathMapping::new(publishing, "workspace")],
        );
        let restored =
            OutputPaths::new(&[PathMapping::new(receiving, "workspace")]).denormalize(&stored);
        assert_eq!(
            String::from_utf8(restored).unwrap(),
            line(receiving),
            "{publishing} -> {receiving}"
        );
    }
}

#[cfg(unix)]
#[test]
fn verification_ignores_diagnostic_wrapping() {
    use std::os::unix::process::ExitStatusExt as _;
    let cached = |stderr: &[u8]| CachedCompilation {
        action: CacheDigest::blake3(b"action"),
        stdout: Vec::new(),
        stderr: stderr.to_vec(),
        outputs: Vec::new(),
        restore: Default::default(),
    };
    let compiled = |stderr: &[u8]| Output {
        status: std::process::ExitStatus::from_raw(0),
        stdout: Vec::new(),
        stderr: stderr.to_vec(),
    };
    let wide = br#"{"rendered":"warning: unused variable `x`\n --> src/lib.rs:1:1\n"}"#;
    let narrow = br#"{"rendered":"warning: unused variable\n`x`\n  --> src/lib.rs:1:1\n"}"#;
    assert_eq!(
        verification_divergence(&cached(wide), &compiled(narrow)),
        None
    );
    // Only `rendered` is width-dependent; its truncation is tolerated too.
    let suggestion = |replacement: &str| {
        format!(r#"{{"rendered":"w\n","children":[{{"suggested_replacement":"{replacement}"}}]}}"#)
            .into_bytes()
    };
    let truncated = br#"{"rendered":"warning: long ...\n","code":"x"}"#;
    let full = br#"{"rendered":"warning: long source line\n","code":"x"}"#;
    assert_eq!(
        verification_divergence(&cached(truncated), &compiled(full)),
        None
    );
    assert!(
        verification_divergence(&cached(&suggestion("a b")), &compiled(&suggestion("ab")))
            .is_some()
    );
    assert!(
        verification_divergence(&cached(b"note: a b\n"), &compiled(b"note: ab\n")).is_some(),
        "plain stderr is compared exactly"
    );
    let report = |rendered: &str| {
        format!(r#"{{"future_incompat_report":[{{"diagnostic":{{"rendered":"{rendered}","code":"x"}}}}]}}"#)
            .into_bytes()
    };
    assert_eq!(
        verification_divergence(&cached(&report("a b")), &compiled(&report("a\\n..."))),
        None
    );
    assert!(
        verification_divergence(&cached(full), &compiled(br#"{"rendered":"x","code":"y"}"#))
            .is_some(),
        "a different field is still a divergence"
    );
}

#[test]
fn bypassed_library_identity_ignores_a_single_diagnostic_width() {
    let identity = |arguments: &[&str]| {
        bypassed_library_identity(&arguments.iter().map(OsString::from).collect::<Vec<_>>())
    };
    let base = identity(&["--crate-name=widget", "src/lib.rs"]);
    assert_eq!(
        base,
        identity(&[
            "--crate-name=widget",
            "--diagnostic-width=120",
            "src/lib.rs"
        ])
    );
    assert_eq!(
        base,
        identity(&["--crate-name=widget", "--diagnostic-width=80", "src/lib.rs"])
    );
    assert_ne!(
        base,
        identity(&["--crate-name=widget", "--diagnostic-width=x", "src/lib.rs"])
    );
}

#[test]
fn compiler_kind_comes_from_rustc_flags() {
    let args = |xs: &[&str]| xs.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
    assert_eq!(
        compiler_unit_kind(&args(&["--crate-type=rlib"]), "serde").as_deref(),
        Some("lib")
    );
    assert_eq!(
        compiler_unit_kind(&args(&["--crate-type", "proc-macro"]), "derive").as_deref(),
        Some("proc-macro")
    );
    assert_eq!(
        compiler_unit_kind(&args(&["--crate-type=bin"]), "app").as_deref(),
        Some("bin")
    );
    assert_eq!(
        compiler_unit_kind(&args(&["--crate-type=lib", "--test"]), "app").as_deref(),
        Some("test")
    );
    assert_eq!(
        compiler_unit_kind(&args(&["--crate-type=bin"]), "build_script_build").as_deref(),
        Some("build-script")
    );
    assert_eq!(
        compiler_unit_kind(&args(&["--crate-type=lib"]), "build_script_helper").as_deref(),
        Some("lib")
    );
    assert_eq!(compiler_unit_kind(&args(&[]), "unknown"), None);
}

#[test]
fn only_outputs_nobody_addresses_may_be_restored_by_link() {
    let outputs = RustcOutputs {
        directory: PathBuf::from("/target/debug/deps"),
        files: vec![
            PathBuf::from("/target/debug/deps/libapp-0123.rlib"),
            PathBuf::from("/target/debug/deps/libapp-0123.rmeta"),
            PathBuf::from("/target/debug/deps/app-0123"),
        ],
        dep_info: PathBuf::from("/target/debug/deps/app-0123.d"),
    };
    let rlib = Path::new("/target/debug/deps/libapp-0123.rlib");
    let rmeta = Path::new("/target/debug/deps/libapp-0123.rmeta");
    let program = Path::new("/target/debug/deps/app-0123");
    for kind in [None, Some("bin"), Some("lib"), Some("test")] {
        assert!(output_may_be_linked(kind, &outputs, rlib), "{kind:?}");
        assert!(output_may_be_linked(kind, &outputs, rmeta), "{kind:?}");
    }
    for kind in ["build-script", "test", "proc-macro"] {
        assert!(
            output_may_be_linked(Some(kind), &outputs, program),
            "{kind}"
        );
    }
    // Binaries, examples, harness = false targets, cdylibs, and anything whose
    // kind the arguments do not say get a writable file of their own.
    for kind in [None, Some("bin"), Some("lib")] {
        assert!(!output_may_be_linked(kind, &outputs, program), "{kind:?}");
    }
    // An object is read by path, and rustc may write one of its name again.
    for object in ["demo.1.rcgu.o", "demo.1.rcgu.dwo"] {
        let path = outputs.directory.join(object);
        for kind in [Some("test"), Some("build-script"), Some("lib"), None] {
            assert!(
                !output_may_be_linked(kind, &outputs, &path),
                "{kind:?} {object}"
            );
        }
    }
}

#[test]
fn unconsulted_reasons_follow_wrapper_precedence() {
    assert_eq!(
        classify_skip_reason(false, true, true, true, true, true, false),
        None
    );
    assert_eq!(
        classify_skip_reason(true, true, true, true, true, true, false),
        Some("private-dependency")
    );
    assert_eq!(
        classify_skip_reason(true, false, true, true, true, true, false),
        Some("eager")
    );
    // A key that cannot be shared is found before learned state is planned
    // for it, so it names why that state was taken.
    assert_eq!(
        classify_skip_reason(true, false, true, false, true, true, false),
        Some("unshareable-key")
    );
    assert_eq!(
        classify_skip_reason(true, false, true, false, false, true, false),
        Some("hot-reuse")
    );
    assert_eq!(
        classify_skip_reason(true, false, false, false, true, true, false),
        Some("unshareable-key")
    );
    assert_eq!(
        classify_skip_reason(true, false, false, false, false, true, false),
        Some("no-prediction")
    );
    assert_eq!(
        classify_skip_reason(true, false, false, false, false, false, true),
        Some("prediction-error")
    );
    assert_eq!(
        classify_skip_reason(true, false, false, false, false, false, false),
        Some("other")
    );
}

#[test]
fn eager_units_look_up_first_only_when_sharing_state() {
    // verify, private inputs, eager, shared state, baseline, engaged, learned
    // record, dep-info
    let decide = lookup_before_private_state;
    // Eager mode as released: never looked up, whatever else holds.
    assert_eq!(
        decide(false, false, true, false, false, true, false, false),
        LookupFirst::No
    );
    assert_eq!(
        decide(false, false, true, false, false, true, true, true),
        LookupFirst::No
    );
    // Shared state looks an eager unit up even with no dep-info, as on a
    // fresh runner whose target directory is empty.
    assert_eq!(
        decide(false, false, true, true, false, true, false, false),
        LookupFirst::EagerPublish
    );
    // A unit that consumes a private artifact stays private, and verification
    // and units without state are never set aside.
    assert_eq!(
        decide(false, true, true, true, false, true, false, true),
        LookupFirst::No
    );
    assert_eq!(
        decide(true, false, true, true, false, true, false, true),
        LookupFirst::No
    );
    assert_eq!(
        decide(false, false, true, true, false, false, false, true),
        LookupFirst::No
    );
    // Learned mode is unchanged by shared state.
    for shared in [false, true] {
        assert_eq!(
            decide(false, false, false, shared, false, true, true, true),
            LookupFirst::Learned
        );
        assert_eq!(
            decide(false, false, false, shared, false, true, true, false),
            LookupFirst::No
        );
        assert_eq!(
            decide(false, false, false, shared, false, true, false, true),
            LookupFirst::No
        );
    }
}

#[test]
fn a_baseline_is_looked_up_first_and_never_displaces_eager_or_private_units() {
    // verify, private inputs, eager, shared state, baseline, engaged, learned
    // record, dep-info
    let decide = lookup_before_private_state;
    // With or without a record or dep-info: a first build has neither.
    for (record, dep_info) in [(false, false), (true, true), (true, false)] {
        assert_eq!(
            decide(false, false, false, false, true, true, record, dep_info),
            LookupFirst::Baseline
        );
    }
    // Eager and shared builds keep their own decision.
    assert_eq!(
        decide(false, false, true, false, true, true, false, false),
        LookupFirst::No
    );
    assert_eq!(
        decide(false, false, true, true, true, true, false, false),
        LookupFirst::EagerPublish
    );
    // A consumer of a private artifact, a verifying build and a unit with
    // nowhere to keep state are never stored as a baseline.
    assert_eq!(
        decide(false, true, false, false, true, true, false, true),
        LookupFirst::No
    );
    assert_eq!(
        decide(true, false, false, false, true, true, false, true),
        LookupFirst::No
    );
    assert_eq!(
        decide(false, false, false, false, true, false, false, true),
        LookupFirst::No
    );
}

#[test]
fn private_incremental_state_is_named_under_a_new_generation() {
    // State from versions that seeded between checkouts is never reused,
    // even for an invocation whose digest did not change.
    let invocation = CacheDigest::blake3(b"invocation");
    let unit = current_incremental_generation(&invocation);
    assert_ne!(unit, invocation);
    assert_eq!(unit, current_incremental_generation(&invocation));
    assert_ne!(
        unit,
        current_incremental_generation(&CacheDigest::blake3(b"another invocation"))
    );
}

#[test]
fn coverage_instrumentation_follows_the_last_codegen_option() {
    let coverage = |flags: &[&str]| {
        let arguments: Vec<OsString> = flags.iter().map(OsString::from).collect();
        instruments_coverage(&arguments)
    };
    assert!(coverage(&["-Cinstrument-coverage"]));
    assert!(coverage(&["-C", "instrument-coverage=all"]));
    assert!(coverage(&["-Cinstrument_coverage"]));
    assert!(coverage(&["--codegen=instrument_coverage=all"]));
    assert!(!coverage(&[
        "-Cinstrument-coverage",
        "-Cinstrument_coverage=off"
    ]));
    assert!(!coverage(&["-Cinstrument-coveragex"]));
    assert!(!coverage(&["--crate-name", "demo"]));
    for off in ["off", "no", "n", "false", "0"] {
        let disabled = format!("-Cinstrument-coverage={off}");
        assert!(
            !coverage(&["-Cinstrument-coverage", &disabled]),
            "{off} should disable coverage"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_non_utf8_workspace_root_is_keyed_to_its_checkout() {
    use std::os::unix::ffi::OsStrExt;
    let key = |name: &[u8]| {
        let mut portable = Portable {
            mappings: vec![PathMapping::new(
                PathBuf::from(OsStr::from_bytes(name)),
                "workspace",
            )],
            remaps: Vec::new(),
            build_script_inputs: None,
        };
        portable.key_workspace_to_checkout(false);
        portable.mappings.remove(0).placeholder
    };
    let first = key(b"/work/\xff-a");
    assert_ne!(first, "workspace");
    assert_ne!(first, key(b"/work/\xff-b"));
}

/// A unit that may be retried still announces its metadata to Cargo at once,
/// but holds diagnostics until it knows no retry follows.
#[test]
fn deferred_forwarding_releases_only_artifact_notifications() {
    let mut sink = Sink::default();
    let input = b"{\"message\":\"boom\",\"level\":\"error\"}\n{\"artifact\":\"/t/libx.rmeta\",\"emit\":\"metadata\"}\n";
    let captured =
        forward_stream_deferring(&input[..], &mut sink, &[], Defer::Diagnostics).unwrap();
    assert_eq!(captured, input);
    assert_eq!(
        sink.bytes(),
        b"{\"artifact\":\"/t/libx.rmeta\",\"emit\":\"metadata\"}\n"
    );
}

/// Warnings go out as they come even when a failure would be compiled again.
/// From the first sign of such a failure on, only notifications do, and
/// releasing the rest repeats nothing.
#[test]
fn a_failure_that_may_be_retried_is_held_from_its_first_line() {
    let warning = "{\"message\":\"unused\",\"level\":\"warning\"}\n";
    let error = "{\"message\":\"mismatched types\",\"level\":\"error\"}\n";
    let metadata = "{\"artifact\":\"/t/libx.rmeta\",\"emit\":\"metadata\"}\n";
    for failure in [
        "thread 'rustc' panicked at compiler/x.rs:1:1:\n",
        "{\"message\":\"unexpected panic\",\"level\":\"error: internal compiler error\"}\n",
        "{\"message\":\"linking with `cc` failed: exit status: 1\",\"level\":\"error\"}\n",
        "{\"message\":\"failed to build archive at `x`\",\"level\":\"error\"}\n",
    ] {
        let input = [warning, error, failure, warning, metadata].concat();
        let mut sink = Sink::default();
        let captured =
            forward_stream_deferring(input.as_bytes(), &mut sink, &[], Defer::Failure).unwrap();
        assert_eq!(captured, input.as_bytes());
        assert_eq!(sink.bytes(), [warning, error, metadata].concat().as_bytes());
        let heard = Heard::Lines(forwarded_lines(&captured, Defer::Failure));
        assert_eq!(
            String::from_utf8(unheard_lines(&captured, &heard)).unwrap(),
            [failure, warning].concat()
        );
    }
}

#[cfg(unix)]
#[test]
fn only_a_failure_the_state_can_cause_is_blamed_on_it() {
    use std::os::unix::process::ExitStatusExt as _;
    let unit = tempfile::tempdir().unwrap();
    let blamed = |status: i32, stderr: &str| {
        let output = Output {
            status: std::process::ExitStatus::from_raw(status),
            stdout: Vec::new(),
            stderr: stderr.into(),
        };
        state_failed_compiler(&output, unit.path())
    };
    let link = "{\"message\":\"linking with `cc` failed\",\"level\":\"error\"}\n";
    let error = "{\"message\":\"mismatched types\",\"level\":\"error\"}\n";
    assert!(blamed(101 << 8, ""));
    assert!(blamed(libc::SIGSEGV, ""));
    assert!(blamed(libc::SIGABRT, ""));
    // Stopped, not crashed.
    assert!(!blamed(libc::SIGKILL, ""));
    assert!(!blamed(libc::SIGINT, ""));
    assert!(!blamed(1 << 8, error));
    // A link that fails with readable objects is the crate's own error.
    assert!(!blamed(1 << 8, link));
    assert!(!blamed(0, ""));
    let session = unit.path().join("demo-0abc/s-1-a-only");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("one.o"), b"\x7fELF cut short").unwrap();
    assert!(blamed(1 << 8, link));
    assert!(!blamed(1 << 8, error));
}

fn convergence_file(name: &str, bytes: &[u8]) -> CacheFileNode {
    CacheFileNode {
        digest: CacheDigest::blake3(bytes),
        ..test_file(name)
    }
}

#[test]
fn convergence_replaces_only_differing_outputs() {
    let fresh = [
        convergence_file("demo.d", b"fresh rules"),
        convergence_file("libdemo.rlib", b"fresh archive"),
        convergence_file("libdemo.rmeta", b"metadata"),
    ];
    let stored = [
        convergence_file("demo.d", b"fresh rules"),
        convergence_file("libdemo.rlib", b"stored archive"),
        convergence_file("libdemo.rmeta", b"metadata"),
    ];
    assert_eq!(
        convergence_plan(&fresh, &stored, "demo.d"),
        ConvergencePlan::Replace(vec!["libdemo.rlib".into()])
    );
}

#[test]
fn convergence_keeps_outputs_when_metadata_differs() {
    let fresh = [
        convergence_file("demo.d", b"rules"),
        convergence_file("libdemo.rlib", b"fresh archive"),
        convergence_file("libdemo.rmeta", b"fresh metadata"),
    ];
    let stored = [
        convergence_file("demo.d", b"rules"),
        convergence_file("libdemo.rlib", b"stored archive"),
        convergence_file("libdemo.rmeta", b"stored metadata"),
    ];
    assert_eq!(
        convergence_plan(&fresh, &stored, "demo.d"),
        ConvergencePlan::Keep("the metadata differs")
    );
}

#[test]
fn convergence_keeps_outputs_when_names_differ() {
    let fresh = [
        convergence_file("demo.d", b"rules"),
        convergence_file("libdemo.rlib", b"fresh archive"),
    ];
    let stored = [
        convergence_file("demo.d", b"rules"),
        convergence_file("libdemo-other.rlib", b"stored archive"),
    ];
    assert_eq!(
        convergence_plan(&fresh, &stored, "demo.d"),
        ConvergencePlan::Keep("the output names differ")
    );
    // A missing output is a different set as well.
    assert_eq!(
        convergence_plan(&fresh, &stored[..1], "demo.d"),
        ConvergencePlan::Keep("the output names differ")
    );
}

#[test]
fn convergence_keeps_identical_outputs() {
    let files = [
        convergence_file("demo.d", b"rules"),
        convergence_file("libdemo.rlib", b"archive"),
        convergence_file("libdemo.rmeta", b"metadata"),
    ];
    assert_eq!(
        convergence_plan(&files, &files, "demo.d"),
        ConvergencePlan::Keep("no output differs")
    );
}

#[test]
fn convergence_never_replaces_the_dep_info() {
    let fresh = [
        convergence_file("demo.d", b"this checkout's rules"),
        convergence_file("libdemo.rlib", b"archive"),
        convergence_file("libdemo.rmeta", b"metadata"),
    ];
    let stored = [
        convergence_file("demo.d", b"another checkout's rules"),
        convergence_file("libdemo.rlib", b"archive"),
        convergence_file("libdemo.rmeta", b"metadata"),
    ];
    assert_eq!(
        convergence_plan(&fresh, &stored, "demo.d"),
        ConvergencePlan::Keep("no output differs")
    );
    let stored = [
        convergence_file("demo.d", b"another checkout's rules"),
        convergence_file("libdemo.rlib", b"stored archive"),
        convergence_file("libdemo.rmeta", b"metadata"),
    ];
    assert_eq!(
        convergence_plan(&fresh, &stored, "demo.d"),
        ConvergencePlan::Replace(vec!["libdemo.rlib".into()])
    );
}

#[test]
fn a_compilation_kind_names_what_a_compiler_change_does_not_alter() {
    let kind = |driver: Option<&str>, extra: &[&str]| {
        let arguments: Vec<OsString> = [
            "--crate-name",
            "serde",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "-C",
            "debuginfo=2",
            "-C",
            "metadata=0123456789abcdef",
            "--out-dir",
            "/work/target/debug/deps",
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .map(OsString::from)
        .collect();
        let invocation = RustcInvocation::parse(&arguments).unwrap();
        compilation_kind(&arguments, &invocation, driver)
    };
    let test = kind(None, &["--emit=dep-info,link"]);
    let check = kind(None, &["--emit=dep-info,metadata"]);
    let clippy = kind(
        Some("clippy 0.1.101 (0b4f4a3e1 2026-11-30)"),
        &["--emit=dep-info,metadata"],
    );
    let release = kind(None, &["--emit=dep-info,link", "-C", "opt-level=3"]);
    let other_crate = {
        let arguments: Vec<OsString> = [
            "--crate-name",
            "tokio",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit",
            "dep-info,link",
            "-C",
            "debuginfo=2",
            "-C",
            "metadata=fedcba9876543210",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let invocation = RustcInvocation::parse(&arguments).unwrap();
        compilation_kind(&arguments, &invocation, None)
    };

    assert!(test.starts_with("rustc;lib;dep-info,link;"), "{test}");
    assert!(
        clippy.starts_with("clippy;lib;dep-info,metadata;"),
        "{clippy}"
    );
    // `cargo test` and Clippy compile different kinds, and so do profiles.
    let kinds = BTreeSet::from([&test, &check, &clippy, &release]);
    assert_eq!(kinds.len(), 4, "{kinds:?}");
    // Crates of one kind share it, whatever Cargo's per-compiler metadata hash.
    assert_eq!(test, other_crate);
    // Cargo moves a long command line into a response file.
    let directory = tempfile::tempdir().unwrap();
    let argfile = directory.path().join("rustc-args");
    std::fs::write(
        &argfile,
        "--crate-name\nserde\nsrc/lib.rs\n--crate-type\nlib\n--emit=dep-info,link\n-C\ndebuginfo=2\n-C\nmetadata=0123456789abcdef\n",
    )
    .unwrap();
    let response = vec![OsString::from(format!("@{}", argfile.display()))];
    let invocation = RustcInvocation::parse(&response).unwrap();
    assert_eq!(compilation_kind(&response, &invocation, None), test);
    // An output's path is not part of what it is.
    assert_eq!(
        test,
        kind(
            None,
            &["--emit=dep-info,link=/work/target/debug/deps/libserde.rlib"]
        )
    );
}

#[test]
fn a_compiler_label_is_the_first_line_of_its_version() {
    assert_eq!(
        compiler_label(
            "rustc 1.100.1 (5a2b1c9d0 2026-11-20); commit-hash: 5a2b1c9d0; commit-date: 2026-11-20; LLVM version: 21.1.0"
        ),
        "rustc 1.100.1 (5a2b1c9d0 2026-11-20)"
    );
}

#[test]
fn fresh_incremental_sessions_lift_the_local_thinlto_guard() {
    let optimized: Vec<OsString> = ["-Copt-level=1", "-Ccodegen-units=8"]
        .into_iter()
        .map(OsString::from)
        .collect();
    assert!(!mbx_incremental_is_safe(&optimized, false));
    assert!(mbx_incremental_is_safe(&optimized, true));
    // Higher levels are release-like and keep the refusal on every compiler.
    for level in ["2", "3", "s", "z"] {
        let arguments = vec![OsString::from(format!("-Copt-level={level}"))];
        assert!(!mbx_incremental_is_safe(&arguments, true), "{level}");
    }
    assert!(!mbx_incremental_is_safe(&[OsString::from("-O")], true));
    // Explicit and linker-plugin LTO stay refused whatever the compiler.
    for flag in ["-Clto=thin", "-Clto", "-Clinker-plugin-lto"] {
        let arguments = vec![OsString::from("-Copt-level=1"), OsString::from(flag)];
        assert!(!mbx_incremental_is_safe(&arguments, true), "{flag}");
    }
}

#[test]
fn only_compilers_with_fresh_sessions_are_recognized() {
    for version in [
        "rustc 1.100.0 (abc 2026-12-01)",
        "rustc 1.100.1 (abc 2026-12-10)",
        "rustc 1.100.0-beta.2 (abc 2026-11-20)",
        "rustc 1.101.0-nightly (abc 2026-12-15)",
        "rustc 1.101.0-beta.1 (abc 2026-12-15)",
        "rustc 2.0.0 (abc 2030-01-01)",
    ] {
        assert!(release_builds_sessions_from_scratch(version), "{version}");
    }
    for version in [
        "rustc 1.99.1 (abc 2026-11-01)",
        "rustc 1.100.0-nightly (abc 2026-10-01)",
        "rustc 1.100.0-dev",
        "rustc 1.9.0 (abc 2020-01-01)",
        "rustc nonsense",
        "rustc 1.100 (abc 2026-12-01)",
        "rustc 1.100.invalid (abc 2026-12-01)",
        "rustc 1.100.0foo (abc 2026-12-01)",
        "",
    ] {
        assert!(!release_builds_sessions_from_scratch(version), "{version}");
    }
}

#[test]
fn a_cwd_remapped_compile_is_given_no_argument_naming_its_checkout() {
    let compile = |root: &str, shared: bool| {
        let root = Path::new(root);
        let mut remaps = vec![(
            root.join("target/debug/build/fixture-1/out"),
            "${target}/debug/build/fixture-1/out".to_string(),
        )];
        if shared {
            remaps.insert(0, (root.to_path_buf(), "${workspace}".to_string()));
        }
        let portable = Portable {
            mappings: vec![PathMapping::new(root, "workspace")],
            remaps,
            build_script_inputs: None,
        };
        let applied = portable.applied_to(&[OsString::from("src/lib.rs")]);
        portable.for_cwd_remap(&applied, root)
    };
    for (shared, expected) in [(true, "${workspace}"), (false, ".")] {
        let (first, prefix) = compile("/first", shared);
        assert_eq!(prefix, expected);
        assert_eq!(first, [OsString::from("src/lib.rs")]);
        assert_eq!(compile("/second", shared), (first, prefix));
    }
}

#[test]
fn a_program_is_told_from_a_library() {
    let program = |values: &[&str]| {
        compiles_a_program(&values.iter().map(OsString::from).collect::<Vec<_>>())
    };
    assert!(program(&["--crate-type", "bin"]));
    assert!(program(&["--test", "src/lib.rs"]));
    assert!(program(&["--cfg", "test", "tests/plain.rs"]));
    assert!(!program(&["--crate-type", "lib"]));
    assert!(!program(&["--crate-type=lib", "--cfg", "test"]));
    assert!(!program(&["src/lib.rs"]));
}

/// The flag is the same for every generated tree, and what rustc records
/// under it translates back to the tree.
#[test]
fn remapping_every_out_dir_does_not_name_the_tree() {
    let root = Path::new("/cache/out-dirs/v1");
    let compile = |digest: &str| {
        let out_dir = root.join(digest);
        let mut portable = Portable {
            mappings: vec![PathMapping::new(&out_dir, "out_dir")],
            remaps: vec![(out_dir, "${out_dir}".to_string())],
            build_script_inputs: None,
        };
        portable.remap_every_out_dir();
        portable
    };
    let (first, second) = (compile("aaaa"), compile("bbbb"));
    assert_eq!(first.remaps, second.remaps);
    assert_eq!(
        first.applied_to(&[]),
        ["--remap-path-prefix=/cache/out-dirs/v1=${out_dirs}"]
    );
    let restored =
        OutputPaths::new(&first.mappings).denormalize(b" --> ${out_dirs}/aaaa/gen.rs:1:1\n");
    assert_eq!(
        String::from_utf8(restored).unwrap(),
        format!(" --> {}/aaaa/gen.rs:1:1\n", root.display())
    );
    // The key still names the tree for the variable.
    assert_eq!(
        normalize_mapped_path(&root.join("aaaa/gen.rs"), root, &first.mappings).unwrap(),
        "${out_dir}/gen.rs"
    );
}

/// A shared root above the working directory is not what the working
/// directory's remap stands for, so its flag stays.
#[test]
fn a_cwd_remap_below_the_workspace_root_keeps_the_root_flag() {
    let root = Path::new("/workspace");
    let portable = Portable {
        mappings: vec![PathMapping::new(root, "workspace")],
        remaps: vec![(root.to_path_buf(), "${workspace}".to_string())],
        build_script_inputs: None,
    };
    let applied = portable.applied_to(&[OsString::from("src/lib.rs")]);
    assert_eq!(
        portable.for_cwd_remap(&applied, &root.join("member")),
        (applied.clone(), ".")
    );
}

/// The working directory's remap only covers its own spelling, so a root flag
/// written another way stays.
#[test]
fn a_cwd_remap_keeps_a_root_flag_spelled_another_way() {
    let root = Path::new("/workspace");
    let portable = Portable {
        mappings: vec![PathMapping::new(root, "workspace")],
        remaps: vec![(PathBuf::from("/alias"), "${workspace}".to_string())],
        build_script_inputs: None,
    };
    let applied = portable.applied_to(&[OsString::from("src/lib.rs")]);
    assert_eq!(
        portable.for_cwd_remap(&applied, root),
        (applied.clone(), "${workspace}")
    );
}

#[test]
fn a_cwd_remapped_compile_names_its_output_directory_relative_to_the_checkout() {
    let compile = |root: &str| {
        let root = std::env::temp_dir().join(root);
        let deps = root.join("target").join("deps");
        let joined = format!("--out-dir={}", deps.display());
        let split = [OsString::from("--out-dir"), deps.into_os_string()];
        let mut arguments = vec![OsString::from(joined)];
        arguments.extend(split);
        RelativeOutDir::new(arguments, &root, None)
            .arguments
            .clone()
    };
    let relative = Path::new("target").join("deps");
    assert_eq!(
        compile("first"),
        [
            OsString::from(format!("--out-dir={}", relative.display())),
            OsString::from("--out-dir"),
            relative.into_os_string(),
        ]
    );
    assert_eq!(compile("first"), compile("second"));
}

#[test]
fn the_output_directory_cargo_passed_is_put_back() {
    let arguments = |values: &[&str]| values.iter().map(OsString::from).collect::<Vec<_>>();
    let given = arguments(&["--out-dir", "/work/target/debug/deps", "src/main.rs"]);
    let mut respelled = arguments(&["--out-dir", "/cache/debug/deps", "src/main.rs"]);
    assert!(restore_out_dir(&mut respelled, &given));
    assert_eq!(respelled, given);
    assert!(!restore_out_dir(&mut respelled, &given));

    let joined = arguments(&["--out-dir=/work/target/debug/deps"]);
    let mut respelled = arguments(&["--out-dir=/cache/debug/deps"]);
    assert!(restore_out_dir(&mut respelled, &joined));
    assert_eq!(respelled, joined);
}

#[test]
fn an_output_directory_outside_the_working_directory_stays_absolute() {
    let root = std::env::temp_dir().join("checkout");
    let outside = std::env::temp_dir().join("shared-target");
    let arguments = vec![OsString::from("--out-dir"), outside.into_os_string()];
    let given = RelativeOutDir::new(arguments.clone(), &root, None);
    assert_eq!(given.arguments, arguments);
}

/// Cargo moves a long command line into an `@argfile`.
#[test]
fn a_cwd_remapped_compile_rewrites_its_output_directory_in_a_response_file() {
    let checkout = tempfile::tempdir().unwrap();
    let root = checkout.path();
    let deps = root.join("target").join("deps");
    let original = root.join("arguments");
    let contents = format!("--crate-name\nfixture\n--out-dir\n{}\n", deps.display());
    std::fs::write(&original, &contents).unwrap();
    let mut flag = OsString::from("@");
    flag.push(&original);

    let given = RelativeOutDir::new(vec![flag], root, None);
    let rewritten = profile_arguments(&given.arguments);
    assert_eq!(
        rewritten,
        [
            OsString::from("--crate-name"),
            OsString::from("fixture"),
            OsString::from("--out-dir"),
            Path::new("target").join("deps").into_os_string(),
        ]
    );
    // Cargo's own file is left as it wrote it.
    assert_eq!(std::fs::read_to_string(&original).unwrap(), contents);
}

/// The dep-info is cached and restored into other target layouts, so it has to
/// name its outputs by the path Cargo passed.
#[test]
fn a_cwd_remapped_compile_leaves_dep_info_naming_absolute_outputs() {
    let checkout = tempfile::tempdir().unwrap();
    let root = checkout.path();
    let deps = root.join("my target").join("deps");
    let arguments = vec![OsString::from("--out-dir"), deps.clone().into_os_string()];
    let given = RelativeOutDir::new(arguments, root, None);
    let relative = Path::new("my target").join("deps");
    let dep_info = root.join("demo.d");
    let written = |out_dir: &Path| {
        format!(
            "{}: src/lib.rs\n\n{}: src/lib.rs\n\nsrc/lib.rs:\n",
            out_dir.join("demo.d").display(),
            out_dir.join("libdemo.rlib").display(),
        )
    };
    std::fs::write(&dep_info, written(&relative)).unwrap();

    given.finish(&dep_info).unwrap();

    assert_eq!(std::fs::read_to_string(&dep_info).unwrap(), written(&deps));
}

#[test]
fn a_relative_output_directory_is_never_read_as_a_response_file() {
    let root = std::env::temp_dir().join("checkout");
    let deps = root.join("@target").join("deps");
    let arguments = vec![OsString::from("--out-dir"), deps.into_os_string()];
    let given = RelativeOutDir::new(arguments, &root, None);
    assert_eq!(
        given.arguments[1],
        Path::new(".").join("@target").join("deps")
    );
}

#[test]
fn unpacked_debug_info_keeps_an_absolute_output_directory_outside_apple() {
    let root = std::env::temp_dir().join("checkout");
    let arguments = vec![
        OsString::from("--out-dir"),
        root.join("target").into_os_string(),
        OsString::from("-C"),
        OsString::from("split-debuginfo=unpacked"),
    ];
    let linux = RelativeOutDir::new(arguments.clone(), &root, Some("x86_64-unknown-linux-gnu"));
    assert_eq!(linux.arguments, arguments);
    let apple = RelativeOutDir::new(arguments, &root, Some("aarch64-apple-darwin"));
    assert_eq!(apple.arguments[1], "target");
}

#[test]
fn the_working_directory_is_remapped_only_where_state_survives_it() {
    let arguments = |values: &[&str]| values.iter().map(OsString::from).collect::<Vec<_>>();
    let stable = "rustc 1.100.0 (abc 2026-11-12)";
    let nightly = "rustc 1.101.0-nightly (abc 2026-10-01)";
    let policy = |version, values: &[&str]| cwd_remap_policy(version, &arguments(values), false);
    assert_eq!(policy(stable, &[]), Some(CwdRemap { bootstrap: true }));
    assert_eq!(policy(nightly, &[]), Some(CwdRemap { bootstrap: false }));
    assert_eq!(
        policy(nightly, &["-Zthreads=8"]),
        Some(CwdRemap { bootstrap: false })
    );
    assert_eq!(policy("rustc 1.99.0 (abc 2026-10-01)", &[]), None);
    assert_eq!(policy(stable, &["-Zthreads=8"]), None);
    assert_eq!(policy(stable, &["-Z", "threads=8"]), None);
    assert_eq!(policy(nightly, &["-Zremap-cwd-prefix=/x"]), None);
    assert_eq!(cwd_remap_policy(stable, &[], true), None);
}

#[test]
fn a_dep_info_record_of_the_bootstrap_variable_is_noticed() {
    let directory = tempfile::tempdir().unwrap();
    let dep_info = directory.path().join("demo.d");
    for (text, read) in [
        ("# env-dep:RUSTC_BOOTSTRAP\n", true),
        ("# env-dep:RUSTC_BOOTSTRAP=1\n", true),
        ("# env-dep:RUSTC_BOOTSTRAP_X=1\n", false),
        ("demo.rlib: src/lib.rs\n", false),
    ] {
        std::fs::write(&dep_info, text).unwrap();
        assert_eq!(reads_bootstrap(&dep_info), read, "{text}");
    }
}

#[test]
fn a_bypassed_compilation_unlinks_the_read_only_outputs_it_will_write() {
    let directory = tempfile::tempdir().unwrap();
    let dylib = format!(
        "{}demo-0a1b{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let mut names = vec![dylib, "demo-0a1b.d".into(), "libdemo-0a1b.rmeta".into()];
    names.push("libother-0a1b.rlib".into());
    let store = directory.path().join("store");
    std::fs::write(&store, b"object").unwrap();
    let mut permissions = std::fs::metadata(&store).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&store, permissions).unwrap();
    for name in &names {
        std::fs::hard_link(&store, directory.path().join(name)).unwrap();
    }

    let mut arguments = [
        "--crate-name",
        "demo",
        "--crate-type",
        "proc-macro",
        "--emit=dep-info,link",
        "-C",
        "extra-filename=-0a1b",
        // Unknown to the parser, which is one way to bypass.
        "-Zunmodelled",
        "--out-dir",
    ]
    .map(OsString::from)
    .to_vec();
    arguments.push(directory.path().into());
    clear_linked_outputs_before_bypass(OsStr::new("rustc"), &arguments);

    let left: Vec<bool> = names
        .iter()
        .map(|name| directory.path().join(name).exists())
        .collect();
    // Metadata was not asked for, and the last file is another unit's.
    assert_eq!(left, [false, false, true, true]);
    assert_eq!(std::fs::read(&store).unwrap(), b"object");
}

#[test]
fn a_bypass_asks_rustc_what_only_the_source_declares() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("lib.rs");
    std::fs::write(
        &source,
        "#![crate_name = \"real\"]\n#![crate_type = \"rlib\"]\n",
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let arguments = [source.into_os_string()];
    assert_eq!(
        declared_in_source(&rustc, &arguments),
        ["--crate-name", "real", "--crate-type", "rlib"].map(OsString::from)
    );
}

#[test]
fn a_bypass_reads_output_paths_in_every_spelling() {
    let paths = |arguments: &[&str]| {
        bypassed_output_paths(&arguments.iter().map(OsString::from).collect::<Vec<_>>())
    };
    assert_eq!(
        paths(&[
            "--crate-name=demo",
            "--codegen=extra-filename=-1",
            "--out-dir=out",
            "--emit",
            "metadata,dep-info=deps/demo.d",
        ]),
        [
            PathBuf::from("out").join("libdemo-1.rmeta"),
            PathBuf::from("deps/demo.d"),
        ]
    );
    let linked =
        |target: &str| paths(&["src/my-tool.rs", "--crate-type", "bin", "--target", target]);
    assert_eq!(
        linked("x86_64-unknown-linux-gnu"),
        [PathBuf::from("my_tool")]
    );
    assert!(linked("my-board").contains(&PathBuf::from("my_tool.exe")));
    assert_eq!(
        linked("x86_64-pc-windows-msvc"),
        ["my_tool.exe", "my_tool.lib", "my_tool.exp", "my_tool.pdb"].map(PathBuf::from)
    );
    assert_eq!(
        paths(&["--crate-name", "demo", "-o", "bin/demo"]),
        [PathBuf::from("bin/demo")]
    );
    assert_eq!(
        paths(&["src/demo.rs", "-obin/demo"]),
        [PathBuf::from("bin/demo")]
    );
    let remapped = paths(&[
        "demo.rs",
        "--remap-path-prefix",
        "/a=b.rs",
        "--emit=metadata",
    ]);
    assert_eq!(remapped, [PathBuf::from("libdemo.rmeta")]);
    let rlib = paths(&["demo.rs", "--sysroot", "tools.rs", "--crate-type", "rlib"]);
    assert_eq!(rlib, [PathBuf::from("libdemo.rlib")]);
    assert_eq!(
        paths(&["demo.rs", "--emit=metadata=out/a.rmeta", "-o", "unused"]),
        [PathBuf::from("out/a.rmeta")]
    );
    assert!(paths(&["demo.rs", "-o", "-", "--emit=dep-info=-,link"]).is_empty());
    assert_eq!(
        paths(&["demo.rs", "--emit=dep-info,metadata", "-o", "out/name.bin"]),
        [
            PathBuf::from("out").join("name.d"),
            PathBuf::from("out").join("libname.rmeta"),
        ]
    );
    assert_eq!(
        paths(&[
            "demo.rs",
            "--crate-type=rlib",
            "--emit=metadata,link",
            "-oout/name"
        ]),
        [
            PathBuf::from("out").join("libname.rmeta"),
            PathBuf::from("out").join("libdemo.rlib"),
        ]
    );
    assert_eq!(
        paths(&["demo.rs", "--emit=metadata=old", "--emit=metadata=new"]),
        [PathBuf::from("new")]
    );
    assert_eq!(
        paths(&[
            "demo.rs",
            "--emit=metadata,dep-info",
            "-oout/name",
            "-Cextra-filename=-abc"
        ]),
        [
            PathBuf::from("out").join("libname-abc.rmeta"),
            PathBuf::from("out").join("name-abc.d"),
        ]
    );
}

#[test]
fn a_source_list_that_cannot_be_read_is_not_taken_for_clean() {
    let directory = tempfile::tempdir().unwrap();
    let dep_info = directory.path().join("widget.d");
    let any = |succeeded, answer| {
        compiled_from_any(&dep_info, directory.path(), succeeded, |files| {
            assert_eq!(files, [directory.path().join("src/main.rs")]);
            answer
        })
    };
    // rustc failed before it could write any, or should have written one.
    assert!(!any(false, true));
    assert!(any(true, false));
    // Not UTF-8, as a path in it need not be.
    std::fs::write(&dep_info, b"widget: src/\xff.rs\n").unwrap();
    assert!(any(false, false));
    assert!(any(true, false));
    std::fs::write(&dep_info, "widget: src/main.rs\n").unwrap();
    for succeeded in [false, true] {
        assert!(any(succeeded, true));
        assert!(!any(succeeded, false));
    }
}

/// rustc links unchanged metadata out of its state with the time it has there.
#[test]
fn saved_metadata_is_made_current_before_the_compiler_starts() {
    let checkout = tempfile::tempdir().unwrap();
    let unit = checkout.path().join("unit");
    let old = SystemTime::now() - std::time::Duration::from_secs(3600);
    let saved = |session: &str, file: &str| {
        let session = unit.join("widget-0abc").join(session);
        std::fs::create_dir_all(&session).unwrap();
        let path = session.join(file);
        std::fs::write(&path, b"saved").unwrap();
        crate::materialize::set_modified(&path, old).unwrap();
        path
    };
    let metadata = saved("s-1-a-finished", "metadata.rmeta");
    let object = saved("s-1-a-finished", "widget.o");
    let unfinished = saved("s-2-b-working", "metadata.rmeta");
    let is_old = |path: &Path| {
        let modified = std::fs::metadata(path).unwrap().modified().unwrap();
        modified < old + std::time::Duration::from_secs(1800)
    };

    assert!(state_is_usable(&unit));

    assert!(!is_old(&metadata));
    assert!(is_old(&object));
    assert!(is_old(&unfinished));
}

/// The time of an unreadable file cannot be set, so its state has to go. When
/// the directory is read-only too, the compiler is kept away from it.
#[cfg(unix)]
#[test]
fn state_whose_metadata_stays_old_is_not_used() {
    use std::os::unix::fs::PermissionsExt as _;

    let checkout = tempfile::tempdir().unwrap();
    let unit = checkout.path().join("unit");
    let krate = unit.join("widget-0abc");
    let session = krate.join("s-1-a-finished");
    let metadata = session.join("metadata.rmeta");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(&metadata, b"saved").unwrap();
    std::fs::write(krate.join("s-1-a.lock"), b"").unwrap();
    let set_mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(&metadata, 0o000);
    if std::fs::File::open(&metadata).is_ok() {
        // Root is refused nothing.
        return;
    }

    set_mode(&session, 0o555);
    set_mode(&krate, 0o555);
    let usable = state_is_usable(&unit);
    set_mode(&krate, 0o755);
    set_mode(&session, 0o755);
    assert!(!usable);
    assert!(metadata.exists());

    assert!(state_is_usable(&unit));
    assert!(!session.exists());
}

/// A compile can wait long for its turn, and collection does not wait for it.
#[test]
fn state_is_read_again_as_the_compiler_starts() {
    let checkout = tempfile::tempdir().unwrap();
    let unit = checkout.path().join("unit");
    let session = unit.join("widget-0abc/s-1-a-finished");
    std::fs::create_dir_all(&session).unwrap();
    let state = |source: &str| {
        Some(IncrementalState {
            source: source.into(),
            reason: None,
        })
    };
    let launch = |planned| {
        let state = state_at_launch(Some(&unit), planned).unwrap();
        (state.source, state.reason)
    };
    assert_eq!(launch(state("existing")), ("existing".into(), None));
    assert_eq!(launch(state("fetched")), ("fetched".into(), None));
    // Another build filled it.
    assert_eq!(
        launch(Some(cold_state("no-earlier-state"))),
        ("existing".into(), None)
    );
    // It was emptied meanwhile.
    std::fs::remove_dir_all(unit.join("widget-0abc")).unwrap();
    assert_eq!(
        launch(state("existing")),
        ("cold".into(), Some("no-earlier-state".into()))
    );
    assert_eq!(
        launch(state("existing")),
        ("cold".into(), Some("no-finished-session".into()))
    );
    assert_eq!(state_at_launch(None, None), None);
}

#[test]
fn the_oso_prefix_is_found_ahead_of_appended_remaps() {
    let arguments = [
        "-Clink-arg=-Wl,-oso_prefix,/first/",
        "-Clink-arg=-Wl,-oso_prefix,/last/",
        "--remap-path-prefix=/home/me=~",
    ]
    .map(OsString::from);
    assert_eq!(appended_oso_prefix(&arguments), Some("/last/"));
    assert_eq!(appended_oso_prefix(&arguments[2..]), None);
}

#[test]
fn a_bare_target_name_resolves_to_the_specification_rustc_reads() {
    let directory = tempfile::tempdir().unwrap();
    let specs = directory.path().join("specs");
    let sysroot = directory.path().join("sysroot");
    let in_sysroot = sysroot.join("lib/rustlib/mine");
    std::fs::create_dir_all(&specs).unwrap();
    std::fs::create_dir_all(&in_sysroot).unwrap();
    let named = |target| {
        named_target(
            OsStr::new("rustc"),
            Some(target),
            Some(&sysroot),
            Some(specs.as_os_str()),
        )
    };
    assert_eq!(named("mine"), NamedTarget::BuiltIn);
    std::fs::write(in_sysroot.join("target.json"), "{}").unwrap();
    assert_eq!(
        named("mine"),
        NamedTarget::Specification(in_sysroot.join("target.json"))
    );
    std::fs::write(specs.join("mine.json"), "{}").unwrap();
    assert_eq!(
        named("mine"),
        NamedTarget::Specification(specs.join("mine.json"))
    );
    assert_eq!(named("specs/mine.json"), NamedTarget::BuiltIn);
}

#[test]
fn changing_a_library_in_an_explicit_sysroot_changes_its_digest() {
    let directory = tempfile::tempdir().unwrap();
    let sysroot = directory.path();
    let library = |target: &str| {
        let path = sysroot.join("lib/rustlib").join(target).join("lib");
        std::fs::create_dir_all(&path).unwrap();
        path.join("libcore.rlib")
    };
    let digest = |target| sysroot_libraries(sysroot, target, "host").unwrap();
    std::fs::write(library("host"), "one").unwrap();
    std::fs::write(library("mine"), "one").unwrap();

    let host = digest(None);
    let custom = digest(Some("mine"));
    assert_ne!(host, custom);
    assert_eq!(custom, digest(Some("specs/mine.json")));

    std::fs::write(library("mine"), "two").unwrap();
    assert_eq!(host, digest(None));
    assert_ne!(custom, digest(Some("mine")));
    // Procedural macros load the host's.
    let custom = digest(Some("mine"));
    std::fs::write(library("host"), "two").unwrap();
    assert_ne!(custom, digest(Some("mine")));
}

#[cfg(unix)]
#[test]
fn only_a_path_that_stays_in_the_store_is_known_by_its_text() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let rust = store.join("hash-rust");
    let mutable = directory.path().join("mutable");
    std::fs::create_dir_all(&rust).unwrap();
    std::fs::create_dir_all(&mutable).unwrap();
    assert!(named_in_store(&rust, &store));
    assert!(!named_in_store(&mutable, &store));
    assert!(!named_in_store(&store.join("../mutable"), &store));

    std::os::unix::fs::symlink(&mutable, store.join("leaves")).unwrap();
    assert!(!named_in_store(&store.join("leaves"), &store));
    let result = directory.path().join("result");
    std::os::unix::fs::symlink(&rust, &result).unwrap();
    assert!(!named_in_store(&result, &store));
    assert!(!named_in_store(&store.join("../result"), &store));
    std::os::unix::fs::symlink(&result, store.join("alias")).unwrap();
    assert!(!named_in_store(&store.join("alias"), &store));
}

#[test]
fn variables_that_add_linker_options_are_found() {
    let set = |wanted: &'static str, value: &'static str| {
        linker_option_variable(move |name| (name == wanted).then(|| value.into()))
    };
    assert_eq!(set("LINK", "/VERSION:2.0"), Some("LINK"));
    assert_eq!(set("_LINK_", "/DEBUG"), Some("_LINK_"));
    assert_eq!(set("LINK", ""), None);
    assert_eq!(set("LIB", "C:\\lib"), None);
}

#[test]
fn a_downloaded_crate_may_assemble_a_file_only_without_a_build_script() {
    const CHILD_ENV: &str = "MBX_TEST_DOWNLOADED_ASSEMBLY";
    let name = "rustc::tests::a_downloaded_crate_may_assemble_a_file_only_without_a_build_script";
    if let Some(expected) = std::env::var_os(CHILD_ENV) {
        let source = std::env::current_dir().unwrap().join("lib.rs");
        let refused = refuse_untracked_assembly(&source, std::iter::once(source.as_path()));
        assert_eq!(refused.is_err(), expected == "refused");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let out_dir = home.path().join("out");
    for (package, out_dir, expected) in [
        ("registry/src/index/one-1.0.0", None, "cached"),
        ("registry/src/index/two-1.0.0", Some(&out_dir), "refused"),
        ("elsewhere", None, "refused"),
    ] {
        let package = home.path().join(package);
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("lib.rs"),
            "core::arch::global_asm!(\".incbin \\\"blob\\\"\");",
        )
        .unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([name, "--exact"])
            .current_dir(&package)
            .env(CHILD_ENV, expected)
            .env("CARGO_HOME", home.path())
            .env_remove("OUT_DIR");
        if let Some(out_dir) = out_dir {
            command.env("OUT_DIR", out_dir);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}: {}",
            package.display(),
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn an_artifact_is_heard_only_when_its_notification_was_sent() {
    let notification = br#"{"artifact":"libbase.rmeta","emit":"metadata"}"#;
    assert!(!Heard::Nothing.an_artifact(notification));
    assert!(Heard::Notifications.an_artifact(notification));
    assert!(!Heard::Notifications.an_artifact(b"warning: unused"));
    // Another attempt printed what was heard.
    assert!(!Heard::Lines(b"warning: unused".to_vec()).an_artifact(notification));
    assert!(Heard::Lines(notification.to_vec()).an_artifact(b"warning: unused"));
}
