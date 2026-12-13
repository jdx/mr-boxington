use super::*;

/// A program with `__LINKEDIT` holding one `N_OSO` symbol per name, then the
/// string table, and a signature when `signed`.
fn program(names: &[&str], signed: bool) -> Vec<u8> {
    let commands = 72 + 24 + if signed { 16 } else { 0 };
    let data = HEADER_SIZE + commands + 32;
    let mut strings = vec![0_u8];
    let mut symbols = Vec::new();
    for name in names {
        symbols.extend(u32::try_from(strings.len()).unwrap().to_le_bytes());
        symbols.extend([N_OSO, 0, 1, 0]);
        symbols.extend(0_u64.to_le_bytes());
        strings.extend(name.as_bytes());
        strings.push(0);
    }
    let strings_at = data + symbols.len();
    let strings_end = strings_at + strings.len();
    let signature_at = strings_end.next_multiple_of(16);

    let mut bytes = vec![0_u8; HEADER_SIZE + commands];
    put_u32(&mut bytes, 0, MAGIC_64);
    put_u32(&mut bytes, 16, if signed { 3 } else { 2 });
    put_u32(&mut bytes, 20, commands as u32);
    put_u32(&mut bytes, 32, LC_SEGMENT_64);
    put_u32(&mut bytes, 36, 72);
    bytes[40..50].copy_from_slice(b"__LINKEDIT");
    put_u64(&mut bytes, 32 + 40, data as u64);
    put_u32(&mut bytes, 104, LC_SYMTAB);
    put_u32(&mut bytes, 108, 24);
    put_u32(&mut bytes, 112, data as u32);
    put_u32(&mut bytes, 116, names.len() as u32);
    put_u32(&mut bytes, 120, strings_at as u32);
    put_u32(&mut bytes, 124, strings.len() as u32);
    if signed {
        put_u32(&mut bytes, 128, LC_CODE_SIGNATURE);
        put_u32(&mut bytes, 132, 16);
        put_u32(&mut bytes, 136, signature_at as u32);
        put_u32(&mut bytes, 140, 32);
    }
    bytes.resize(data, 0);
    bytes.extend(symbols);
    bytes.extend(strings);
    if signed {
        bytes.resize(signature_at, 0);
        bytes.extend([0xfa; 32]);
    }
    bytes
}

fn names(bytes: &[u8]) -> Vec<String> {
    entries(bytes, &layout(bytes).unwrap())
        .map(|(_, name)| name.to_owned())
        .collect()
}

#[test]
fn relative_names_that_exist_become_absolute() {
    let profile = tempfile::tempdir().unwrap();
    std::fs::create_dir(profile.path().join("deps")).unwrap();
    std::fs::write(profile.path().join("deps/app.1.rcgu.o"), b"").unwrap();
    std::fs::write(profile.path().join("deps/libdep.rlib"), b"").unwrap();
    let bytes = program(
        &[
            "deps/app.1.rcgu.o",
            "deps/libdep.rlib(dep.o)",
            "deps/gone.o",
            "/toolchain/libstd.rlib(std.o)",
        ],
        true,
    );
    let (output, signed) = rebased(&bytes, profile.path()).unwrap();
    let root = profile.path().display();
    assert!(signed);
    assert_eq!(
        names(&output),
        [
            format!("{root}/deps/app.1.rcgu.o"),
            format!("{root}/deps/libdep.rlib(dep.o)"),
            "deps/gone.o".into(),
            "/toolchain/libstd.rlib(std.o)".into(),
        ]
    );
    // The signature and its command are gone, and `__LINKEDIT` ends where the
    // file does.
    let parsed = layout(&output).unwrap();
    assert!(parsed.signature.is_none());
    assert_eq!(u32_at(&output, 16), Some(2));
    assert_eq!(u32_at(&output, 20), Some(96));
    assert_eq!(output.len() % 16, 0);
    assert_eq!(parsed.strings.end, output.len());
    assert_eq!(
        u64_at(&output, 32 + 40).unwrap() + u64_at(&output, 32 + 48).unwrap(),
        output.len() as u64
    );
    // Absolute names are left as they are.
    assert!(rebased(&output, profile.path()).is_none());
}

#[test]
fn nothing_is_rewritten_without_a_relative_object() {
    let profile = tempfile::tempdir().unwrap();
    assert!(rebased(&program(&["deps/gone.o"], false), profile.path()).is_none());
    assert!(rebased(b"\x7fELF", profile.path()).is_none());
    let truncated = program(&["deps/app.o"], false);
    assert!(rebased(&truncated[..40], profile.path()).is_none());
}

#[test]
fn a_program_names_only_its_own_loose_objects() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("app-1234");
    for object in ["app-1234.a.rcgu.o", "other.b.rcgu.o"] {
        std::fs::write(directory.path().join(object), b"").unwrap();
    }
    std::fs::write(
        &path,
        program(
            &[
                "deps/app-1234.a.rcgu.o",
                "deps/app-1234.missing.rcgu.o",
                "deps/other.b.rcgu.o",
                "deps/libapp.rlib(app-1234.a.rcgu.o)",
            ],
            false,
        ),
    )
    .unwrap();
    assert_eq!(
        unit_objects(&path).unwrap(),
        [directory.path().join("app-1234.a.rcgu.o")]
    );
}
