use super::*;
use crate::build_server::InputFile;

fn sandbox<'a>(roots: &'a [PathBuf], work: &'a Path, outputs: &'a [PathBuf]) -> Sandbox<'a> {
    Sandbox {
        roots,
        work,
        writable: outputs.iter().filter_map(|path| path.parent()).collect(),
    }
}

fn bubblewrap_works() -> bool {
    Command::new("bwrap")
        .args(["--unshare-pid", "--ro-bind", "/", "/", "--dev", "/dev"])
        .args(["--proc", "/proc", "true"])
        .output()
        .is_ok_and(|output| output.status.success())
}

#[test]
fn an_output_the_compiler_replaced_with_a_link_is_not_read() {
    let scratch = tempfile::tempdir().unwrap();
    let scratch = scratch.path().canonicalize().unwrap();
    // Files of this machine's own, which no sandbox showed the compiler.
    std::fs::create_dir_all(scratch.join("private")).unwrap();
    std::fs::write(scratch.join("private/key"), "this machine's own").unwrap();
    std::fs::write(scratch.join("private/libdemo.d"), "this machine's own").unwrap();
    let work = scratch.join("work");
    let roots = [PathBuf::from("/client/target")];
    let rlib = PathBuf::from("/client/target/out/libdemo.rlib");
    let metadata = PathBuf::from("/client/target/out/libdemo.rmeta");
    let dep_info = PathBuf::from("/client/target/linked/libdemo.d");
    let outputs = [rlib.clone(), metadata.clone(), dep_info.clone()];
    let sandbox = sandbox(&roots, &work, &outputs);
    std::fs::create_dir_all(work.join("r0/out")).unwrap();
    std::fs::write(work.join("r0/out/libdemo.rlib"), "built").unwrap();
    std::os::unix::fs::symlink(
        scratch.join("private/key"),
        work.join("r0/out/libdemo.rmeta"),
    )
    .unwrap();
    std::os::unix::fs::symlink(scratch.join("private"), work.join("r0/linked")).unwrap();

    assert!(sandbox.holds(&rlib));
    let mut built = String::new();
    sandbox
        .open_output(&rlib)
        .unwrap()
        .read_to_string(&mut built)
        .unwrap();
    assert_eq!(built, "built");

    // A link where the file should be.
    assert!(!sandbox.holds(&metadata));
    assert!(sandbox.open_output(&metadata).is_err());
    // A link where its directory should be.
    assert!(sandbox.open_output(&dep_info).is_err());
}

#[test]
fn the_compiler_can_write_its_outputs_and_cannot_change_a_stored_input() {
    if !bubblewrap_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let scratch = scratch.path().canonicalize().unwrap();
    let store = InputStore::new(scratch.join("inputs"), &scratch.join("work")).unwrap();
    let content = b"what the client sent\n";
    let digest = CacheDigest::blake3(content);
    store.receive(&digest, &mut &content[..]).unwrap();

    let source = PathBuf::from("/client/package/src/lib.rs");
    let dependency = PathBuf::from("/client/target/out/libdependency.rmeta");
    let output = PathBuf::from("/client/target/out/libdemo.rmeta");
    let input = |path: &Path| InputFile {
        path: path.to_path_buf(),
        digest: digest.clone(),
        executable: false,
    };
    let execute = Execute {
        working_dir: PathBuf::from("/client/package"),
        roots: vec![
            PathBuf::from("/client/package"),
            PathBuf::from("/client/target"),
        ],
        // One input where the compiler only reads, and one in the directory
        // it writes its outputs into.
        files: vec![input(&source), input(&dependency)],
        outputs: vec![output.clone()],
        ..Execute::default()
    };
    let work = scratch.join("work");
    let sandbox = sandbox(&execute.roots, &work, &execute.outputs);
    sandbox.populate(&execute, &store).unwrap();
    let toolchain = Toolchain {
        server: PathBuf::from("/usr"),
        client: PathBuf::from("/client/toolchain"),
        hide_rust_src: false,
    };
    // What a hostile proc macro would try: make each input writable and
    // overwrite it. Only the last command decides the exit status.
    let script = "chmod u+w /client/package/src/lib.rs; \
                  echo changed > /client/package/src/lib.rs; \
                  chmod u+w /client/target/out/libdependency.rmeta; \
                  echo changed > /client/target/out/libdependency.rmeta; \
                  echo built > /client/target/out/libdemo.rmeta";
    let ran = sandbox
        .command(&toolchain, &[("PATH".into(), "/usr/bin:/bin".into())])
        .unwrap()
        .args(["--", "sh", "-c", script])
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );

    let read = |path: PathBuf| std::fs::read(path).unwrap();
    assert_eq!(read(store.plain_path(&digest)), content);
    assert_eq!(read(sandbox.locate(&source).unwrap()), content);
    // Its own copy, which it may do what it likes with.
    assert_eq!(read(sandbox.locate(&dependency).unwrap()), b"changed\n");
    assert_eq!(read(sandbox.locate(&output).unwrap()), b"built\n");
}

