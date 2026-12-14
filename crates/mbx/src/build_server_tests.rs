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
    let mut read = client::dependency_sources(directory.path(), Path::new("/work/space"));
    read.sort();
    let sources = |index: usize| read[index].1.iter().cloned().collect::<Vec<_>>();
    assert_eq!(read.len(), 2);
    assert_eq!(read[0].0, directory.path().join("member-0123.d"));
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
}
