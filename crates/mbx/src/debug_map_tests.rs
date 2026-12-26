use super::*;

/// A program with `__LINKEDIT` holding one `N_OSO` symbol per name, then the
/// string table, and a signature when `signed`.
fn program(names: &[&str], signed: bool) -> Vec<u8> {
    program_with(names, signed, 0)
}

/// [`program`] with `filler` bytes of something else, standing in for code,
/// between the load commands and `__LINKEDIT`.
fn program_with(names: &[&str], signed: bool, filler: usize) -> Vec<u8> {
    let commands = 72 + 24 + if signed { 16 } else { 0 };
    let data = HEADER_SIZE + commands + 32 + filler;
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
    bytes.resize(data - filler, 0);
    bytes.extend((0..filler).map(|index| (index % 251) as u8));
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

/// `bytes`, from [`program_with`], with the fake signature replaced by one in
/// the form ld64 writes: a lone SHA-256 CodeDirectory flagged linker-signed,
/// over pages of `1 << page_shift` bytes.
#[cfg(unix)]
fn linker_signed(mut bytes: Vec<u8>, page_shift: u8) -> Vec<u8> {
    let parsed = layout(&bytes).unwrap();
    let (command, code_limit) = parsed.signature.unwrap();
    bytes.truncate(code_limit);
    let page = 1_usize << page_shift;
    let identifier = b"app\0";
    let hash_offset = 88 + identifier.len();
    let mut directory = vec![0_u8; 88];
    put_be_u32(&mut directory, 0, CSMAGIC_CODEDIRECTORY);
    put_be_u32(&mut directory, 8, 0x2_0400);
    put_be_u32(&mut directory, 12, CS_LINKER_SIGNED | 0x2);
    put_be_u32(&mut directory, 16, hash_offset as u32);
    put_be_u32(&mut directory, 20, 88);
    put_be_u32(&mut directory, 28, code_limit.div_ceil(page) as u32);
    put_be_u32(&mut directory, 32, code_limit as u32);
    directory[36] = 32;
    directory[37] = CS_HASHTYPE_SHA256;
    directory[39] = page_shift;
    directory.extend_from_slice(identifier);
    // The load commands are signed, so the signature's size and the end of
    // `__LINKEDIT` are set before anything is hashed. ld64 leaves room after
    // the blob.
    let blob_size = 20 + hash_offset + code_limit.div_ceil(page) * 32 + 40;
    put_u32(&mut bytes, command.start + 12, blob_size as u32);
    let file_offset = u64_at(&bytes, parsed.linkedit + 40).unwrap();
    put_u64(
        &mut bytes,
        parsed.linkedit + 48,
        (code_limit + blob_size) as u64 - file_offset,
    );
    for chunk in bytes.chunks(page) {
        directory.extend_from_slice(&<sha2::Sha256 as sha2::Digest>::digest(chunk));
    }
    let length = directory.len() as u32;
    put_be_u32(&mut directory, 4, length);
    let mut blob = Vec::new();
    for word in [
        CSMAGIC_EMBEDDED_SIGNATURE,
        length + 20,
        1,
        CSSLOT_CODEDIRECTORY,
        20,
    ] {
        blob.extend_from_slice(&word.to_be_bytes());
    }
    blob.extend(directory);
    blob.resize(blob_size, 0);
    bytes.extend(blob);
    bytes
}

/// Whether the signature in `bytes` seals exactly the bytes before it, and
/// `__LINKEDIT` ends where the signature does.
#[cfg(unix)]
fn assert_sealed(bytes: &[u8]) {
    let parsed = layout(bytes).unwrap();
    let (command, code_limit) = parsed.signature.unwrap();
    let size = u32_at(bytes, command.start + 12).unwrap() as usize;
    assert_eq!(code_limit + size, bytes.len());
    let signature = LinkerSignature::parse(&bytes[code_limit..], code_limit).unwrap();
    let page = signature.page_size as usize;
    let expected = bytes[..code_limit]
        .chunks(page)
        .map(|chunk| <[u8; 32]>::from(<sha2::Sha256 as sha2::Digest>::digest(chunk)))
        .collect::<Vec<_>>();
    assert_eq!(signature.hashes, expected);
    assert_eq!(
        u64_at(bytes, parsed.linkedit + 40).unwrap() + u64_at(bytes, parsed.linkedit + 48).unwrap(),
        bytes.len() as u64
    );
}

#[cfg(unix)]
#[test]
fn names_under_the_prefix_become_relative_however_they_are_spelled() {
    let cache = tempfile::tempdir().unwrap();
    let profile = cache.path().join("debug");
    std::fs::create_dir_all(profile.join("deps")).unwrap();
    let checkout = tempfile::Builder::new()
        .prefix("work (copy) ")
        .tempdir()
        .unwrap();
    std::os::unix::fs::symlink(cache.path(), checkout.path().join("target")).unwrap();
    let through_link = checkout.path().join("target/debug/deps");
    // Objects need not exist any more: rustc deletes some after linking.
    let object = through_link.join("app.1.rcgu.o").display().to_string();
    let member = format!("{}(dep.o)", through_link.join("libdep.rlib").display());
    let listed = [
        object.as_str(),
        member.as_str(),
        "deps/libother.rlib(other.o)",
        "/toolchain/libstd.rlib(std.o)",
    ];

    let path = profile.join("deps/app");
    std::fs::write(&path, linker_signed(program(&listed, true), 12)).unwrap();
    let length = std::fs::metadata(&path).unwrap().len();
    make_relative(&path, &profile).unwrap();

    let output = std::fs::read(&path).unwrap();
    assert_eq!(
        names(&output),
        [
            "deps/app.1.rcgu.o",
            "deps/libdep.rlib(dep.o)",
            "deps/libother.rlib(other.o)",
            "/toolchain/libstd.rlib(std.o)",
        ]
    );
    assert_eq!(output.len() as u64, length);
    let spelled = checkout.path().display().to_string();
    assert!(
        !output
            .windows(spelled.len())
            .any(|window| window == spelled.as_bytes())
    );
    assert_sealed(&output);
}

#[cfg(unix)]
#[test]
fn a_linker_signed_program_is_patched_and_sealed_again() {
    let profile = tempfile::tempdir().unwrap();
    std::fs::create_dir(profile.path().join("deps")).unwrap();
    std::fs::write(profile.path().join("deps/app.1.rcgu.o"), b"").unwrap();
    std::fs::write(profile.path().join("deps/libdep.rlib"), b"").unwrap();
    let listed = [
        "deps/app.1.rcgu.o",
        "deps/libdep.rlib(dep.o)",
        "deps/gone.o",
        "/toolchain/libstd.rlib(std.o)",
    ];
    for page_shift in [12, 14] {
        // Several pages of code the rewrite must leave as they are.
        let original = linker_signed(program_with(&listed, true, 5 * 4096 + 7), page_shift);
        assert_sealed(&original);
        let path = profile.path().join("app");
        std::fs::write(&path, &original).unwrap();
        assert_eq!(patch(&path, profile.path()).unwrap(), Patched::Rewritten);
        let patched = std::fs::read(&path).unwrap();

        let root = profile.path().display();
        assert_eq!(
            names(&patched),
            [
                format!("{root}/deps/app.1.rcgu.o"),
                format!("{root}/deps/libdep.rlib(dep.o)"),
                "deps/gone.o".into(),
                "/toolchain/libstd.rlib(std.o)".into(),
            ]
        );
        assert_sealed(&patched);
        let filler = layout(&original).unwrap().symbols.start;
        assert_eq!(patched[200..filler], original[200..filler]);
        // The long way names the same objects.
        let (long_way, _) = rebased(&original, profile.path()).unwrap();
        assert_eq!(names(&patched), names(&long_way));
        // Done once; a second pass finds nothing relative left.
        assert_eq!(patch(&path, profile.path()).unwrap(), Patched::Unchanged);
    }
}

#[cfg(unix)]
#[test]
fn signatures_other_than_the_linkers_take_the_long_way() {
    let profile = tempfile::tempdir().unwrap();
    std::fs::create_dir(profile.path().join("deps")).unwrap();
    std::fs::write(profile.path().join("deps/app.1.rcgu.o"), b"").unwrap();
    let path = profile.path().join("app");

    // Unsigned, as an Intel program can be.
    std::fs::write(&path, program(&["deps/app.1.rcgu.o"], false)).unwrap();
    assert_eq!(patch(&path, profile.path()).unwrap(), Patched::Unsupported);

    // Signed by `codesign`, which drops the linker-signed flag.
    let mut resigned = linker_signed(program(&["deps/app.1.rcgu.o"], true), 12);
    let code_limit = layout(&resigned).unwrap().signature.unwrap().1;
    let flags = code_limit + 20 + 12;
    put_be_u32(&mut resigned, flags, 0x2);
    std::fs::write(&path, &resigned).unwrap();
    assert_eq!(patch(&path, profile.path()).unwrap(), Patched::Unsupported);
    assert_eq!(std::fs::read(&path).unwrap(), resigned);

    // Nothing to rename is nothing to do, signed or not.
    std::fs::write(&path, program(&["deps/gone.o"], false)).unwrap();
    assert_eq!(patch(&path, profile.path()).unwrap(), Patched::Unchanged);
    std::fs::write(&path, b"#!/bin/sh\n").unwrap();
    assert_eq!(patch(&path, profile.path()).unwrap(), Patched::Unchanged);
}

/// A program ld64 really linked still runs, and `codesign` accepts its
/// signature, after its debug map is made absolute.
#[cfg(target_os = "macos")]
#[test]
fn a_rewritten_program_runs_and_verifies() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("deps")).unwrap();
    std::fs::write(root.join("deps/main.c"), "int main(void) { return 7; }\n").unwrap();
    let compiled = std::process::Command::new("cc")
        .current_dir(&root)
        .args(["-g", "-c", "deps/main.c", "-o", "deps/app.main.rcgu.o"])
        .status();
    let Ok(compiled) = compiled else {
        eprintln!("skipping: no C compiler");
        return;
    };
    assert!(compiled.success());
    let linked = std::process::Command::new("cc")
        .current_dir(&root)
        // ld64 signs on Apple silicon by default but not on Intel; ask, so
        // every Mac exercises the signed path.
        .args([
            "-g",
            "deps/app.main.rcgu.o",
            "-o",
            "deps/app",
            "-Wl,-adhoc_codesign",
        ])
        .arg(format!("-Wl,-oso_prefix,{}/", root.display()))
        .status()
        .unwrap();
    assert!(linked.success());
    let program = root.join("deps/app");
    assert!(names(&std::fs::read(&program).unwrap()).contains(&"deps/app.main.rcgu.o".into()));
    assert_eq!(patch(&program, &root).unwrap(), Patched::Rewritten);
    assert_eq!(
        names(&std::fs::read(&program).unwrap()),
        [format!("{}/deps/app.main.rcgu.o", root.display())]
    );
    assert_sealed(&std::fs::read(&program).unwrap());
    let verified = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(&program)
        .output()
        .unwrap();
    assert!(
        verified.status.success(),
        "{}",
        String::from_utf8_lossy(&verified.stderr)
    );
    let status = std::process::Command::new(&program).status().unwrap();
    assert_eq!(status.code(), Some(7));
}