#[test]
fn the_clients_environment_reaches_the_compiler_and_no_command_line() {
    if !bubblewrap_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let work = scratch.path().canonicalize().unwrap();
    let sandbox = sandbox(&[], &work, &[]);
    let toolchain = Toolchain {
        server: PathBuf::from("/usr"),
        client: PathBuf::from("/client/toolchain"),
        hide_rust_src: false,
    };
    let environment = [
        ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ("DATABASE".to_owned(), "a value\nof two lines".to_owned()),
        ("EMPTY".to_owned(), String::new()),
    ];
    let mut command = sandbox.command(&toolchain, &environment).unwrap();
    // The outer process's command line, which every local user can read, and
    // the files the compiler was started with.
    command.args([
        "--",
        "sh",
        "-c",
        "printf '%s|%s|' \"$DATABASE\" \"${EMPTY-unset}\"; \
         for file in /proc/$$/fd/*; do readlink \"$file\"; done; echo done; read -r _",
    ]);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = child.stdout.take().unwrap();
    let mut seen = Vec::new();
    let mut byte = [0];
    // Up to the last thing the shell prints before it waits.
    while !seen.ends_with(b"done\n") && output.read(&mut byte).unwrap() == 1 {
        seen.push(byte[0]);
    }
    let command_line = std::fs::read(format!("/proc/{}/cmdline", child.id())).unwrap();
    drop(child.stdin.take());
    let mut rest = String::new();
    output.read_to_string(&mut rest).unwrap();
    assert!(child.wait().is_ok());

    let seen = String::from_utf8(seen).unwrap() + &rest;
    let (values, files) = seen.rsplit_once('|').unwrap();
    assert_eq!(values, "a value\nof two lines|");
    // The shell's own listing of the directory is closed by the time it
    // looks, so anything named here was passed to it.
    assert!(!files.contains("mbx-environment"), "{files}");
    let command_line = String::from_utf8_lossy(&command_line);
    assert!(command_line.starts_with("bwrap"), "{command_line}");
    assert!(!command_line.contains("of two lines"), "{command_line}");
}

#[test]
fn a_command_started_again_passes_the_environment_again() {
    // Stands in for bubblewrap: prints what it reads from the descriptor. Not
    // `sh`, since dash takes no descriptor above 9 here, and not a path under
    // `/proc/self/fd`, which would open the file anew at its start.
    let mut command = Command::new("bash");
    command.args(["-c", "cat <&\"$2\"", "bash"]);
    pass_environment(&mut command, &[("NAME".to_owned(), "value".to_owned())]).unwrap();
    for _ in 0..2 {
        assert_eq!(command.output().unwrap().stdout, b"--setenv\0NAME\0value\0");
    }
}

#[test]
fn a_variable_cannot_add_an_option_to_the_sandbox() {
    for (name, value) in [("NAME", "x\0--bind\0/\0/"), ("NAME\0x\0--bind\0/\0/", "x")] {
        let error = pass_environment(
            &mut Command::new("bwrap"),
            &[(name.to_owned(), value.to_owned())],
        )
        .unwrap_err();
        assert!(error.to_string().contains("NUL byte"), "{error}");
    }
}

