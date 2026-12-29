use super::*;
use std::path::Path;

#[test]
fn messages_round_trip_with_their_payloads() {
    let mut stream = Vec::new();
    write_message(&mut stream, &Message::Stderr, b"a line\n").unwrap();
    write_message(&mut stream, &Message::Busy, &[]).unwrap();
    write_message_from(&mut stream, &Message::Stderr, &mut &b"streamed"[..], 8).unwrap();
    let mut reader = stream.as_slice();
    let (message, length) = read_message(&mut reader).unwrap();
    assert!(matches!(message, Message::Stderr));
    assert_eq!(read_payload(&mut reader, length).unwrap(), b"a line\n");
    let (message, length) = read_message(&mut reader).unwrap();
    assert!(matches!(message, Message::Busy));
    assert_eq!(length, 0);
    let (_, length) = read_message(&mut reader).unwrap();
    let mut copied = Vec::new();
    read_payload_into(&mut reader, length, &mut copied).unwrap();
    assert_eq!(copied, b"streamed");
    assert!(reader.is_empty());
}

#[test]
fn a_payload_shorter_than_declared_is_an_error() {
    let mut stream = Vec::new();
    write_message(&mut stream, &Message::Stderr, b"whole").unwrap();
    stream.truncate(stream.len() - 2);
    let mut reader = stream.as_slice();
    let (_, length) = read_message(&mut reader).unwrap();
    assert!(read_payload(&mut reader, length).is_err());
    // A file whose length changed under the sender is caught the same way.
    let mut sink = Vec::new();
    assert!(write_message_from(&mut sink, &Message::Stderr, &mut &b"abc"[..], 5).is_err());
}

#[test]
fn the_compiler_version_is_the_lines_that_name_a_build() {
    let verbose = "rustc 1.90.0 (abc 2025-01-01)\nbinary: rustc\ncommit-hash: abc\n\
                   commit-date: 2025-01-01\nhost: x86_64-unknown-linux-gnu\nrelease: 1.90.0\n\
                   LLVM version: 20.1.0\n";
    assert_eq!(
        compiler_version(verbose),
        "rustc 1.90.0 (abc 2025-01-01); commit-hash: abc; commit-date: 2025-01-01; LLVM version: 20.1.0"
    );
}

#[test]
fn only_artifact_notifications_name_an_artifact() {
    assert_eq!(
        artifact_path(
            br#"{"$message_type":"artifact","artifact":"/t/libx.rmeta","emit":"metadata"}"#
        ),
        Some("/t/libx.rmeta".into())
    );
    assert_eq!(
        artifact_path(br#"{"$message_type":"diagnostic","message":"unused","level":"warning"}"#),
        None
    );
    assert_eq!(artifact_path(b"warning: plain text"), None);
}

#[test]
fn servers_are_listed_in_order_without_blanks() {
    assert_eq!(servers_from(Some("a, b,,c ")), ["a", "b", "c"]);
    assert!(servers_from(Some("")).is_empty());
    assert!(servers_from(None).is_empty());
}

#[test]
fn a_server_name_becomes_a_distinct_file_name() {
    let slug = server_slug("me@host/../x");
    assert!(
        slug.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    );
    // Never a path of its own: the hash is always appended.
    assert!(
        slug.ends_with(&blake3::hash(b"me@host/../x").to_hex()[..8]),
        "{slug}"
    );
    assert_ne!(server_slug("host-a"), server_slug("host-b"));
    assert_eq!(server_slug("host-a"), server_slug("host-a"));
}

#[test]
fn dep_info_lists_sources_and_unescapes_spaces() {
    let text = "/t/out/libx.rmeta: /src/lib.rs /src/a\\ b.rs /src/../README.md\n\n\
                /t/out/x.d: /src/lib.rs\n\n/src/lib.rs:\n# env-dep:HOME=/home/x\n";
    let sources: Vec<_> = client::dep_info_sources(text).into_iter().collect();
    assert_eq!(
        sources,
        [
            Path::new("/src/../README.md"),
            Path::new("/src/a b.rs"),
            Path::new("/src/lib.rs"),
        ]
    );
}

#[test]
fn a_parent_step_in_a_path_is_resolved_by_name() {
    assert_eq!(
        client::normalized(Path::new("/pkg/src/../README.md")),
        Path::new("/pkg/README.md")
    );
    assert_eq!(
        client::normalized(Path::new("/pkg/./src/lib.rs")),
        Path::new("/pkg/src/lib.rs")
    );
}

#[test]
fn a_command_line_that_names_this_machine_is_not_sent() {
    let arguments = |list: &[&str]| list.iter().map(|one| one.to_string()).collect::<Vec<_>>();
    assert!(client::is_portable(&arguments(&[
        "--crate-name",
        "demo",
        "-C",
        "target-cpu=x86-64-v3",
        "-Copt-level=3",
    ])));
    // `native` is the CPU of whichever machine runs the compiler.
    assert!(!client::is_portable(&arguments(&[
        "-C",
        "target-cpu=native"
    ])));
    assert!(!client::is_portable(&arguments(&["-Ctarget-cpu=native"])));
    assert!(!client::is_portable(&arguments(&["-Ctarget_cpu=native"])));
    assert!(!client::is_portable(&arguments(&[
        "-C",
        "target_cpu=native"
    ])));
    assert!(!client::is_portable(&arguments(&["-Ztune-cpu=native"])));
    assert!(!client::is_portable(&arguments(&["@/tmp/arguments"])));
    assert!(!client::is_portable(&arguments(&["--sysroot=/opt/rust"])));
}

#[test]
fn dep_info_in_a_directory_is_read_per_crate_with_relative_sources_resolved() {
    let directory = tempfile::tempdir().unwrap();
    // A workspace member: Cargo writes its sources relative to where it ran
    // the compiler.
    std::fs::write(
        directory.path().join("member-0123.d"),
        "target/debug/deps/libmember-0123.rmeta: src/lib.rs src/part.rs\n",
    )
    .unwrap();
    std::fs::write(
        directory.path().join("served-4567.d"),
        "/t/libserved-4567.rmeta: /home/u/.cargo/registry/src/index/served-1.0.0/src/lib.rs\n",
    )
    .unwrap();
    std::fs::write(directory.path().join("libserved-4567.rmeta"), "").unwrap();
    let mut read = client::dependency_sources(directory.path(), Path::new("/work/space")).unwrap();
    read.sort_by(|a, b| a.dep_info.cmp(&b.dep_info));
    let sources = |index: usize| read[index].sources.iter().cloned().collect::<Vec<_>>();
    assert_eq!(read.len(), 2);
    assert_eq!(read[0].dep_info, directory.path().join("member-0123.d"));
    assert_eq!(
        sources(0),
        [
            Path::new("/work/space/src/lib.rs"),
            Path::new("/work/space/src/part.rs")
        ]
    );
    assert_eq!(
        sources(1),
        [Path::new(
            "/home/u/.cargo/registry/src/index/served-1.0.0/src/lib.rs"
        )]
    );
    let downloaded = [PathBuf::from("/home/u/.cargo/registry/src")];
    assert!(!read[0].is_downloaded(&downloaded));
    assert!(read[1].is_downloaded(&downloaded));
}

/// One crate's dep-info with these lines, as `dependency_sources` reads it.
/// Only the test below uses it, and that one's paths are Unix paths.
#[cfg(unix)]
fn described(lines: &str) -> client::Described {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("some-0123.d"), lines).unwrap();
    client::dependency_sources(directory.path(), Path::new("/work/space"))
        .unwrap()
        .pop()
        .unwrap()
}

