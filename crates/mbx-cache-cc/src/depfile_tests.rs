use super::*;
use crate::manifest_snapshot;
use mbx_cache_core::NoFileDigestCache;
use std::collections::BTreeSet;

#[test]
fn assembler_directives_are_found_in_either_case() {
    for directive in ASSEMBLER_INPUT_DIRECTIVES {
        for directive in [directive.to_vec(), directive.to_ascii_uppercase()] {
            assert!(mentions_assembler_input(&directive, directive.len()));
        }
    }
}

/// A mention cut by the end of a piece, or parted there from the text that
/// tells a directive from a member, is judged as if the file were read whole.
#[test]
fn directives_are_judged_across_every_piece_boundary() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("input");
    let member = "o.include (x);";
    let directive = r#".incbin "x""#;
    for shift in 0..SCAN_LOOKAHEAD_BYTES + 20 {
        for (text, search, reads) in [
            (member, names_assembler_input as DirectiveSearch, false),
            (directive, names_assembler_input, true),
            (directive, mentions_assembler_input, true),
        ] {
            let mut bytes = vec![b'x'; SCAN_CHUNK_BYTES + 4 - shift];
            bytes.extend_from_slice(text.as_bytes());
            bytes.resize(bytes.len() + 300, b'x');
            std::fs::write(&path, &bytes).unwrap();
            let digest = digest_without_directive(&path, search).unwrap();
            let expected = (!reads).then(|| CacheDigest::blake3(&bytes));
            assert_eq!(digest, expected, "{text} at {shift}");
        }
    }
}

#[test]
fn assembler_scan_preserves_conservative_matches_and_near_misses() {
    for bytes in [
        b"".as_slice(),
        b".",
        b".incl .incbi .sinclud",
        b".Lloop: nop",
        &[0xff, 0, b'.'],
    ] {
        assert!(!mentions_assembler_input(bytes, bytes.len()));
    }
    for bytes in [
        b"/* .iNcLuDe */".as_slice(),
        b"prefix.INCBINsuffix",
        b"...sINCLUDE",
    ] {
        assert!(mentions_assembler_input(bytes, bytes.len()));
    }
    // Keep the candidate-byte optimization tied to the directive list.
    assert!(ASSEMBLER_INPUT_DIRECTIVES.iter().all(
        |needle| needle.starts_with(b".") && needle.get(1).is_some_and(u8::is_ascii_lowercase)
    ));
}

#[test]
fn inline_assembly_directives_are_told_from_members_of_the_same_name() {
    for text in [
        r#"asm(".incbin \"blob\"");"#,
        r#"asm(".INCBIN\t\"blob\"");"#,
        r#"asm(".include " FILE);"#,
        r#"#define DIRECTIVE ".incbin""#,
        "asm(STRINGIFY(.sinclude PATH));",
        "#define DIRECTIVE .incbin",
        "#define DIRECTIVE .include\n(void)0;",
    ] {
        assert!(names_assembler_input(text.as_bytes(), text.len()), "{text}");
    }
    for text in [
        "box.include(point);",
        "box.include (point);",
        "options.include = true;",
        "struct options o = { .include = 1 };",
        "if (o.include.size()) o.include[0] = o.include->next;",
        "bool b = o.include;",
        "o.includes, o.include_dirs, o.incbin2",
        "/// paths to search for `.include` directives",
        "#include <stdio.h>",
    ] {
        assert!(
            !names_assembler_input(text.as_bytes(), text.len()),
            "{text}"
        );
    }
}

#[test]
fn parses_gnu_depfiles_with_continuations_escaped_spaces_and_dollar_signs() {
    let depfile = "entropy.o: lib/entropy.c \\\n  lib/entropy.h \\\n  /usr/include/stdio.h\n";
    let parsed = CcDepfile::parse(depfile).expect("depfile should parse");
    assert_eq!(
        parsed.files,
        [
            PathBuf::from("lib/entropy.c"),
            PathBuf::from("lib/entropy.h"),
            PathBuf::from("/usr/include/stdio.h"),
        ]
    );

    let escaped = "a.o: some\\ dir/a.c price$$.h\n";
    let parsed = CcDepfile::parse(escaped).expect("escapes should parse");
    assert_eq!(
        parsed.files,
        [PathBuf::from("some dir/a.c"), PathBuf::from("price$.h")]
    );
}

#[test]
fn only_the_first_rule_contributes_prerequisites() {
    let depfile = "a.o: a.c a.h\n\na.h:\n";
    let parsed = CcDepfile::parse(depfile).expect("depfile should parse");
    assert_eq!(parsed.files, [PathBuf::from("a.c"), PathBuf::from("a.h")]);
}

#[test]
fn malformed_depfiles_bypass_caching() {
    for contents in [
        "no rule here\n",
        "a.o: a.c\\",
        "a.o: we\\?ird.c\n",
        "a.o: $(VAR).c\n",
    ] {
        assert_eq!(
            CcDepfile::parse(contents).unwrap_err().kind(),
            "malformed-depfile",
            "{contents:?} should bypass"
        );
    }
}

fn write(directory: &Path, name: &str, contents: &str) -> PathBuf {
    let path = directory.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    std::fs::write(&path, contents).expect("write file");
    path
}

#[test]
fn recursive_manifests_drop_directories_an_ancestor_already_covers() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let root = workspace.path().join("include");
    let generated = workspace.path().join("generated");
    std::fs::create_dir_all(root.join("crypto/fipsmodule")).expect("nested include directory");
    std::fs::create_dir_all(&generated).expect("separate include directory");
    let directories = BTreeSet::from([
        root.join("crypto/fipsmodule"),
        root.clone(),
        root.join("crypto"),
        generated.clone(),
    ]);

    assert_eq!(minimal_manifest_directories(directories), [generated, root]);
}