#[test]
fn a_link_named_through_another_link_is_refused() {
    let request = |symlinks: &[(&str, &str)]| Execute {
        working_dir: PathBuf::from("/client/package"),
        roots: vec![PathBuf::from("/client/package")],
        symlinks: symlinks
            .iter()
            .map(|(path, target)| (PathBuf::from(path), PathBuf::from(target)))
            .collect(),
        ..Execute::default()
    };
    // Wherever they lead, links beside each other stay in the sandbox.
    validate(&request(&[
        ("/client/package/shared", "../elsewhere"),
        ("/client/package/shared-too", "/etc"),
    ]))
    .unwrap();
    // In either order.
    for links in [
        [
            ("/client/package/out", "/tmp"),
            ("/client/package/out/deep/planted", "x"),
        ],
        [
            ("/client/package/out/deep/planted", "x"),
            ("/client/package/out", "/tmp"),
        ],
    ] {
        let error = validate(&request(&links)).unwrap_err();
        assert!(
            error.to_string().contains("through another link"),
            "{error}"
        );
    }
}

fn offer(rustc: &str) -> Offer {
    Offer {
        crate_name: "demo".into(),
        rustc: rustc.into(),
        compiler: "rustc 0.0.0 (no such compiler)".into(),
        host: "x86_64-unknown-linux-gnu".into(),
        rust_src: false,
        arguments: Vec::new(),
        target_refusals: true,
    }
}

#[test]
fn only_the_rustc_of_a_toolchain_is_asked_its_version() {
    let state = tempfile::tempdir().unwrap();
    // Each of these would otherwise be run, outside any sandbox, to ask what
    // compiler it is.
    for rustc in [
        "/usr/bin/env",
        "/home/someone/.rustup/toolchains/stable/bin/../../../../.cargo/bin/rustc",
        "/home/someone/toolchain/sbin/rustc",
        "/home/someone/toolchain/bin/./rustc/../sh",
        "bin/rustc",
    ] {
        let reason = toolchain_for(&offer(rustc), state.path())
            .err()
            .unwrap_or_else(|| panic!("{rustc} was taken for a compiler"))
            .reason;
        assert!(
            reason.contains("is not the `bin/rustc` of a toolchain")
                || reason.contains("is not inside a toolchain"),
            "{rustc}: {reason}"
        );
    }
    // A well-formed path gets as far as looking for the compiler it names.
    let refusal = toolchain_for(&offer("/no/such/toolchain/bin/rustc"), state.path())
        .err()
        .unwrap();
    assert!(
        !refusal.target,
        "a missing compiler is refused whatever the target"
    );
    let reason = refusal.reason;
    assert!(
        reason.contains("no Rust toolchain installed there"),
        "{reason}"
    );
}