// Paths as a build server's client has them.
#[cfg(unix)]
#[test]
fn a_crate_counts_as_downloaded_only_when_all_it_was_compiled_from_is() {
    let downloaded = [
        PathBuf::from("/home/u/.cargo/registry/src"),
        PathBuf::from("/home/u/.cargo/git/checkouts"),
    ];
    let registry = "/home/u/.cargo/registry/src/index/served-1.0.0";

    // Its own files, one of them from beside `src`.
    assert!(
        described(&format!(
            "/t/x.rmeta: {registry}/src/lib.rs {registry}/src/../README.md\n"
        ))
        .is_downloaded(&downloaded)
    );
    // With what its build script generated, which the dep-info names.
    let generated = "/cache/out-dirs/v1/abcd";
    assert!(
        described(&format!(
            "/t/x.rmeta: {registry}/src/lib.rs {generated}/bindings.rs\n\n\
             # env-dep:OUT_DIR={generated}\n"
        ))
        .is_downloaded(&downloaded)
    );
    // A generated file from somewhere the crate was not told to read.
    assert!(
        !described(&format!(
            "/t/x.rmeta: {registry}/src/lib.rs /cache/out-dirs/v1/other/bindings.rs\n\n\
             # env-dep:OUT_DIR={generated}\n"
        ))
        .is_downloaded(&downloaded)
    );
    // A crate patched to a local path that also reads a downloaded file:
    // none of it is sent.
    assert!(
        !described(&format!(
            "/t/x.rmeta: /home/u/project/patched/src/lib.rs {registry}/src/shared.rs\n"
        ))
        .is_downloaded(&downloaded)
    );
    // A path that only starts in the registry.
    assert!(
        !described(&format!(
            "/t/x.rmeta: {registry}/src/lib.rs {registry}/../../../../../project/secret.rs\n"
        ))
        .is_downloaded(&downloaded)
    );
    // Nothing that says what it was compiled from.
    assert!(!described("").is_downloaded(&downloaded));
}