#[test]
fn a_parent_path_does_not_cover_a_directory_that_escapes_through_dot_dot() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let include = workspace.path().join("include");
    let sibling = workspace.path().join("sibling");
    std::fs::create_dir_all(&include).expect("include directory");
    std::fs::create_dir_all(&sibling).expect("sibling directory");
    let escaped = include.join("../sibling");

    assert_eq!(
        minimal_manifest_directories(BTreeSet::from([include.clone(), escaped.clone()])),
        [include, escaped]
    );
}

/// `/I` keeps the caller's spelling and `/sourceDependencies` reports lower
/// case, so one directory arrives under two. Which spelling a run saw first
/// must not decide the manifest it keys, or publication and replay disagree.
#[cfg(windows)]
#[test]
fn spellings_of_one_windows_directory_share_one_manifest_in_any_order() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let caller = workspace.path().join("Include");
    std::fs::create_dir_all(caller.join("Sub")).expect("include directory");
    let reported = workspace.path().join("include");
    let reported_child = reported.join("sub");
    let both = [caller.clone(), reported.clone()];
    let first = minimal_manifest_directories(both.iter().cloned().collect());
    let second = minimal_manifest_directories(both.iter().rev().cloned().collect());
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first, second);
    // A descendant reported in lower case is covered by the caller's spelling.
    let nested = minimal_manifest_directories(BTreeSet::from([caller.clone(), reported_child]));
    assert_eq!(nested, [caller]);
}

/// The 8.3 spelling of an existing path, or `None` on a volume without them.
#[cfg(windows)]
fn short_spelling(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut short = vec![0_u16; 32_768];
    // SAFETY: `wide` ends in a null, and the length passed is that of `short`.
    let length = unsafe {
        GetShortPathNameW(
            wide.as_ptr(),
            short.as_mut_ptr(),
            u32::try_from(short.len()).expect("buffer length"),
        )
    };
    let length = usize::try_from(length).expect("path length");
    assert!(
        length > 0 && length < short.len(),
        "short path: {}",
        std::io::Error::last_os_error()
    );
    let short = PathBuf::from(std::ffi::OsString::from_wide(&short[..length]));
    (short.file_name() != path.file_name()).then_some(short)
}

/// aws-lc-sys passes `/I` by its 8.3 name and `/sourceDependencies` reports
/// the headers beneath it by their long names. A replay knows only the long
/// names, so publication must keep the same directories it does.
#[cfg(windows)]
#[test]
fn a_short_named_directory_covers_its_long_named_children() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let long = workspace.path().join("a long include directory");
    let child = long.join("openssl");
    let other = workspace.path().join("a long include directory too");
    std::fs::create_dir_all(&child).expect("include directory");
    std::fs::create_dir_all(other.join("openssl")).expect("other directory");
    let Some(short) = short_spelling(&long) else {
        eprintln!("skipped: this volume has no 8.3 names");
        return;
    };

    assert_eq!(
        minimal_manifest_directories(BTreeSet::from([short.clone(), child.clone()])),
        std::slice::from_ref(&short)
    );
    assert_eq!(
        minimal_manifest_directories(BTreeSet::from([long.clone(), short.join("openssl")])),
        std::slice::from_ref(&long)
    );
    assert_eq!(
        minimal_manifest_directories(BTreeSet::from([long, short.clone()])).len(),
        1
    );
    // A short name could stand for any long one, but this one does not.
    let unrelated = other.join("openssl");
    assert_eq!(
        minimal_manifest_directories(BTreeSet::from([short.clone(), unrelated.clone()])),
        [short, unrelated]
    );
}

#[cfg(windows)]
#[test]
fn a_verbatim_directory_and_its_ordinary_spelling_cover_each_other() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let plain = workspace.path().join("include");
    std::fs::create_dir_all(plain.join("sub")).expect("include directory");
    let verbatim = std::fs::canonicalize(&plain).expect("canonical directory");
    assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));

    for (ancestor, descendant) in [(&plain, &verbatim), (&verbatim, &plain)] {
        assert_eq!(
            minimal_manifest_directories(BTreeSet::from([
                ancestor.clone(),
                descendant.join("sub")
            ])),
            std::slice::from_ref(ancestor)
        );
    }
}

#[cfg(windows)]
#[test]
fn only_spellings_of_one_volume_and_path_are_worth_resolving() {
    let may = |ancestor: &str, descendant: &str| {
        may_spell_a_prefix_of(Path::new(ancestor), Path::new(descendant))
    };
    assert!(may(r"C:\Work", r"c:\work\sub"));
    assert!(may(r"C:\LONGNA~1\inc", r"C:\long name\inc\sub"));
    assert!(may(r"C:\work", r"\\?\C:\work\sub"));
    assert!(may(r"\\server\share\inc", r"\\?\UNC\Server\share\inc"));
    assert!(may(r"\\server\ÉTÉ\inc", r"\\server\été\inc\sub"));
    assert!(!may(r"C:\work", r"\\?\D:\work\sub"));
    assert!(!may(r"\\server\share\inc", r"\\server\other\inc"));
    assert!(!may(r"C:\LONGNA~1\inc", r"C:\long name\src"));
    assert!(!may(r"C:\work\sub", r"C:\work"));
}