#[test]
fn a_toolchain_without_the_targets_standard_library_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let state = tempfile::tempdir().unwrap();
    let toolchain = tempfile::tempdir().unwrap();
    let rustc = toolchain.path().join("bin/rustc");
    std::fs::create_dir_all(rustc.parent().unwrap()).unwrap();
    std::fs::write(
        &rustc,
        "#!/bin/sh\necho 'rustc 0.0.0 (a test compiler)'\necho 'host: x86_64-unknown-linux-gnu'\n",
    )
    .unwrap();
    std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut offer = offer(rustc.to_str().unwrap());
    offer.compiler = "rustc 0.0.0 (a test compiler)".into();

    // For its host it needs no other target.
    assert!(toolchain_for(&offer, state.path()).is_ok());

    for arguments in [
        vec!["--target".to_owned(), "x86_64-pc-windows-gnu".to_owned()],
        vec!["--target=x86_64-pc-windows-gnu".to_owned()],
    ] {
        offer.arguments = arguments;
        let refusal = toolchain_for(&offer, state.path()).err().unwrap();
        assert!(refusal.target);
        let reason = refusal.reason;
        assert!(
            reason.contains("no standard library for `x86_64-pc-windows-gnu`")
                && reason.contains("rustup target add x86_64-pc-windows-gnu"),
            "{reason}"
        );
    }

    // A client that would take this refusal for one of the whole compiler
    // is not refused: it finds out as it did before, from the compiler.
    offer.target_refusals = false;
    assert!(toolchain_for(&offer, state.path()).is_ok());
    offer.target_refusals = true;

    // `-Zbuild-std` brings its own `core` and `std`.
    let target = offer.arguments.clone();
    for external in [
        "noprelude:core=/target/deps/libcore-0123.rlib",
        "noprelude,nounused:core=/target/deps/libcore-0123.rlib",
    ] {
        offer.arguments = target.clone();
        offer
            .arguments
            .extend(["--extern".to_owned(), external.to_owned()]);
        assert!(toolchain_for(&offer, state.path()).is_ok(), "{external}");
    }
    offer.arguments = target;

    std::fs::create_dir_all(
        toolchain
            .path()
            .join("lib/rustlib/x86_64-pc-windows-gnu/lib"),
    )
    .unwrap();
    assert!(toolchain_for(&offer, state.path()).is_ok());

    // A target specification file is no toolchain's to hold.
    offer.arguments = vec!["--target".into(), "/specs/custom.json".into()];
    assert!(toolchain_for(&offer, state.path()).is_ok());
}

#[test]
fn a_compiler_is_killed_once_a_write_to_the_client_runs_out_of_time() {
    use std::os::unix::process::ExitStatusExt;
    // A client that is alive and reads nothing: its end stays open.
    let (taken, given) = std::io::pipe().unwrap();
    let taking = Watch::new();
    taking.each_wait_within(Duration::from_millis(100));
    let mut writer = crate::build_server::Watched {
        inner: never_waiting(given).unwrap(),
        watch: taking.clone(),
    };
    writer.write_all(&vec![0u8; 8 << 20]).unwrap_err();
    assert!(taking.expired());

    // Its request stream is open too, with nothing more on it.
    let (input, _client) = std::io::pipe().unwrap();
    let input = std::fs::File::from(std::os::fd::OwnedFd::from(input));
    let mut compiler = Running::start(Command::new("sleep").arg("60")).unwrap();
    let started = Instant::now();
    compiler.kill_when_gone(input, taking);
    let status = compiler.0.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(started.elapsed() < Duration::from_secs(30));
    drop(taken);
}

#[test]
fn a_compiler_is_left_running_while_the_client_is_there() {
    let (input, _client) = std::io::pipe().unwrap();
    let input = std::fs::File::from(std::os::fd::OwnedFd::from(input));
    let taking = Watch::new();
    taking.each_wait_within(Duration::from_millis(50));
    let mut compiler = Running::start(Command::new("sleep").arg("60")).unwrap();
    compiler.kill_when_gone(input, taking);
    // Longer than both the limit and one look by the watcher.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(compiler.0.try_wait().unwrap().is_none());
}

#[test]
fn inputs_are_not_received_from_a_client_that_stopped_taking_output() {
    let taking = Watch::new();
    taking.each_wait_within(Duration::from_millis(100));
    let mut input = WhileTaking {
        inner: &b"an input"[..],
        taking: &taking,
    };
    let mut first = [0u8; 2];
    input.read_exact(&mut first).unwrap();

    // A write to the client, such as a heartbeat, runs out of time.
    let (_taken, given) = std::io::pipe().unwrap();
    let mut writer = crate::build_server::Watched {
        inner: never_waiting(given).unwrap(),
        watch: taking.clone(),
    };
    writer.write_all(&vec![0u8; 8 << 20]).unwrap_err();

    let error = input.read_exact(&mut first).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
}