#[cfg(unix)]
#[test]
fn a_workspace_crate_is_sendable_when_its_sources_stay_in_the_checkout() {
    let downloaded = [PathBuf::from("/home/u/.cargo/registry/src")];
    let workspace = Path::new("/home/u/project");
    let registry = "/home/u/.cargo/registry/src/index/served-1.0.0";

    assert!(
        described(
            "/t/libmember.rmeta: /home/u/project/member/src/lib.rs /home/u/project/README.md\n"
        )
        .is_in_workspace(workspace, &downloaded)
    );
    // A file a dependency's macro expanded from, named beside the crate's own.
    assert!(
        described(&format!(
            "/t/libmember.rmeta: /home/u/project/member/src/lib.rs {registry}/src/lib.rs\n"
        ))
        .is_in_workspace(workspace, &downloaded)
    );
    let generated = "/cache/out-dirs/v1/abcd";
    assert!(
        described(&format!(
            "/t/libmember.rmeta: /home/u/project/member/src/lib.rs {generated}/bindings.rs\n\n\
             # env-dep:OUT_DIR={generated}\n"
        ))
        .is_in_workspace(workspace, &downloaded)
    );
    // A path dependency outside the workspace.
    assert!(
        !described(
            "/t/libmember.rmeta: /home/u/project/member/src/lib.rs /home/u/other/src/lib.rs\n"
        )
        .is_in_workspace(workspace, &downloaded)
    );
    assert!(!described("").is_in_workspace(workspace, &downloaded));
    // A downloaded crate is not a workspace crate.
    assert!(
        !described(&format!("/t/x.rmeta: {registry}/src/lib.rs\n"))
            .is_in_workspace(workspace, &downloaded)
    );
}

#[cfg(unix)]
#[test]
fn a_source_that_a_link_leads_out_of_its_package_is_not_inside_it() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let package = root.join("registry/src/index/served-1.0.0");
    std::fs::create_dir_all(package.join("src")).unwrap();
    std::fs::create_dir_all(root.join("project/private")).unwrap();
    std::fs::write(package.join("src/lib.rs"), "").unwrap();
    std::fs::write(package.join("README.md"), "").unwrap();
    std::fs::write(root.join("project/secret.rs"), "").unwrap();
    std::fs::write(root.join("project/private/part.rs"), "").unwrap();
    // A link that stays in the package, as a crate in a git repository has
    // to a file its workspace shares.
    symlink("../README.md", package.join("src/README.md")).unwrap();
    // A file that is a link out, and a directory that is one.
    symlink(
        root.join("project/secret.rs"),
        package.join("src/secret.rs"),
    )
    .unwrap();
    symlink(root.join("project/private"), package.join("src/private")).unwrap();
    // The registry itself reached through a link, as a relocated Cargo home is.
    symlink(root.join("registry"), root.join("linked-registry")).unwrap();

    let roots = [root.join("registry/src")];
    let mut resolved = client::Resolved::default();
    assert!(resolved.is_inside(&package.join("src/lib.rs"), &roots));
    assert!(resolved.is_inside(&package.join("src/README.md"), &roots));
    assert!(!resolved.is_inside(&package.join("src/secret.rs"), &roots));
    assert!(!resolved.is_inside(&package.join("src/private/part.rs"), &roots));
    assert!(!resolved.is_inside(&package.join("src/missing.rs"), &roots));
    let linked = [root.join("linked-registry/src")];
    assert!(resolved.is_inside(
        &root.join("linked-registry/src/index/served-1.0.0/src/lib.rs"),
        &linked
    ));
}

#[test]
fn credential_file_names_are_withheld_from_a_build_server() {
    assert!(client::is_withheld_file(Path::new("/project/.env")));
    assert!(client::is_withheld_file(Path::new("/project/.env.local")));
    assert!(client::is_withheld_file(Path::new("/project/id_ed25519")));
    assert!(client::is_withheld_file(Path::new("/project/deploy.pem")));
    assert!(!client::is_withheld_file(Path::new("/project/note.txt")));
    assert!(!client::is_withheld_file(Path::new("/project/src/lib.rs")));
    assert!(client::is_withheld_file(Path::new(
        "/project/api_token.txt"
    )));
    assert!(client::is_withheld_file(Path::new("/project/secrets.json")));
}

#[test]
fn rust_sources_named_like_credentials_are_sent_to_a_build_server() {
    // Module files of widely used crates: withholding them fails the server's
    // compiler on `mod token;`, so the crate would never leave this machine.
    for name in [
        "syn/src/token.rs",
        "quote/src/to_tokens.rs",
        "mio/src/token.rs",
        "cc/src/parallel/job_token.rs",
        "tokio-util/src/sync/cancellation_token.rs",
        "tower-http/src/follow_redirect/policy/filter_credentials.rs",
    ] {
        let path = Path::new("/registry/src").join(name);
        assert!(!client::is_withheld_file(&path), "{name}");
        assert!(!client::withheld_input(&path), "{name}");
    }
    // The exact-name and prefix rules still apply to anything that is not
    // Rust source.
    assert!(client::is_withheld_file(Path::new("/project/.env.rs")));
}