#[cfg(unix)]
#[test]
fn a_parent_manifest_claims_a_directory_reached_through_a_symlink() {
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().expect("tempdir");
    let include = workspace.path().join("include");
    let generated = workspace.path().join("generated");
    std::fs::create_dir_all(&include).expect("include directory");
    std::fs::create_dir_all(generated.join("nested")).expect("generated directory");
    symlink(&generated, include.join("linked")).expect("directory symlink");
    let linked = include.join("linked/nested");

    assert_eq!(
        minimal_manifest_directories(BTreeSet::from([include.clone(), linked])),
        std::slice::from_ref(&include)
    );

    // The walk stays out of a system root, so its parent does not cover it.
    symlink("/usr/include", include.join("system")).expect("directory symlink");
    let system = include.join("system");
    assert_eq!(
        minimal_manifest_directories(BTreeSet::from([include.clone(), system.clone()])),
        [include, system]
    );
}

/// Amalgamated sources name one tree through many parent-directory spellings.
#[test]
fn equivalent_parent_paths_share_one_manifest_budget_and_track_new_headers() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().join("include");
    let source = write(&root, "source.c", "int value;\n");
    for index in 0..1024 {
        write(&root, &format!("header-{index}.h"), "");
    }
    let mut directories = BTreeSet::from([root.clone()]);
    for index in 0..20 {
        let child = root.join(format!("part-{index}"));
        std::fs::create_dir(&child).unwrap();
        directories.insert(child.join(".."));
    }
    assert_eq!(
        minimal_manifest_directories(directories.clone()).as_slice(),
        std::slice::from_ref(&root)
    );
    let collect = || {
        CcDiscoveredInputs::collect(
            workspace.path(),
            BTreeSet::from([source.clone()]),
            directories.clone(),
            &NoFileDigestCache,
        )
        .unwrap()
    };
    let before = collect();
    assert_eq!(before.inputs.len(), 2);
    write(&root, "new-shadow.h", "");
    let after = collect();
    assert_ne!(before.inputs, after.inputs);
}

/// Failed path resolution must not be mistaken for an equivalent root.
#[test]
fn nonexistent_parent_traversals_keep_their_own_manifest() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().join("include");
    std::fs::create_dir(&root).unwrap();
    let missing = root.join("missing/..");
    let minimal = minimal_manifest_directories(BTreeSet::from([root.clone(), missing.clone()]));
    assert_eq!(minimal.len(), 2);
    assert!(minimal.contains(&root) && minimal.contains(&missing));
}

/// A lexical `..` may escape through a link, including after an earlier scan.
#[cfg(unix)]
#[test]
fn replacing_a_parent_traversal_with_a_symlink_stops_deduplication() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().join("include");
    let child = root.join("child");
    let external = workspace.path().join("external/nested");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::create_dir_all(&external).unwrap();
    let alias = child.join("..");
    let directories = BTreeSet::from([root.clone(), alias.clone()]);
    assert_eq!(
        minimal_manifest_directories(directories.clone()).as_slice(),
        std::slice::from_ref(&root)
    );
    std::fs::remove_dir(&child).unwrap();
    std::os::unix::fs::symlink(&external, &child).unwrap();
    let minimal = minimal_manifest_directories(directories);
    assert_eq!(minimal.len(), 2);
    assert!(minimal.contains(&root) && minimal.contains(&alias));
}

#[test]
fn timestamp_macro_tokens_in_any_read_file_bypass() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    let source = write(root, "a.c", "int main(void) { return 0; }\n");
    let header = write(root, "a.h", "/* built on __DATE__ */\n");

    let clean = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source.clone()]),
        BTreeSet::new(),
        &NoFileDigestCache,
    )
    .expect("clean inputs should be discovered");
    assert_eq!(clean.inputs.len(), 1);

    let reason = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source, header]),
        BTreeSet::new(),
        &NoFileDigestCache,
    )
    .unwrap_err();
    assert_eq!(reason.kind(), "embedded-timestamp-macro");
}

#[test]
fn file_macro_alone_does_not_bypass() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    let source = write(root, "a.c", "#define A() assert(__FILE__ != 0)\n");
    let discovered = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source]),
        BTreeSet::new(),
        &NoFileDigestCache,
    )
    .expect("__FILE__ is not a timestamp macro");
    assert_eq!(discovered.inputs.len(), 1);
}

#[test]
fn a_timestamp_macro_split_across_a_read_boundary_is_still_found() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    let mut contents = "a".repeat(64 * 1024 - 4);
    contents.push_str("__TIMESTAMP__");
    let source = write(root, "a.c", &contents);
    let reason = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source]),
        BTreeSet::new(),
        &NoFileDigestCache,
    )
    .unwrap_err();
    assert_eq!(reason.kind(), "embedded-timestamp-macro");
}

#[test]
fn include_directory_manifests_change_the_key_when_a_shadowing_header_appears() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    let source = write(root, "src/a.c", "int a(void) { return 0; }\n");
    let include = root.join("include");
    std::fs::create_dir_all(&include).expect("create include dir");
    write(&include, "used.h", "int a(void);\n");

    let before = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source.clone()]),
        BTreeSet::from([include.clone()]),
        &NoFileDigestCache,
    )
    .expect("discovery");

    // A header that nothing read yet, but that would now shadow a later
    // lookup, must still change the manifest digest.
    write(&include, "shadowing.h", "int a(void);\n");
    let after = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source]),
        BTreeSet::from([include.clone()]),
        &NoFileDigestCache,
    )
    .expect("discovery");

    let manifest = |inputs: &CcDiscoveredInputs| {
        inputs
            .inputs
            .iter()
            .find(|input| is_manifest_input(&input.path))
            .expect("manifest input")
            .digest
            .clone()
    };
    assert_ne!(manifest(&before), manifest(&after));
    // The file inputs themselves are untouched, so only the manifest moved.
    assert_eq!(
        before.files().next().expect("file").digest,
        after.files().next().expect("file").digest,
    );
}