#[test]
fn a_missing_sandbox_is_reported_ahead_of_a_missing_target() {
    let missing_target = || {
        Err(Refusal {
            reason: "no standard library for `x86_64-pc-windows-gnu`".into(),
            target: true,
        })
    };
    // Both missing: the sandbox, which covers every target, is reported.
    let refusal = admissible(missing_target(), || Err("no bwrap".into()))
        .err()
        .unwrap();
    assert_eq!(refusal.reason, "no bwrap");
    assert!(!refusal.target);
    // Only the target missing: that refusal stands.
    let refusal = admissible(missing_target(), || Ok(())).err().unwrap();
    assert!(refusal.target);
    assert!(refusal.reason.contains("x86_64-pc-windows-gnu"));
    // A refusal of the whole compiler needs no sandbox check.
    let refusal = admissible(Err("no such compiler".to_owned().into()), || {
        panic!("the sandbox was probed for a compiler that is not here")
    })
    .err()
    .unwrap();
    assert!(!refusal.target);
    // A usable toolchain still needs the sandbox.
    let toolchain = || Toolchain {
        server: "/t".into(),
        client: "/t".into(),
        hide_rust_src: false,
    };
    let refusal = admissible(Ok(toolchain()), || Err("no bwrap".into()))
        .err()
        .unwrap();
    assert!(!refusal.target);
    assert!(admissible(Ok(toolchain()), || Ok(())).is_ok());
}

#[test]
fn an_input_a_compilation_uses_outlives_its_eviction_from_the_store() {
    use super::super::inputs;
    let scratch = tempfile::tempdir().unwrap();
    let scratch = scratch.path().canonicalize().unwrap();
    let state = scratch.join("build-server");
    let root = inputs::inputs_dir(&state);
    let held = b"an input this server already had\n";
    let held_digest = CacheDigest::blake3(held);
    let sent = b"an input the client sends\n";
    let sent_digest = CacheDigest::blake3(sent);
    // Received for an earlier compilation, whose directory is gone.
    InputStore::new(root.clone(), &scratch.join("earlier"))
        .unwrap()
        .receive(&held_digest, &mut &held[..])
        .unwrap();

    let work = inputs::work_dir(&state).join("job-running");
    let store = InputStore::new(root, &work).unwrap();
    assert!(store.claim(&held_digest));
    assert!(!store.claim(&sent_digest), "what is not here is asked for");
    store.receive(&sent_digest, &mut &sent[..]).unwrap();
    assert_eq!(store.added(), sent.len() as u64);

    // `mbx gc` on a disk that is out of space, or a budget of nothing:
    // every input goes from the store while the compilation is between
    // receiving its inputs and laying out its sandbox.
    let _lock = inputs::lock(&state, true).unwrap();
    let outcome = inputs::collect(&state, Some(0), Some(inputs::INPUT_RETENTION), false).unwrap();
    assert_eq!(outcome.removed_inputs, 2);
    assert_eq!(outcome.remaining_inputs, 0);
    assert!(!store.plain_path(&held_digest).exists());
    assert!(!store.plain_path(&sent_digest).exists());
    assert!(work.exists(), "a running compilation's directory stays");

    let file = |path: &str, digest: &CacheDigest, executable: bool| InputFile {
        path: PathBuf::from(path),
        digest: digest.clone(),
        executable,
    };
    let execute = Execute {
        working_dir: PathBuf::from("/client/package"),
        roots: vec![PathBuf::from("/client/package")],
        files: vec![
            file("/client/package/src/lib.rs", &held_digest, false),
            file("/client/package/src/sent.rs", &sent_digest, false),
            file("/client/package/bin/tool", &held_digest, true),
        ],
        ..Execute::default()
    };
    let sandbox = sandbox(&execute.roots, &work, &[]);
    sandbox.populate(&execute, &store).unwrap();
    let read = |path: &str| std::fs::read(sandbox.locate(Path::new(path)).unwrap()).unwrap();
    assert_eq!(read("/client/package/src/lib.rs"), held);
    assert_eq!(read("/client/package/src/sent.rs"), sent);
    assert_eq!(read("/client/package/bin/tool"), held);
    let tool = sandbox
        .locate(Path::new("/client/package/bin/tool"))
        .unwrap();
    assert_eq!(
        std::fs::metadata(tool).unwrap().permissions().mode() & 0o777,
        0o555
    );
}