#[test]
fn a_search_directory_with_no_kind_holds_native_libraries() {
    let arguments: Vec<String> = [
        "-L",
        "dependency=/t/deps",
        "-L/t/plain",
        "-L",
        "all=/t/all",
        "-Lnative=/t/native",
        "--out-dir",
        "/t/out",
    ]
    .iter()
    .map(|argument| argument.to_string())
    .collect();
    let (dependencies, native, any_kind) = client::searched(&arguments);
    assert_eq!(dependencies, [Path::new("/t/deps")]);
    assert_eq!(
        native,
        [
            Path::new("/t/plain"),
            Path::new("/t/all"),
            Path::new("/t/native")
        ]
    );
    // The compiler looks for crates in the first two as well.
    assert_eq!(any_kind, [Path::new("/t/plain"), Path::new("/t/all")]);
}

#[test]
fn a_directory_of_native_libraries_holds_no_crate_and_one_with_an_rlib_does() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("libz.a"), "").unwrap();
    std::fs::write(directory.path().join("libz.so"), "").unwrap();
    assert!(!client::holds_a_crate(directory.path()));
    std::fs::write(directory.path().join("libcustom-0123.rlib"), "").unwrap();
    assert!(client::holds_a_crate(directory.path()));
    std::fs::remove_file(directory.path().join("libcustom-0123.rlib")).unwrap();
    std::fs::write(directory.path().join("libcustom-0123.rmeta"), "").unwrap();
    assert!(client::holds_a_crate(directory.path()));
    // One that is not there is searched in vain.
    assert!(!client::holds_a_crate(&directory.path().join("absent")));
}

/// A server's answer for a crate whose dependency information is `dep_info`:
/// that file, the metadata, its announcement, and a clean exit.
fn answer(directory: &Path, dep_info: &str) -> (Vec<u8>, Vec<std::path::PathBuf>, Vec<u8>) {
    use mbx_cache_core::CacheDigest;
    let outputs = vec![directory.join("libdemo.d"), directory.join("libdemo.rmeta")];
    let announcement = format!(
        "{}\n",
        serde_json::json!({
            "$message_type": "artifact",
            "artifact": outputs[1],
            "emit": "metadata",
        })
    )
    .into_bytes();
    let mut stream = Vec::new();
    for (path, content) in [(&outputs[0], dep_info), (&outputs[1], "metadata")] {
        write_message(
            &mut stream,
            &Message::File {
                path: path.clone(),
                digest: CacheDigest::blake3(content.as_bytes()),
                mode: 0o644,
            },
            content.as_bytes(),
        )
        .unwrap();
    }
    write_message(&mut stream, &Message::Stderr, &announcement).unwrap();
    let finished = Finished {
        code: Some(0),
        cpu_ns: 0,
        receive_ns: 0,
        prepare_ns: 0,
        compile_ns: 0,
    };
    write_message(&mut stream, &Message::Exit(finished), &[]).unwrap();
    (stream, outputs, announcement)
}

#[test]
fn metadata_of_a_crate_that_read_a_withheld_file_is_never_announced() {
    let directory = tempfile::tempdir().unwrap();
    let (stream, outputs, _) = answer(directory.path(), "libdemo.rmeta: src/lib.rs .env\n");
    let (handed, rejection, announced) = client::captured(
        &stream,
        &outputs,
        &outputs[0],
        &std::collections::BTreeSet::new(),
    );
    assert!(handed.is_empty(), "{}", String::from_utf8_lossy(&handed));
    assert!(
        rejection
            .unwrap()
            .contains("the crate reads .env, which is not sent to build servers")
    );
    assert!(!announced);
}

#[cfg(unix)]
#[test]
fn a_planned_link_inside_the_send_roots_can_be_opened() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    std::fs::write(root.join("shared.txt"), "shared\n").unwrap();
    std::os::unix::fs::symlink("shared.txt", root.join("note.txt")).unwrap();
    let mut file =
        client::open_planned_input(&root.join("note.txt"), std::slice::from_ref(&root)).unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut file, &mut text).unwrap();
    assert_eq!(text, "shared\n");

    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "secret\n").unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.join("secret.txt")).unwrap();
    let error = client::open_planned_input(&root.join("secret.txt"), std::slice::from_ref(&root))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("is no longer inside what may be sent"),
        "{error:#}"
    );

    std::fs::write(root.join(".env"), "secret\n").unwrap();
    std::os::unix::fs::symlink(".env", root.join("config.txt")).unwrap();
    assert!(client::withheld_input(&root.join("config.txt")));
    let error = client::open_planned_input(&root.join("config.txt"), std::slice::from_ref(&root))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("leads to a file that is not sent to build servers"),
        "{error:#}"
    );
}