#[test]
fn assembly_names_contribute_to_include_manifests() {
    let directory = tempfile::tempdir().expect("tempdir");
    let include = directory.path().join("include");
    std::fs::create_dir_all(&include).expect("create include dir");
    let directories = BTreeSet::from([include.clone()]);
    let before = manifest_snapshot(&directories).expect("initial manifest");

    write(&include, "constants.S", ".equ constant, 1\n");
    let after = manifest_snapshot(&directories).expect("updated manifest");
    assert_ne!(before, after);
}

#[test]
fn a_missing_include_directory_has_an_empty_manifest_rather_than_an_error() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    let source = write(root, "a.c", "int a(void) { return 0; }\n");
    let discovered = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source]),
        BTreeSet::from([root.join("absent")]),
        &NoFileDigestCache,
    )
    .expect("a directory that does not exist yet is not an error");
    assert_eq!(discovered.inputs.len(), 2);
}

#[test]
fn discovery_rejects_inputs_modified_during_compilation() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    let source = write(root, "a.c", "int a(void) { return 0; }\n");
    let discovered = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source.clone()]),
        BTreeSet::new(),
        &NoFileDigestCache,
    )
    .expect("discovery");

    // A file written before the compile started is what produced the object.
    assert!(
        discovered
            .verify_not_modified_since(SystemTime::now() + std::time::Duration::from_secs(60))
            .is_ok()
    );
    // A file whose timestamp lands at or after the compile start could have
    // been written by something racing the compiler, so it cannot be trusted.
    assert_eq!(
        discovered
            .verify_not_modified_since(SystemTime::UNIX_EPOCH)
            .unwrap_err()
            .kind(),
        "input-modified-during-compilation"
    );

    std::fs::write(&source, "int a(void) { return 1; }\n").expect("rewrite");
    assert_eq!(discovered.verify().unwrap_err().kind(), "input-changed");
}

#[test]
fn discovery_rejects_an_input_at_the_compilation_barrier() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    let source = write(root, "a.c", "int a(void) { return 0; }\n");
    let started_at = std::fs::metadata(&source).unwrap().modified().unwrap();
    let discovered = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source]),
        BTreeSet::new(),
        &NoFileDigestCache,
    )
    .expect("discovery");

    assert_eq!(
        discovered
            .verify_not_modified_since_with_snapshots(started_at, &BTreeMap::new())
            .unwrap_err()
            .kind(),
        "input-modified-during-compilation"
    );
}

#[cfg(unix)]
#[test]
fn precompile_snapshot_does_not_depend_on_the_host_clock() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    write(root, "a.c", "int a(void) { return 0; }\n");
    std::fs::create_dir(root.join("nested")).expect("nested directory");
    let source = root.join("nested/../a.c");
    let discovered = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source.clone()]),
        BTreeSet::new(),
        &NoFileDigestCache,
    )
    .expect("discovery");
    let snapshot = mbx_cache_core::FileSnapshot::capture(&source)
        .unwrap()
        .unwrap();
    let before = BTreeMap::from([(source.clone(), snapshot)]);

    discovered
        .verify_not_modified_since_with_snapshots(SystemTime::UNIX_EPOCH, &before)
        .expect("an unchanged identity is independent of clock offset");

    // Let the coarse ZFS timestamp tick advance before this same-length rewrite.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&source, "int a(void) { return 1; }\n").expect("rewrite");
    let discovered = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source.clone()]),
        BTreeSet::new(),
        &NoFileDigestCache,
    )
    .expect("discovery after compilation");
    assert_eq!(
        discovered
            .verify_not_modified_since_with_snapshots(
                SystemTime::now() + std::time::Duration::from_secs(60),
                &before,
            )
            .unwrap_err()
            .kind(),
        "input-modified-during-compilation"
    );
}

#[test]
fn discovery_requires_an_absolute_working_directory() {
    assert_eq!(
        CcDiscoveredInputs::collect(
            Path::new("relative"),
            BTreeSet::new(),
            BTreeSet::new(),
            &NoFileDigestCache,
        )
        .unwrap_err()
        .kind(),
        "relative-working-directory"
    );
}

/// A build writes objects, dependency files, and archives into the same
/// directories a generated header lives in. None of those can shadow an
/// include, and counting them would make the key depend on how many sibling
/// compilations had finished by the time this one was discovered.
#[test]
fn manifests_ignore_files_that_could_never_shadow_an_include() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    let include = root.join("include");
    std::fs::create_dir_all(&include).expect("create include dir");
    write(&include, "config.h", "#define V 1\n");

    let manifest = |directory: &Path| {
        manifest_snapshot(&BTreeSet::from([directory.to_path_buf()]))
            .expect("snapshot")
            .remove(directory)
            .expect("directory manifest")
    };
    let before = manifest(&include);

    // A sibling object landing beside the generated header must not move the
    // key.
    write(&include, "a.o", "\0object\0");
    write(&include, "a.d", "a.o: a.c\n");
    write(&include, "libfoo.a", "!<arch>\n");
    assert_eq!(before, manifest(&include));

    // A header appearing there still does.
    write(&include, "shadowing.h", "#define V 2\n");
    assert_ne!(before, manifest(&include));
}

/// A source can satisfy an `#include` too -- `#include "generated.c"` is
/// unusual but legal -- so one appearing in a search directory has to move the
/// key. Counting them is safe because a build writes its generated sources
/// before compiling, unlike the objects it emits during.
#[test]
fn a_source_appearing_in_a_search_directory_changes_the_manifest() {
    let directory = tempfile::tempdir().expect("tempdir");
    let include = directory.path().join("include");
    std::fs::create_dir_all(&include).expect("create include dir");
    write(&include, "used.h", "int a(void);\n");

    let manifest = |directory: &Path| {
        manifest_snapshot(&BTreeSet::from([directory.to_path_buf()]))
            .expect("snapshot")
            .remove(directory)
            .expect("directory manifest")
    };
    let before = manifest(&include);
    for source in ["shadow.c", "shadow.cpp", "shadow.cc", "shadow.cxx"] {
        write(&include, source, "int a(void) { return 0; }\n");
        assert_ne!(
            before,
            manifest(&include),
            "{source} can satisfy an #include and must move the key"
        );
        std::fs::remove_file(include.join(source)).expect("remove");
    }
}

