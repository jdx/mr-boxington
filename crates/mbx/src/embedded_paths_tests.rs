use super::*;

const DIRECTORY_VALUE: &str = "/checkout/target/tmp";
const PROGRAM_VALUE: &str = "/checkout/target/debug/tool";

fn invocation(extra: &[&str]) -> RustcInvocation {
    let mut arguments = vec![
        "--crate-name",
        "paths",
        "--crate-type",
        "bin",
        "--emit=dep-info,link",
        "--out-dir",
        "target/debug/deps",
        "-C",
        "extra-filename=-1234",
        "tests/paths.rs",
    ];
    arguments.extend(extra);
    let arguments: Vec<OsString> = arguments.into_iter().map(OsString::from).collect();
    let options = mbx_cache_rustc::ParseOptions::caching_native_links(true);
    RustcInvocation::parse_with(&arguments, options).unwrap()
}

fn environment() -> Vec<(OsString, OsString)> {
    [
        ("CARGO_TARGET_TMPDIR", DIRECTORY_VALUE),
        ("CARGO_BIN_EXE_tool", PROGRAM_VALUE),
        ("CARGO_MANIFEST_DIR", "/checkout"),
    ]
    .map(|(name, value)| (name.into(), value.into()))
    .to_vec()
}

#[test]
fn only_a_test_or_benchmark_has_key_entries() {
    let mut other_target = environment();
    other_target.retain(|(name, _)| name != "CARGO_TARGET_TMPDIR");
    assert!(key_entries(&invocation(&[]), false, other_target).is_empty());

    let marker = BTreeMap::from([(KEY.to_string(), Some("1".to_string()))]);
    assert_eq!(key_entries(&invocation(&[]), false, environment()), marker);
    assert_eq!(
        key_entries(
            &invocation(&["-O", "-C", "opt-level=0"]),
            false,
            environment()
        ),
        marker
    );
}

#[test]
fn an_optimized_test_is_keyed_by_every_path() {
    for level in [&["-O"][..], &["-C", "opt-level=1"], &["-C", "opt-level=s"]] {
        let entries = key_entries(&invocation(level), false, environment());
        assert_eq!(
            entries,
            BTreeMap::from([
                (KEY.to_string(), Some("1".to_string())),
                (
                    "CARGO_TARGET_TMPDIR".to_string(),
                    Some(DIRECTORY_VALUE.to_string())
                ),
                (
                    "CARGO_BIN_EXE_tool".to_string(),
                    Some(PROGRAM_VALUE.to_string())
                ),
            ]),
            "{level:?}"
        );
    }
}

#[test]
fn a_path_in_the_program_is_recorded_once() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("paths-1234");
    let dep_info = directory.path().join("paths-1234.d");
    std::fs::write(&program, format!("\0{PROGRAM_VALUE}\0")).unwrap();
    std::fs::write(&dep_info, "paths-1234: tests/paths.rs\n").unwrap();

    for _ in 0..2 {
        record_embedded(
            &invocation(&[]),
            false,
            environment(),
            [program.clone()],
            &dep_info,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&dep_info).unwrap(),
            format!("paths-1234: tests/paths.rs\n# env-dep:CARGO_BIN_EXE_tool={PROGRAM_VALUE}\n")
        );
    }
    assert_eq!(
        RustcDepInfo::read(&dep_info).unwrap().environment,
        BTreeMap::from([(
            "CARGO_BIN_EXE_tool".to_string(),
            Some(PROGRAM_VALUE.to_string())
        )])
    );
}

#[test]
fn a_program_that_cannot_be_searched_is_an_error() {
    let directory = tempfile::tempdir().unwrap();
    let dep_info = directory.path().join("paths-1234.d");
    std::fs::write(&dep_info, "paths-1234: tests/paths.rs\n").unwrap();
    assert!(
        record_embedded(
            &invocation(&[]),
            false,
            environment(),
            [directory.path().join("missing")],
            &dep_info,
        )
        .is_err()
    );
}

const MANIFEST_VALUE: &str = "/checkout";

/// An object file holding `contents` in a section of this name and kind.
fn object_with(
    format: object::BinaryFormat,
    name: &str,
    kind: SectionKind,
    contents: &[u8],
) -> Vec<u8> {
    use object::write;
    let mut object = write::Object::new(
        format,
        object::Architecture::X86_64,
        object::Endianness::Little,
    );
    let segment = object.segment_name(write::StandardSegment::Data).to_vec();
    let section = object.add_section(segment, name.into(), kind);
    object.append_section_data(section, contents, 1);
    object.write().unwrap()
}

/// An object file holding `text` in its read-only data or its debug strings.
fn object_holding(text: &str, kind: SectionKind) -> Vec<u8> {
    let name = if kind == SectionKind::ReadOnlyData {
        ".rodata"
    } else {
        ".debug_str"
    };
    let contents = format!("\0{text}\0");
    object_with(object::BinaryFormat::Elf, name, kind, contents.as_bytes())
}

/// An archive with these members, whose names are at most 15 bytes long.
fn archive(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = b"!<arch>\n".to_vec();
    for (name, data) in members {
        let name = format!("{name}/");
        let header = format!(
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            0,
            0,
            0,
            644,
            data.len()
        );
        archive.extend(header.as_bytes());
        archive.extend(*data);
        if data.len() % 2 == 1 {
            archive.push(b'\n');
        }
    }
    archive
}