#[test]
fn metadata_of_a_crate_that_read_a_withheld_variable_is_never_announced() {
    let withheld = std::collections::BTreeSet::from(["HOME".to_string()]);
    let directory = tempfile::tempdir().unwrap();
    let (stream, outputs, announcement) = answer(
        directory.path(),
        "libdemo.rmeta: src/lib.rs\n# env-dep:HOME=/home/someone\n",
    );
    let (handed, rejection, announced) =
        client::captured(&stream, &outputs, &outputs[0], &withheld);
    // Cargo acts on the announcement the moment it is handed over, so the
    // rejection has to come first and nothing of the line with it.
    assert!(handed.is_empty(), "{}", String::from_utf8_lossy(&handed));
    assert!(rejection.unwrap().contains("the crate reads HOME"));
    assert!(!announced);

    let directory = tempfile::tempdir().unwrap();
    let (stream, outputs, announcement_read) = answer(
        directory.path(),
        "libdemo.rmeta: src/lib.rs\n# env-dep:CARGO_PKG_NAME=demo\n",
    );
    let (handed, rejection, announced) =
        client::captured(&stream, &outputs, &outputs[0], &withheld);
    assert_eq!(rejection, None);
    assert_eq!(handed, announcement_read);
    assert!(announced);
    let _ = announcement;
}

#[test]
fn metadata_announced_before_what_the_crate_read_arrived_is_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let (stream, outputs, _) = answer(directory.path(), "libdemo.rmeta: src/lib.rs\n");
    // The same answer, to a client that expects the dependency information
    // at another path: it never arrived as far as the check is concerned.
    let elsewhere = directory.path().join("other.d");
    let (handed, rejection, announced) = client::captured(
        &stream,
        &outputs,
        &elsewhere,
        &std::collections::BTreeSet::new(),
    );
    assert!(handed.is_empty());
    assert!(
        rejection
            .unwrap()
            .contains("before sending what the crate read")
    );
    assert!(!announced);
}

#[cfg(unix)]
#[test]
fn each_wait_of_a_writer_has_its_own_limit_however_long_ago_the_last_was() {
    use std::io::Write;
    use std::time::Duration;
    let (_reader, writer) = std::io::pipe().unwrap();
    let watch = super::Watch::new();
    watch.each_wait_within(Duration::from_millis(200));
    // As both ends of a connection make theirs: a write that finds no room
    // says so, and only the limit waits.
    let mut writer = super::Watched {
        inner: super::never_waiting(writer).unwrap(),
        watch: watch.clone(),
    };
    // Longer than the limit with nothing to say is not a wait.
    std::thread::sleep(Duration::from_millis(300));
    writer.write_all(b"after a pause").unwrap();
    assert!(!watch.expired());
    // A reader that takes nothing is: the pipe fills and the next write
    // gives up.
    let error = writer.write_all(&vec![0u8; 8 << 20]).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(watch.expired());
}

#[cfg(unix)]
#[test]
fn a_stream_that_says_it_has_room_and_takes_nothing_runs_out_of_time() {
    use std::io::Write;
    use std::time::{Duration, Instant};
    /// An empty pipe, which always reports room, behind a write that never
    /// finds any.
    struct Full(std::io::PipeWriter);
    impl std::os::fd::AsRawFd for Full {
        fn as_raw_fd(&self) -> std::os::fd::RawFd {
            self.0.as_raw_fd()
        }
    }
    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::WouldBlock.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let (_reader, writer) = std::io::pipe().unwrap();
    let watch = super::Watch::new();
    watch.each_wait_within(Duration::from_millis(200));
    let mut writer = super::Watched {
        inner: Full(writer),
        watch: watch.clone(),
    };
    let started = Instant::now();
    let error = writer.write_all(b"never taken").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(watch.expired());
}

#[cfg(unix)]
#[test]
fn time_between_two_writes_does_not_count_against_a_writer() {
    use std::time::Duration;
    let watch = super::Watch::new();
    watch.each_wait_within(Duration::from_millis(50));
    std::thread::sleep(Duration::from_millis(120));
    assert!(!watch.expired());
}

#[test]
fn dep_info_that_cannot_be_read_is_an_error() {
    let directory = tempfile::tempdir().unwrap();
    // A directory where the file should be reads as nothing else does.
    std::fs::create_dir(directory.path().join("broken-0123.d")).unwrap();
    assert!(client::dependency_sources(directory.path(), Path::new("/work/space")).is_err());
}

#[cfg(unix)]
#[test]
fn a_read_waits_no_longer_than_its_stream_is_allowed() {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};
    let (reader, mut writer) = std::io::pipe().unwrap();
    let watch = super::Watch::new();
    let mut reader = super::Watched {
        inner: reader,
        watch: watch.clone(),
    };
    // Something to read is read, limit or not.
    writer.write_all(b"x").unwrap();
    let mut byte = [0u8];
    watch.quiet_for(Duration::from_millis(200));
    reader.read_exact(&mut byte).unwrap();
    assert!(!watch.expired());

    // The writer is still open and says nothing: an error, not a wait.
    let started = Instant::now();
    let error = reader.read_exact(&mut byte).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(watch.expired());
    assert!(started.elapsed() < Duration::from_secs(5));

    // A connection that ran out stays given up, whatever arrives later:
    // nothing else waits on it again.
    writer.write_all(b"y").unwrap();
    let again = Instant::now();
    assert_eq!(
        reader.read_exact(&mut byte).unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );
    assert!(again.elapsed() < Duration::from_millis(100));
}