/// Extensionless names are how C++ standard headers are spelled, and projects
/// ship their own, so they stay in the manifest.
#[test]
fn extensionless_names_count_as_includable() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    let include = root.join("include");
    std::fs::create_dir_all(&include).expect("create include dir");
    let manifest = |directory: &Path| {
        manifest_snapshot(&BTreeSet::from([directory.to_path_buf()]))
            .expect("snapshot")
            .remove(directory)
            .expect("directory manifest")
    };
    let empty = manifest(&include);
    write(&include, "vector", "#pragma once\n");
    assert_ne!(empty, manifest(&include));
}

/// A precompiled header answers an `#include` without being named by one:
/// GCC prefers `foo.h.gch` over `foo.h` with nothing on the command line to
/// say so. Nothing else in the adapter can see that substitution, so the
/// manifest has to.
#[test]
fn a_precompiled_header_appearing_beside_its_header_changes_the_manifest() {
    let directory = tempfile::tempdir().expect("tempdir");
    let include = directory.path().join("include");
    std::fs::create_dir_all(&include).expect("create include dir");
    write(&include, "foo.h", "#define V 1\n");

    let manifest = |directory: &Path| {
        manifest_snapshot(&BTreeSet::from([directory.to_path_buf()]))
            .expect("snapshot")
            .remove(directory)
            .expect("directory manifest")
    };
    let before = manifest(&include);
    for precompiled in ["foo.h.gch", "foo.h.pch"] {
        write(&include, precompiled, "\0precompiled\0");
        assert_ne!(
            before,
            manifest(&include),
            "{precompiled} can answer an #include and must move the key"
        );
        std::fs::remove_file(include.join(precompiled)).expect("remove");
    }
}

/// A ledger that vouches for one cc input identity.
struct VouchingLedger {
    known: mbx_cache_core::FileIdentity,
    digest: CacheDigest,
}

impl mbx_cache_core::FileDigestCache for VouchingLedger {
    fn find(
        &self,
        scope: mbx_cache_core::FileDigestScope,
        files: &[mbx_cache_core::FileIdentity],
    ) -> Vec<Option<CacheDigest>> {
        assert_eq!(scope, mbx_cache_core::FileDigestScope::CcInput);
        files
            .iter()
            .map(|file| (*file == self.known).then(|| self.digest.clone()))
            .collect()
    }

    fn record(
        &self,
        _scope: mbx_cache_core::FileDigestScope,
        _entries: Vec<mbx_cache_core::RecordedFileDigest>,
    ) {
    }
}

#[test]
fn a_vouched_cc_input_skips_the_scan_it_already_passed() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    // The macro token would bypass on a first encounter; a cc-scope ledger
    // entry says this exact identity already passed the scan, so neither the
    // scan nor the hash reads the file again.
    let source = write(root, "a.c", "/* __DATE__ */ int main(void) { return 0; }\n");
    let metadata = std::fs::metadata(&source).expect("metadata");
    let digest = CacheDigest {
        algorithm: "blake3".into(),
        hash: "d".repeat(64),
        size: metadata.len(),
    };
    let ledger = VouchingLedger {
        known: mbx_cache_core::FileIdentity::describe(&source, &metadata).expect("identity"),
        digest: digest.clone(),
    };

    let discovered = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([source.clone()]),
        BTreeSet::new(),
        &ledger,
    )
    .expect("the vouched identity answers without a scan");
    assert_eq!(discovered.inputs.len(), 1);
    assert_eq!(discovered.inputs[0].digest, digest);

    // Rewrite the file to a new length: the identity no longer matches, so
    // the scan runs and the macro token bypasses again.
    std::fs::write(&source, "/* __DATE__ */ int main(void) { return 12345; }\n").expect("rewrite");
    let reason =
        CcDiscoveredInputs::collect(root, BTreeSet::from([source]), BTreeSet::new(), &ledger)
            .unwrap_err();
    assert_eq!(reason.kind(), "embedded-timestamp-macro");
}

#[test]
fn parses_msvc_source_dependencies() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("deps.json");
    std::fs::write(
        &path,
        r#"{"Version":"1.2","Data":{"Source":"src\\a.c","ProvidedModule":"","ImportedModules":[],"Includes":["include\\a.h","C:\\SDK\\stdio.h"]}}"#,
    )
    .expect("write dependency JSON");

    let dependencies = CcDepfile::read_msvc(&path).expect("parse");
    assert_eq!(
        dependencies.files,
        [
            PathBuf::from("include\\a.h"),
            PathBuf::from("C:\\SDK\\stdio.h")
        ]
    );
}

/// A ledger that answers one known identity with a fixed digest.
#[cfg(unix)]
struct SentinelLedger {
    known: FileIdentity,
    digest: CacheDigest,
}

#[cfg(unix)]
impl FileDigestCache for SentinelLedger {
    fn find(&self, _scope: FileDigestScope, files: &[FileIdentity]) -> Vec<Option<CacheDigest>> {
        files
            .iter()
            .map(|file| (*file == self.known).then(|| self.digest.clone()))
            .collect()
    }

    fn record(&self, _scope: FileDigestScope, _entries: Vec<RecordedFileDigest>) {}
}

#[cfg(unix)]
struct ReplacingLedger {
    path: PathBuf,
    replacement: PathBuf,
    recorded: std::sync::Mutex<Vec<RecordedFileDigest>>,
}