/// Whether the package directory is recorded for a compilation of
/// `/checkout/src/lib.rs` that wrote `contents` to a file of this name.
fn records_manifest_directory(member: bool, name: &str, contents: &[u8]) -> bool {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join(name);
    let dep_info = directory.path().join("paths-1234.d");
    std::fs::write(&output, contents).unwrap();
    std::fs::write(&dep_info, format!("{name}: src/lib.rs src/child.rs\n")).unwrap();
    let mut environment = environment();
    environment.retain(|(name, _)| name == MANIFEST_DIRECTORY);
    record_embedded(&invocation(&[]), member, environment, [output], &dep_info).unwrap();
    RustcDepInfo::read(&dep_info)
        .unwrap()
        .environment
        .get(MANIFEST_DIRECTORY)
        .is_some_and(|value| value.as_deref() == Some(MANIFEST_VALUE))
}

#[test]
fn a_workspace_member_is_keyed_apart_from_results_nothing_searched() {
    let mut other_target = environment();
    other_target.retain(|(name, _)| name == MANIFEST_DIRECTORY);
    assert_eq!(
        key_entries(&invocation(&["-O"]), true, other_target),
        BTreeMap::from([(KEY.to_string(), Some("1".to_string()))])
    );
}

#[test]
fn a_package_directory_in_a_program_counts_outside_debug_information() {
    let loaded = object_holding("/checkout/assets", SectionKind::ReadOnlyData);
    let debug = object_holding("/checkout/src/lib.rs", SectionKind::DebugString);
    assert!(records_manifest_directory(true, "paths-1234", &loaded));
    assert!(!records_manifest_directory(true, "paths-1234", &debug));
    // The same directory in every checkout.
    assert!(!records_manifest_directory(false, "paths-1234", &loaded));
    // Nothing says where the path is in a file of another kind.
    assert!(records_manifest_directory(
        true,
        "paths-1234.wasm",
        b"\0asm /checkout/assets"
    ));
}

#[test]
fn a_package_directory_in_metadata_counts_unless_it_names_a_source() {
    for (metadata, embedded) in [
        (
            &b"\0/checkout/src/lib.rs\xc1/checkout/src/child.rs\xc1"[..],
            false,
        ),
        (b"\0/checkout/src/lib.rs.asset\xc1", true),
        (b"\0/checkout/src/lib.rs\0", true),
        // Where rustc ran, when the package is the workspace root.
        (b"\0/checkout\xc1\x14/checkout/src/lib.rs\xc1", false),
        (b"\0/checkout\xc1\x94\x00/checkout/src/lib.rs\xc1", false),
        (b"\0/checkout\xc1\x0d/out/child.rs\xc1", false),
        (b"\0/checkout\xc1\x0c/out/other.rs\xc1", true),
        (b"\0/checkout\xc1\x0c/out/child.rs\xc1", true),
        (b"\0/checkout\xc1\x08child.rs\xc1", true),
        (b"\0/checkout\xc1\x7f/out/child.rs\xc1", true),
        // The directory alone, as a constant or in a generic function.
        (b"\0/checkout\xc1", true),
        (b"\0/checkout\0\0\x01", true),
        (b"\0/checkout/src/lib.rs\xc1/checkout/assets", true),
    ] {
        let library = archive(&[("lib.rmeta", metadata)]);
        assert_eq!(
            records_manifest_directory(true, "libpaths.rmeta", metadata),
            embedded,
            "{metadata:?}"
        );
        assert_eq!(
            records_manifest_directory(true, "libpaths.rlib", &library),
            embedded,
            "{metadata:?}"
        );
    }
}

#[test]
fn a_package_directory_in_a_library_is_found_in_its_objects() {
    let metadata: &[u8] = b"\0/checkout/src/lib.rs\xc1";
    for (kind, embedded) in [
        (SectionKind::ReadOnlyData, true),
        (SectionKind::DebugString, false),
    ] {
        let object = object_holding("/checkout/assets", kind);
        let library = archive(&[("lib.rmeta", metadata), ("paths.o", &object)]);
        assert_eq!(
            records_manifest_directory(true, "libpaths.rlib", &library),
            embedded,
            "{kind:?}"
        );
        assert_eq!(
            records_manifest_directory(true, "libpaths.a", &library),
            embedded,
            "{kind:?}"
        );
    }
    let mut cut = archive(&[("paths.o", b"/checkout/assets")]);
    cut.truncate(cut.len() - 1);
    assert!(records_manifest_directory(true, "libpaths.rlib", &cut));
}

#[test]
fn metadata_in_a_dynamic_library_is_searched_as_metadata() {
    for format in [
        object::BinaryFormat::Elf,
        object::BinaryFormat::MachO,
        object::BinaryFormat::Coff,
    ] {
        for (metadata, embedded) in [
            (&b"\0/checkout\xc1\x14/checkout/src/lib.rs\xc1"[..], false),
            (b"\0/checkout/assets\xc1", true),
        ] {
            let library = object_with(format, ".rustc", SectionKind::Data, metadata);
            assert_eq!(
                records_manifest_directory(true, "libpaths.so", &library),
                embedded,
                "{format:?}"
            );
        }
    }
}

#[test]
fn where_a_windows_program_keeps_its_debug_information_does_not_count() {
    let record = [
        &b"\0\0\0\0RSDS"[..],
        &[7; 20],
        b"/checkout/target/debug/deps/paths.pdb\0",
    ]
    .concat();
    let program = |contents: &[u8]| {
        object_with(
            object::BinaryFormat::Coff,
            ".rdata",
            SectionKind::ReadOnlyData,
            contents,
        )
    };
    assert!(!records_manifest_directory(
        true,
        "paths.exe",
        &program(&record)
    ));
    let both = [&record[..], b"/checkout/assets\0"].concat();
    assert!(records_manifest_directory(
        true,
        "paths.exe",
        &program(&both)
    ));
    assert!(!records_manifest_directory(
        true,
        "paths.pdb",
        b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\0/checkout/src/lib.rs\0"
    ));
}