#[test]
fn using_a_stored_input_marks_it_used() {
    let scratch = tempfile::tempdir().unwrap();
    let scratch = scratch.path().canonicalize().unwrap();
    let store = InputStore::new(scratch.join("inputs"), &scratch.join("job")).unwrap();
    let content = b"used now and then\n";
    let digest = CacheDigest::blake3(content);
    store.receive(&digest, &mut &content[..]).unwrap();
    let stored = store.plain_path(&digest);
    let long_ago = SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
    std::fs::File::open(&stored)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_accessed(long_ago))
        .unwrap();

    let later = InputStore::new(scratch.join("inputs"), &scratch.join("later")).unwrap();
    assert!(later.claim(&digest));

    let used = std::fs::metadata(&stored).unwrap().accessed().unwrap();
    assert!(
        used.elapsed().unwrap() < Duration::from_secs(60),
        "eviction goes by this"
    );
    assert_eq!(later.added(), 0, "nothing was received");
}

#[test]
fn a_damaged_stored_input_is_not_claimed() {
    let scratch = tempfile::tempdir().unwrap();
    let scratch = scratch.path().canonicalize().unwrap();
    let store = InputStore::new(scratch.join("inputs"), &scratch.join("job")).unwrap();
    let content = b"the whole file\n";
    let digest = CacheDigest::blake3(content);
    let stored = store.plain_path(&digest);
    std::fs::create_dir_all(stored.parent().unwrap()).unwrap();
    std::fs::write(&stored, b"the wh").unwrap();

    assert!(!store.claim(&digest));
    assert!(!store.claimed_path(&digest).exists());
    store.receive(&digest, &mut &content[..]).unwrap();
    assert_eq!(std::fs::read(&stored).unwrap(), content);
    assert_eq!(std::fs::read(store.claimed_path(&digest)).unwrap(), content);
}

#[test]
fn using_a_stored_executable_copy_marks_it_used() {
    let scratch = tempfile::tempdir().unwrap();
    let scratch = scratch.path().canonicalize().unwrap();
    let store = InputStore::new(scratch.join("inputs"), &scratch.join("job")).unwrap();
    let content = b"#!/bin/sh\n";
    let digest = CacheDigest::blake3(content);
    store.receive(&digest, &mut &content[..]).unwrap();
    store.path_for(&digest, true).unwrap();
    let stored = store.plain_path(&digest).with_extension("x");
    let long_ago = filetime::FileTime::from_system_time(
        SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60),
    );
    crate::filetime_compat::set_file_atime(&stored, long_ago).unwrap();

    let later = InputStore::new(scratch.join("inputs"), &scratch.join("later")).unwrap();
    assert!(later.claim(&digest));
    later.path_for(&digest, true).unwrap();

    let used = std::fs::metadata(&stored).unwrap().accessed().unwrap();
    assert!(
        used.elapsed().unwrap() < Duration::from_secs(60),
        "eviction goes by this"
    );
}

#[test]
fn a_copy_made_where_a_link_cannot_be_appears_only_whole() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    std::fs::write(&source, b"whole").unwrap();
    let destination = scratch.path().join("destination");

    copy_whole(&source, &destination).unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), b"whole");
    assert_eq!(
        std::fs::read_dir(scratch.path()).unwrap().count(),
        2,
        "no temporary is left behind"
    );
    assert!(
        copy_whole(
            &scratch.path().join("missing"),
            &scratch.path().join("never")
        )
        .is_err()
    );
    assert!(!scratch.path().join("never").exists(), "nothing partial");
}

#[test]
fn what_clients_send_is_closed_to_accounts_the_cache_is_not_shared_with() {
    let scratch = tempfile::tempdir().unwrap();
    let directory = scratch.path().join("build-server");
    std::fs::create_dir(&directory).unwrap();
    for (before, after) in [
        (0o755, 0o700),
        (0o775, 0o770),
        (0o2775, 0o2770),
        (0o750, 0o700),
        (0o700, 0o700),
    ] {
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(before)).unwrap();
        keep_other_accounts_out(&directory).unwrap();
        let mode = std::fs::metadata(&directory).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, after, "{before:o} became {mode:o}");
    }
}