#[cfg(unix)]
impl FileDigestCache for ReplacingLedger {
    fn find(&self, scope: FileDigestScope, files: &[FileIdentity]) -> Vec<Option<CacheDigest>> {
        assert_eq!(scope, FileDigestScope::CcInput);
        assert_eq!(files.len(), 1);
        std::fs::remove_file(&self.path).expect("remove old input");
        std::fs::rename(&self.replacement, &self.path).expect("replace input");
        // Digests of files changed this moment are withheld from reuse.
        std::thread::sleep(std::time::Duration::from_millis(50));
        vec![None]
    }

    fn record(&self, scope: FileDigestScope, entries: Vec<RecordedFileDigest>) {
        assert_eq!(scope, FileDigestScope::CcInput);
        self.recorded.lock().unwrap().extend(entries);
    }
}

#[cfg(unix)]
#[test]
fn cc_discovery_binds_a_replacement_digest_to_the_replacement_identity() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    let header = write(root, "a.h", "int a(void);\n");
    std::fs::File::options()
        .write(true)
        .open(&header)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
        .unwrap();
    let replacement = write(root, "replacement.h", "int b(void);\n");
    std::fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
        .unwrap();
    let ledger = ReplacingLedger {
        path: header.clone(),
        replacement,
        recorded: std::sync::Mutex::new(Vec::new()),
    };

    let discovered = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([header.clone()]),
        BTreeSet::new(),
        &ledger,
    )
    .expect("discovery");
    let current = FileIdentity::for_digest_cache(&header, &std::fs::metadata(&header).unwrap())
        .unwrap()
        .unwrap();
    let digest = CacheDigest::blake3_file(&header).unwrap();

    assert_eq!(discovered.inputs[0].digest, digest);
    assert_eq!(discovered.identities[0].as_ref(), Some(&current));
    assert_eq!(
        ledger.recorded.lock().unwrap().as_slice(),
        &[RecordedFileDigest {
            file: current,
            digest,
        }]
    );
    discovered.verify().expect("unchanged replacement verifies");
}

/// Verification confirms an input by the identity `collect` recorded rather
/// than by reading it again, and reads it again once that identity has moved.
/// Only where the identity carries a change time.
#[cfg(unix)]
#[test]
fn verification_trusts_an_unchanged_identity_and_rereads_a_changed_one() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = directory.path();
    let header = write(root, "a.h", "int a(void);\n");
    let metadata = std::fs::metadata(&header).expect("metadata");
    // Hashing could never produce the sentinel, so a verify that passes can
    // only have trusted the identity.
    let sentinel = CacheDigest {
        algorithm: "blake3".into(),
        hash: "c".repeat(64),
        size: metadata.len(),
    };
    let ledger = SentinelLedger {
        known: FileIdentity::describe(&header, &metadata).expect("identity"),
        digest: sentinel.clone(),
    };
    let discovered = CcDiscoveredInputs::collect(
        root,
        BTreeSet::from([header.clone()]),
        BTreeSet::from([root.to_path_buf()]),
        &ledger,
    )
    .expect("discovery");
    assert_eq!(discovered.files().next().expect("input").digest, sentinel);

    discovered.verify().expect("an unchanged identity verifies");

    // Same length, new bytes: the write moves the identity, so the file is
    // read again and the sentinel no longer describes it.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&header, "int b(void);\n").expect("rewrite");
    assert_eq!(discovered.verify().unwrap_err().kind(), "input-changed");
}

/// The list the shim writes for a caller reads back through the same parser,
/// escapes exactly what the parser unescapes, quotes only the targets that
/// asked for it, and gives every header but the source a phony rule when `-MP`
/// asked.
#[test]
fn a_rendered_caller_depfile_reads_back_and_quotes_like_the_driver() {
    let files = vec![
        PathBuf::from("/src/a.c"),
        PathBuf::from("/src/my dir/a.h"),
        PathBuf::from("/src/#odd$/b.h"),
    ];
    let targets = [
        crate::DepfileTarget {
            name: "$(OBJ)".into(),
            quoted: false,
        },
        crate::DepfileTarget {
            name: "out/a b.o".into(),
            quoted: true,
        },
    ];

    let rendered = CcDepfile::render(&targets, &files, Path::new("/src/a.c"), true);

    assert_eq!(
        rendered,
        "$(OBJ) out/a\\ b.o: \\\n /src/a.c \\\n /src/my\\ dir/a.h \\\n /src/\\#odd$$/b.h\n/src/my\\ dir/a.h:\n/src/\\#odd$$/b.h:\n"
    );
    assert_eq!(CcDepfile::parse(&rendered).unwrap().files, files);

    let plain = CcDepfile::render(&targets[1..], &files[..1], Path::new("/src/a.c"), false);
    assert_eq!(plain, "out/a\\ b.o: \\\n /src/a.c\n");
}

#[test]
fn every_manifest_request_enumerates_and_charges_the_budget() {
    use std::cell::Cell;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("nested")).unwrap();
    for n in 0..1000 {
        std::fs::write(
            root.path().join(format!("nested/header{n}.h")),
            b"#define X 1",
        )
        .unwrap();
    }
    let reads = Cell::new(0);
    let enumerate = |path: &Path| {
        reads.set(reads.get() + 1);
        std::fs::read_dir(path)
    };
    let mut budget = 0;
    let first = include_manifest_with(root.path(), &mut budget, &enumerate).unwrap();
    assert_eq!(reads.get(), 2);
    assert_eq!(budget, 1000);
    // Unchanged directory metadata must not suppress the second walk: a
    // header can change within one timestamp tick.
    reads.set(0);
    let mut budget = 0;
    let second = include_manifest_with(root.path(), &mut budget, &enumerate).unwrap();
    assert_eq!(first, second);
    assert_eq!(reads.get(), 2);
    assert_eq!(budget, 1000);
    assert!(matches!(
        include_manifest_with(root.path(), &mut (MAX_MANIFEST_ENTRIES - 999), &enumerate),
        Err(CcBypassReason::TooManyInputs)
    ));
}