#[cfg(unix)]
#[test]
fn a_stream_with_no_limit_waits_for_what_arrives() {
    use std::io::{Read, Write};
    use std::time::Duration;
    let (reader, mut writer) = std::io::pipe().unwrap();
    let watch = super::Watch::new();
    let mut reader = super::Watched {
        inner: reader,
        watch: watch.clone(),
    };
    watch.quiet_for(Duration::from_millis(50));
    // The other side is not the one being waited for any more.
    watch.unlimited();
    let late = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        writer.write_all(b"y").unwrap();
    });
    let mut byte = [0u8];
    reader.read_exact(&mut byte).unwrap();
    assert_eq!(&byte, b"y");
    assert!(!watch.expired());
    late.join().unwrap();
}

#[cfg(unix)]
#[test]
fn a_write_to_a_reader_that_takes_nothing_fails_when_its_time_is_up() {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};
    let (mut reader, writer) = std::io::pipe().unwrap();
    let watch = super::Watch::new();
    let mut writer = super::Watched {
        inner: super::never_waiting(writer).unwrap(),
        watch: watch.clone(),
    };
    // Far more than a pipe holds, to a reader that is open and not reading.
    watch.within(Duration::from_millis(300));
    let started = Instant::now();
    let error = writer.write_all(&vec![0u8; 8 << 20]).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(5));

    // Room later does not bring it back: half a message was lost. One read
    // of whatever is there, since how much a pipe holds differs by system.
    let mut taken = vec![0u8; 1 << 16];
    assert!(reader.read(&mut taken).unwrap() > 0);
    assert_eq!(
        writer.write_all(b"more").unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );
}

#[test]
fn work_that_ends_at_once_is_not_held_up_by_its_heartbeat() {
    let started = std::time::Instant::now();
    let mut sent = Vec::new();
    for _ in 0..20 {
        assert_eq!(super::with_heartbeat(&mut sent, |_| 7), 7);
    }
    assert!(started.elapsed() < super::HEARTBEAT);
    assert!(sent.is_empty());
}

#[test]
fn a_server_that_answers_slowly_is_left_alone_and_a_quick_one_is_not() {
    let state = tempfile::tempdir().unwrap();
    let note = state.path().join("hints").join(server_slug("buildbox"));
    let quick = client::SLOW_ANSWER - std::time::Duration::from_millis(1);
    assert!(!client::answered_in(state.path(), "buildbox", quick));
    assert!(!client::hint_active(&note));
    assert!(client::answered_in(
        state.path(),
        "buildbox",
        client::SLOW_ANSWER
    ));
    // The note every build on this machine reads before it asks.
    assert!(client::hint_active(&note));
    assert!(std::fs::read_to_string(&note).unwrap().ends_with(" slow"));
    // Another server is not held to this one's account.
    let other = state.path().join("hints").join(server_slug("otherbox"));
    assert!(!client::hint_active(&other));
}

#[test]
fn a_note_about_a_server_is_lengthened_but_never_cut_short() {
    use std::time::Duration;
    let state = tempfile::tempdir().unwrap();
    let note = state.path().join("hints").join(server_slug("buildbox"));
    // Too slow to ask, and then an answer from an offer that was already on
    // its way: busy, which by itself is worth half a second.
    assert!(client::answered_in(
        state.path(),
        "buildbox",
        client::SLOW_ANSWER
    ));
    let slow = std::fs::read_to_string(&note).unwrap();
    assert!(!client::set_hint(&note, Duration::from_millis(500), "busy"));
    assert_eq!(std::fs::read_to_string(&note).unwrap(), slow);
    // The other way round, the longer one replaces the shorter, and is not
    // news: a note was in force. The shorter one lasts minutes, not the half
    // second a busy server really gets, so a slow machine cannot let it run
    // out between the two calls.
    let other = state.path().join("hints").join(server_slug("otherbox"));
    assert!(client::set_hint(&other, Duration::from_secs(600), "busy"));
    assert!(!client::set_hint(&other, Duration::from_secs(3600), "slow"));
    assert!(std::fs::read_to_string(&other).unwrap().ends_with(" slow"));
    // One that has run out is replaced by anything.
    assert!(client::set_hint(
        &note.with_file_name("gone"),
        Duration::ZERO,
        "x"
    ));
    assert!(client::set_hint(
        &note.with_file_name("gone"),
        Duration::from_millis(500),
        "busy"
    ));
}

/// A stand-in for `ssh` that notes each time it is run and then does `then`,
/// with where sessions would share a connection and the note about it.
#[cfg(unix)]
struct Transport {
    directory: tempfile::TempDir,
    script: String,
}

#[cfg(unix)]
impl Transport {
    fn new(then: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("ssh");
        let calls = directory.path().join("calls");
        std::fs::write(
            &script,
            format!("echo \"$*\" >> '{}'\n{then}\n", calls.display()),
        )
        .unwrap();
        Self {
            script: script.to_str().unwrap().to_owned(),
            directory,
        }
    }

    fn socket(&self) -> std::path::PathBuf {
        self.directory.path().join("socket")
    }