#[cfg(unix)]
#[test]
fn manifest_detects_nested_header_creation_removal_and_precompiled_headers() {
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join("a.h"), b"#define X 1").unwrap();
    let original = include_manifest(root.path(), &mut 0).unwrap();
    for name in ["optional.h", "a.h.gch", "new.inc"] {
        std::fs::write(nested.join(name), b"new").unwrap();
        let changed = include_manifest(root.path(), &mut 0).unwrap();
        assert_ne!(original, changed, "{name} appearing must invalidate");
        std::fs::remove_file(nested.join(name)).unwrap();
        assert_eq!(original, include_manifest(root.path(), &mut 0).unwrap());
    }
    let new_dir = nested.join("new");
    std::fs::create_dir(&new_dir).unwrap();
    std::fs::write(new_dir.join("a.h"), b"another").unwrap();
    assert_ne!(original, include_manifest(root.path(), &mut 0).unwrap());
}

#[cfg(unix)]
#[test]
fn manifest_does_not_mask_directory_replacement_or_missing_roots() {
    let root = tempfile::tempdir().unwrap();
    let include = root.path().join("include");
    let empty = include_manifest(&include, &mut 0).unwrap();
    std::fs::create_dir(&include).unwrap();
    std::fs::write(include.join("a.h"), b"a").unwrap();
    let first = include_manifest(&include, &mut 0).unwrap();
    assert_ne!(empty, first);
    std::fs::rename(&include, root.path().join("old")).unwrap();
    std::fs::create_dir(&include).unwrap();
    std::fs::write(include.join("b.h"), b"b").unwrap();
    assert_ne!(first, include_manifest(&include, &mut 0).unwrap());
}

#[test]
fn mutation_between_manifest_requests_is_observed() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.h"), b"a").unwrap();
    let before = include_manifest(root.path(), &mut 0).unwrap();
    std::fs::write(root.path().join("b.h"), b"b").unwrap();
    let after = include_manifest(root.path(), &mut 0).unwrap();
    assert_ne!(before, after);
    std::fs::remove_file(root.path().join("b.h")).unwrap();
    assert_eq!(before, include_manifest(root.path(), &mut 0).unwrap());
}

#[cfg(unix)]
#[test]
fn restoring_directory_mtime_does_not_hide_a_new_header() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.h"), b"a").unwrap();
    let modified = root.path().metadata().unwrap().modified().unwrap();
    let before = include_manifest(root.path(), &mut 0).unwrap();
    std::fs::write(root.path().join("b.h"), b"b").unwrap();
    std::fs::File::open(root.path())
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_ne!(before, include_manifest(root.path(), &mut 0).unwrap());
}

#[cfg(unix)]
#[test]
fn a_header_added_behind_a_symlinked_directory_changes_the_manifest() {
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().unwrap();
    let include = workspace.path().join("include");
    let nested = workspace.path().join("elsewhere/nested");
    let further = workspace.path().join("further");
    std::fs::create_dir_all(&include).unwrap();
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&further).unwrap();
    // The name of a link does not say whether an include can go through it.
    symlink("../elsewhere", include.join("sub-1.2")).unwrap();
    symlink("../../further", nested.join("more")).unwrap();
    let manifest = || include_manifest(&include, &mut 0).unwrap();

    let before = manifest();
    for directory in [workspace.path().join("elsewhere"), nested, further] {
        let header = directory.join("v.h");
        std::fs::write(&header, "").unwrap();
        assert_ne!(before, manifest(), "{}", header.display());
        std::fs::remove_file(&header).unwrap();
        // An object there still changes nothing.
        std::fs::write(directory.join("v.o"), "").unwrap();
        assert_eq!(before, manifest());
    }
}

#[cfg(unix)]
fn listed_names(directory: &Path, budget: &mut usize) -> Result<Vec<String>, CcBypassReason> {
    include_names_with(directory, budget, &|path| std::fs::read_dir(path), false)
}

/// Each directory is listed once, under a spelling that does not depend on the
/// order of a listing, so links that form cycles end.
#[cfg(unix)]
#[test]
fn symlinked_directories_that_form_cycles_are_listed_once() {
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().unwrap();
    let include = workspace.path().join("include");
    write(&include, "real/a.h", "");
    write(&workspace.path().join("outside"), "deep/b.h", "");
    symlink(".", include.join("self")).unwrap();
    symlink("../real", include.join("real/again")).unwrap();
    // Leads back to `include` and to a tree another link has listed.
    symlink("..", include.join("up")).unwrap();
    symlink("../outside/deep", include.join("deep")).unwrap();
    // Names no directory, so it stays a file name.
    symlink("missing", include.join("dangling")).unwrap();

    let mut budget = 0;
    let names = listed_names(&include, &mut budget).unwrap();
    assert_eq!(
        names,
        [
            "dangling",
            "deep/b.h",
            "real/a.h",
            "real/again//real",
            "self//",
            "up/include//",
            "up/outside/deep//deep",
        ]
    );
    // The budget runs out exactly where the walk needs one entry more.
    let spent = budget;
    let mut budget = MAX_MANIFEST_ENTRIES - spent;
    listed_names(&include, &mut budget).unwrap();
    assert_eq!(budget, MAX_MANIFEST_ENTRIES);
    assert!(matches!(
        listed_names(&include, &mut (MAX_MANIFEST_ENTRIES - spent + 1)),
        Err(CcBypassReason::TooManyInputs)
    ));

    // One that cannot be followed at all might hold anything.
    symlink("ring", include.join("ring")).unwrap();
    assert!(matches!(
        listed_names(&include, &mut 0),
        Err(CcBypassReason::InputRead { .. })
    ));
}