    fn failed(&self) -> std::path::PathBuf {
        self.directory
            .path()
            .join("hints/192.0.2.1-connecting-0.failed")
    }

    #[cfg(target_os = "linux")]
    fn stalled(&self) -> std::path::PathBuf {
        self.directory
            .path()
            .join("hints/192.0.2.1-connecting-0.stalled")
    }

    fn share(&self) -> jdx_err::Result<client::Shared> {
        // Run by `sh`, not as a program: a file just written can be refused
        // as busy while another test's child still holds it open.
        client::shared_connection(
            &["sh", &self.script],
            "buildbox",
            &self.socket(),
            // Named as for a server given by address: the dots are what the
            // names of the files beside this one have to survive.
            &self.directory.path().join("hints/192.0.2.1-connecting-0"),
            std::process::Stdio::null(),
        )
    }

    /// The command lines the stand-in was run with.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.directory.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// Wait a few seconds for something another process does.
#[cfg(unix)]
fn eventually(mut happened: impl FnMut() -> bool) -> bool {
    for _ in 0..200 {
        if happened() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    false
}

#[cfg(unix)]
#[test]
fn a_shared_connection_that_is_up_is_used_and_none_is_started() {
    let transport = Transport::new("exit 0");
    let _listening = std::os::unix::net::UnixListener::bind(transport.socket()).unwrap();
    assert_eq!(transport.share().unwrap(), client::Shared::Ready);
    assert!(transport.calls().is_empty());
}

#[cfg(unix)]
#[test]
fn a_missing_shared_connection_is_started_once_and_nobody_waits_for_it() {
    // A sign-in that takes far longer than any of the calls below may.
    let transport = Transport::new("sleep 20");
    let asked = std::time::Instant::now();
    for _ in 0..5 {
        assert_eq!(transport.share().unwrap(), client::Shared::Starting);
    }
    assert!(asked.elapsed() < std::time::Duration::from_secs(5));
    assert!(eventually(|| !transport.calls().is_empty()));
    let calls = transport.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let socket = format!("ControlPath={}", transport.socket().display());
    assert!(calls[0].contains("-o ControlMaster=yes"), "{calls:?}");
    assert!(calls[0].contains(&socket), "{calls:?}");
    assert!(calls[0].ends_with("-- buildbox true"), "{calls:?}");
}

#[cfg(unix)]
#[test]
fn a_shared_connection_that_could_not_be_made_is_reported_once() {
    let transport = Transport::new("exit 255");
    assert_eq!(transport.share().unwrap(), client::Shared::Starting);
    assert!(eventually(|| transport.failed().exists()));
    // Beside the note and named after all of it, not after the part of an
    // address before its last dot, which another server would share.
    let hints = transport.failed().with_file_name("");
    let mut left: Vec<_> = std::fs::read_dir(hints)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "192.0.2.1-connecting-0",
            "192.0.2.1-connecting-0.failed",
            "192.0.2.1-connecting-0.lock"
        ]
    );
    assert!(transport.share().is_err());
    // The next to ask is not told again, and starts nothing while the first
    // attempt's time has not run out: the caller leaves the server alone.
    assert_eq!(transport.share().unwrap(), client::Shared::Starting);
    assert_eq!(transport.calls().len(), 1);
}

#[cfg(unix)]
#[test]
fn a_socket_nothing_listens_on_is_cleared_before_a_connection_is_started() {
    let transport = Transport::new("exit 0");
    drop(std::os::unix::net::UnixListener::bind(transport.socket()).unwrap());
    assert!(transport.socket().exists());
    // A process another test started while the listener was open holds a
    // copy of it until it runs its program, and the socket answers until
    // then.
    assert!(eventually(
        || client::look(&transport.socket()) == client::Socket::Dead
    ));
    assert_eq!(transport.share().unwrap(), client::Shared::Starting);
    assert!(!transport.socket().exists());
    assert!(eventually(|| transport.calls().len() == 1));
}

#[cfg(unix)]
#[test]
fn a_failed_connection_nobody_was_told_of_in_time_is_forgotten() {
    let transport = Transport::new("exit 0");
    std::fs::create_dir_all(transport.failed().parent().unwrap()).unwrap();
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::create(transport.failed())
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    assert_eq!(transport.share().unwrap(), client::Shared::Starting);
    assert!(!transport.failed().exists());
    assert!(eventually(|| transport.calls().len() == 1));
}

/// A socket whose queue of connections is full, as that of an ssh which is
/// not taking any: nothing here takes one until the test does.
#[cfg(target_os = "linux")]
fn full(transport: &Transport) -> std::os::unix::net::UnixListener {
    use std::os::fd::AsRawFd;
    let listener = std::os::unix::net::UnixListener::bind(transport.socket()).unwrap();
    // A queue of one, so that it fills at once.
    // SAFETY: the descriptor is the listener's, which is still open.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
    assert_eq!(client::look(&transport.socket()), client::Socket::Open);
    // Each look leaves a connection in the queue. One that waited for room
    // would never come back.
    assert!((0..10_000).any(|_| client::look(&transport.socket()) == client::Socket::Full));
    listener
}

#[cfg(target_os = "linux")]
#[test]
fn a_shared_connection_that_is_behind_is_left_alone_and_not_waited_for() {
    let transport = Transport::new("exit 0");
    let asked = std::time::Instant::now();
    let listener = full(&transport);
    for _ in 0..3 {
        assert_eq!(transport.share().unwrap(), client::Shared::Starting);
    }
    assert!(asked.elapsed() < std::time::Duration::from_secs(10));
    // Removing the socket is the first step of replacing the connection.
    assert!(transport.socket().exists());
    assert!(transport.stalled().exists());
    // Once it takes what it was asked for, it is used again, and a later
    // moment of being behind is not counted from this one.
    listener.set_nonblocking(true).unwrap();
    while listener.accept().is_ok() {}
    assert_eq!(transport.share().unwrap(), client::Shared::Ready);
    assert!(!transport.stalled().exists());
    assert!(transport.calls().is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn a_shared_connection_that_stays_behind_is_replaced() {
    let transport = Transport::new("exit 0");
    let _listener = full(&transport);
    assert_eq!(transport.share().unwrap(), client::Shared::Starting);
    assert!(transport.socket().exists());
    // As an ssh that has been stopped would have it by now.
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(transport.stalled())
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    assert_eq!(transport.share().unwrap(), client::Shared::Starting);
    assert!(!transport.socket().exists());
    assert!(!transport.stalled().exists());
    assert!(eventually(|| transport.calls().len() == 1));
}

#[test]
fn the_target_is_read_from_either_spelling_of_the_flag() {
    let arguments = |list: &[&str]| list.iter().map(|one| one.to_string()).collect::<Vec<_>>();
    assert_eq!(target_of(&arguments(&["--crate-name", "demo"])), None);
    assert_eq!(
        target_of(&arguments(&["--target", "wasm32-unknown-unknown"])),
        Some("wasm32-unknown-unknown")
    );
    assert_eq!(
        target_of(&arguments(&["--target=x86_64-pc-windows-gnu"])),
        Some("x86_64-pc-windows-gnu")
    );
    assert_eq!(
        target_library("x86_64-pc-windows-gnu"),
        Some(Path::new("lib/rustlib/x86_64-pc-windows-gnu/lib").to_path_buf())
    );
    // A specification file, or anything that would leave the toolchain.
    assert_eq!(target_library("/specs/custom.json"), None);
    assert_eq!(target_library("custom.json"), None);
    assert_eq!(target_library(".."), None);
    assert_eq!(target_library(""), None);
}

#[test]
fn the_first_compiler_error_is_kept_for_the_log() {
    let json = concat!(
        r#"{"$message_type":"diagnostic","message":"unused import","level":"warning"}"#,
        "\n",
        r#"{"$message_type":"diagnostic","message":"can't find crate for `core`","level":"error"}"#,
        "\n",
        r#"{"$message_type":"diagnostic","message":"aborting due to 1 previous error","level":"error"}"#,
        "\n",
    );
    assert_eq!(
        client::first_error(json.as_bytes()).as_deref(),
        Some("can't find crate for `core`")
    );
    let text = "warning: unused\nerror[E0463]: can't find crate for `core`\n";
    assert_eq!(
        client::first_error(text.as_bytes()).as_deref(),
        Some("error[E0463]: can't find crate for `core`")
    );
    // Colored for a terminal when Cargo did not ask for JSON.
    let colored = "\u{1b}[0m\u{1b}[1m\u{1b}[38;5;9merror[E0463]\u{1b}[0m\u{1b}[0m\u{1b}[1m: can't find crate for `core`\u{1b}[0m\n";
    assert_eq!(
        client::first_error(colored.as_bytes()).as_deref(),
        Some("error[E0463]: can't find crate for `core`")
    );
    let colored_json =
        r#"{"message":"\u001b[31mcan't find crate for `core`\u001b[0m","level":"error"}"#;
    assert_eq!(
        client::first_error(colored_json.as_bytes()).as_deref(),
        Some("can't find crate for `core`")
    );
    assert_eq!(client::first_error(b""), None);
    let long = format!("error: {}", "x".repeat(2000));
    assert_eq!(
        client::first_error(long.as_bytes()).map(|kept| kept.chars().count()),
        Some(500)
    );
}

#[test]
fn messages_from_either_version_are_read_by_the_other() {
    // An offer from a client that predates target refusals, and a refusal
    // from a server that predates saying what it covers.
    let offer: Offer = serde_json::from_str(
        r#"{"crate_name":"demo","rustc":"/t/bin/rustc","compiler":"rustc 0.0.0","host":"x86_64-unknown-linux-gnu","rust_src":false,"arguments":[]}"#,
    )
    .unwrap();
    assert!(!offer.target_refusals);
    let refused: Message =
        serde_json::from_str(r#"{"type":"refused","reason":"no such compiler"}"#).unwrap();
    assert!(matches!(refused, Message::Refused { target: false, .. }));
}