/// A link can lead to a tree of any size, so reading one costs budget even
/// where nothing in it could answer an include.
#[cfg(unix)]
#[test]
fn everything_behind_a_symlinked_directory_counts_against_the_budget() {
    let workspace = tempfile::tempdir().unwrap();
    let include = workspace.path().join("include");
    let outside = workspace.path().join("outside");
    std::fs::create_dir_all(&include).unwrap();
    for name in ["a.o", "empty/b.o", "c.h"] {
        write(&outside, name, "");
        write(&include, name, "");
    }

    let mut budget = 0;
    assert_eq!(listed_names(&include, &mut budget).unwrap(), ["c.h"]);
    assert_eq!(budget, 1);

    std::os::unix::fs::symlink(&outside, include.join("link")).unwrap();
    budget = 0;
    let names = listed_names(&include, &mut budget).unwrap();
    assert_eq!(names, ["c.h", "link/c.h"]);
    // `c.h`, the link, and the three files and one directory it leads to.
    assert_eq!(budget, 6);
}

/// The walk can meet a directory through more links than the system follows in
/// one path, while the compiler gets there through two. How many it follows
/// differs between systems, so the short way leads to each directory in turn.
#[cfg(unix)]
#[test]
fn a_directory_behind_a_long_chain_of_symlinks_is_listed() {
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().unwrap();
    let include = workspace.path().join("include");
    std::fs::create_dir_all(&include).unwrap();
    let last = 60;
    for number in 0..=last {
        std::fs::create_dir(workspace.path().join(format!("d{number}"))).unwrap();
    }
    for number in 0..last {
        symlink(
            format!("../d{}", number + 1),
            workspace.path().join(format!("d{number}/a")),
        )
        .unwrap();
    }
    symlink("../d0", include.join("a")).unwrap();
    let directories = BTreeSet::from([include.clone(), include.join("z/a")]);
    for number in 0..last {
        symlink(format!("../d{number}"), include.join("z")).unwrap();
        let before = manifest_snapshot(&directories).unwrap();
        let header = workspace.path().join(format!("d{}/value.h", number + 1));
        std::fs::write(&header, "").unwrap();
        assert_ne!(
            before,
            manifest_snapshot(&directories).unwrap(),
            "{}",
            header.display()
        );
        std::fs::remove_file(header).unwrap();
        std::fs::remove_file(include.join("z")).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn a_symlink_into_a_system_root_is_not_followed() {
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().unwrap();
    // Not every machine has it, and a dangling link stays a name as well.
    symlink("/usr/include", workspace.path().join("system")).unwrap();
    assert_eq!(listed_names(workspace.path(), &mut 0).unwrap(), ["system"]);
}

/// Links count as they are found, not once the rest of the tree has been read.
#[cfg(unix)]
#[test]
fn a_scan_stops_at_the_symlink_that_exceeds_the_budget() {
    let workspace = tempfile::tempdir().unwrap();
    let include = workspace.path().join("include");
    write(&include, "sub/a.h", "");
    std::fs::create_dir(workspace.path().join("outside")).unwrap();
    std::os::unix::fs::symlink("../outside", include.join("link")).unwrap();

    let read = std::cell::Cell::new(0);
    let read_dir = |path: &Path| {
        read.set(read.get() + 1);
        std::fs::read_dir(path)
    };
    assert!(matches!(
        include_names_with(&include, &mut { MAX_MANIFEST_ENTRIES }, &read_dir, false),
        Err(CcBypassReason::TooManyInputs)
    ));
    assert_eq!(read.get(), 1);
}

/// Each link leads on to the next, so each name is longer than the last.
#[cfg(unix)]
#[test]
fn a_chain_of_symlinks_with_long_names_is_refused() {
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().unwrap();
    let name = "n".repeat(200);
    let count = MAX_LINK_NAME_BYTES / name.len() + 1;
    for number in 0..=count {
        std::fs::create_dir(workspace.path().join(format!("d{number}"))).unwrap();
    }
    for number in 0..count {
        let link = workspace.path().join(format!("d{number}/{name}"));
        symlink(format!("../d{}", number + 1), link).unwrap();
    }
    assert!(matches!(
        listed_names(&workspace.path().join("d0"), &mut 0),
        Err(CcBypassReason::TooManyInputs)
    ));
    // One link fewer stays within the limit.
    assert!(listed_names(&workspace.path().join("d1"), &mut 0).is_ok());
}

/// A directory that vanishes once a link to it was followed held something the
/// scan did not see. One that is not behind a link stays nothing.
#[cfg(unix)]
#[test]
fn a_directory_that_vanishes_behind_a_symlink_is_refused() {
    let workspace = tempfile::tempdir().unwrap();
    let include = workspace.path().join("include");
    let outside = workspace.path().join("outside");
    std::fs::create_dir_all(include.join("gone")).unwrap();
    std::fs::create_dir(&outside).unwrap();
    let vanish = |path: &Path| {
        if path.ends_with("gone") || path.ends_with("outside") {
            std::fs::remove_dir(path).unwrap();
        }
        std::fs::read_dir(path)
    };
    assert!(include_names_with(&include, &mut 0, &vanish, false).is_ok());

    std::os::unix::fs::symlink(&outside, include.join("link")).unwrap();
    assert!(matches!(
        include_names_with(&include, &mut 0, &vanish, false),
        Err(CcBypassReason::InputRead { .. })
    ));
}
