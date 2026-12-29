use super::*;

/// Inside a build the task is the session's run id, so predictions land in the
/// manifest the session commits. Only the standalone fallback is derived here,
/// and it must still be a legal task identity.
#[test]
fn standalone_prediction_tasks_are_valid_shard_identities() {
    let digest = CacheDigest::blake3(b"invocation");
    let task = standalone_prediction_task(&digest);
    assert!(
        mbx_cache_core::is_task_identity(&task),
        "prediction task {task} must satisfy the protocol's identity rules"
    );
}

#[test]
fn standalone_prediction_tasks_shard_rather_than_collecting_every_compile() {
    let shards = (0..64)
        .map(|index| {
            standalone_prediction_task(&CacheDigest::blake3(format!("{index}").as_bytes()))
        })
        .collect::<BTreeSet<_>>();
    assert!(shards.len() > 1, "compiles must not share one manifest");
    assert!(shards.len() <= 256, "shards are bounded by the hash prefix");
}

/// The exempt roots are POSIX paths and the shims are only installed on unix,
/// so this models the platform the feature runs on.
#[cfg(unix)]
#[test]
fn manifest_directories_skip_system_roots_and_include_header_parents() {
    let arguments = ["-I", "include", "-c", "-o", "a.o", "a.c"]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    let invocation = CcInvocation::parse(&arguments).expect("admitted");
    let context = CcActionContext {
        compiler: CcCompilerIdentity {
            family: CcCompilerFamily::Clang,
            version_text: "clang version 17.0.6".into(),
            target: "aarch64-apple-darwin".into(),
            assembler: String::new(),
        },
        working_dir: PathBuf::from("/work/pkg"),
        path_mappings: Vec::new(),
        environment: BTreeMap::new(),
        inputs: Vec::new(),
        search_order_dependent: None,
        search_order_operands: None,
    };
    let files = BTreeSet::from([
        PathBuf::from("/work/pkg/a.c"),
        PathBuf::from("/work/pkg/vendor/deep.h"),
        PathBuf::from("/usr/include/stdio.h"),
    ]);
    let directories = manifest_directories(&invocation, &context, &files);
    assert!(directories.contains(Path::new("/work/pkg/include")));
    assert!(directories.contains(Path::new("/work/pkg/vendor")));
    assert!(directories.contains(Path::new("/work/pkg")));
    assert!(
        !directories.contains(Path::new("/usr/include")),
        "system roots are covered by digests, not by enumerating an SDK"
    );
}

/// A header that appears in a directory `CPATH` names can shadow one the
/// compilation read, exactly as in a directory `-I` names, so both kinds are
/// listed before the compiler runs and again in the key.
#[cfg(unix)]
#[test]
fn search_path_variables_name_directories_to_manifest() {
    let arguments = ["-c", "-o", "a.o", "src/a.c"]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    let invocation = CcInvocation::parse(&arguments).expect("admitted");
    let context = CcActionContext {
        compiler: CcCompilerIdentity {
            family: CcCompilerFamily::AppleClang,
            version_text: "Apple clang version 21.0.0".into(),
            target: "arm64-apple-darwin".into(),
            assembler: String::new(),
        },
        working_dir: PathBuf::from("/work/pkg"),
        path_mappings: Vec::new(),
        environment: BTreeMap::from([
            (
                "CPATH".to_string(),
                Some("/usr/local/include:vendor:".to_string()),
            ),
            (
                "C_INCLUDE_PATH".to_string(),
                Some("/work/shared/include".to_string()),
            ),
            ("SDKROOT".to_string(), Some("/work/sdk".to_string())),
        ]),
        inputs: Vec::new(),
        search_order_dependent: None,
        search_order_operands: None,
    };
    let expected = BTreeSet::from([
        // The source's own directory, as before.
        PathBuf::from("/work/pkg/src"),
        PathBuf::from("/work/pkg/vendor"),
        // The empty element after the trailing separator.
        PathBuf::from("/work/pkg"),
        PathBuf::from("/work/shared/include"),
    ]);
    assert_eq!(searchable_directories(&invocation, &context), expected);
    let files = BTreeSet::from([PathBuf::from("/work/pkg/src/a.c")]);
    assert_eq!(
        manifest_directories(&invocation, &context, &files),
        expected
    );
}

/// `std::env::var` reports a value that is not UTF-8 as an error, which the
/// key would read as the variable being unset.
#[cfg(unix)]
#[test]
fn a_search_path_variable_that_is_not_utf8_is_not_read_as_unset() {
    use std::os::unix::ffi::OsStringExt;
    let bytes = || OsString::from_vec(vec![b'/', 0xff]);
    for name in SEARCH_PATH_ENVIRONMENT.iter().chain(BYPASS_ENVIRONMENT) {
        assert_eq!(
            undecodable_environment(|candidate| (candidate == *name).then(bytes)),
            Some(*name)
        );
    }
    assert_eq!(
        undecodable_environment(|candidate| (candidate == "CPATH").then(|| "/include".into())),
        None
    );
    // Any other variable is the compiler's business.
    assert_eq!(
        undecodable_environment(|candidate| (candidate == "LIBRARY_PATH").then(bytes)),
        None
    );
    assert_eq!(undecodable_environment(|_| None), None);
}

/// GCC resolves its assembler through its own exec prefix, so the first `as` on
/// `PATH` is often not the one it runs. Keying the wrong one would let two
/// toolchains share an entry whose object bytes they do not agree on.
#[test]
fn only_an_absolute_answer_from_the_driver_names_the_assembler() {
    // Spelled per platform: `/toolchain/bin/as` is not an absolute path on
    // Windows, and a test that quietly took the fallback branch there would
    // assert nothing.
    let absolute = if cfg!(windows) {
        r"C:\toolchain\bin\as.exe"
    } else {
        "/toolchain/bin/as"
    };
    assert_eq!(
        named_assembler(&format!("{absolute}\n")),
        Some(PathBuf::from(absolute))
    );
    // A driver that cannot resolve the tool echoes the bare name back, which is
    // its way of saying "search PATH" -- so the caller must fall back, not
    // record a relative name.
    for unresolved in ["as", "as\n", "", "   "] {
        assert_eq!(
            named_assembler(unresolved),
            None,
            "{unresolved:?} does not name an assembler"
        );
    }
}

/// Pins the flag against a real driver: whatever it prints has to be one of the
/// two shapes the caller handles.
///
/// Not every installation resolves the tool -- a macOS box with only the
/// command line tools can echo the bare name back -- so the absolute answer is
/// asserted where it appears rather than demanded.
#[cfg(unix)]
#[test]
fn a_real_driver_names_its_assembler_or_defers_to_the_path() {
    let Ok(output) = std::process::Command::new("cc")
        .arg("-print-prog-name=as")
        .output()
    else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let printed = String::from_utf8_lossy(&output.stdout).into_owned();
    match named_assembler(&printed) {
        // The driver knows where its assembler is, and the identity records
        // that path rather than whatever `PATH` happens to resolve.
        Some(assembler) => assert_eq!(assembler, PathBuf::from(printed.trim())),
        // It does not, and searching `PATH` is what the driver would do too.
        None => assert!(
            !printed.trim().contains('/'),
            "an unresolved answer should be a bare name, got {printed:?}"
        ),
    }
}

/// A qualification run reports a count; a count with no reason attached is not
/// something anybody can act on. The C adapter said only that something
/// diverged, which is how 150 identical-looking divergences in one run stayed
/// undiagnosed -- they were every object of one crate whose generated headers
/// live under `OUT_DIR`, and the message could not say so.
#[test]
fn a_divergence_says_which_of_the_things_it_compares_differed() {
    let directory = tempfile::tempdir().unwrap();
    let object = directory.path().join("hello.o");
    std::fs::write(&object, b"compiled").unwrap();

    let cached = |stdout: &[u8], stderr: &[u8], digest: CacheDigest| CachedCompilation {
        action: CacheDigest::blake3(b"action"),
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
        outputs: vec![CachedOutput {
            path: object.clone(),
            digest,
            executable: false,
            mode: file_mode(&std::fs::metadata(&object).unwrap()),
        }],
        restore: RestoreStats::default(),
    };
    let compiled = |stdout: &[u8], stderr: &[u8]| Output {
        status: success_status(),
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
    };
    let matching = CacheDigest::blake3(b"compiled");
    assert!(publication_outputs_match(
        &cached(b"", b"old", matching.clone()),
        &compiled(b"", b"new")
    ));
    assert!(!publication_outputs_match(
        &cached(b"old", b"", matching.clone()),
        &compiled(b"new", b"")
    ));
    assert!(!publication_outputs_match(
        &cached(b"", b"", CacheDigest::blake3(b"different object")),
        &compiled(b"", b"")
    ));

    assert_eq!(
        verification_divergence(&cached(b"", b"", matching.clone()), &compiled(b"", b"")),
        None,
        "a compilation that reproduced itself is not a divergence"
    );
    assert_eq!(
        verification_divergence(&cached(b"out", b"", matching.clone()), &compiled(b"", b"")),
        Some("standard output differs at byte 0 (line 1): cached=\"out\", compiled=\"\"".into())
    );
    assert_eq!(
        verification_divergence(&cached(b"", b"warn", matching), &compiled(b"", b"")),
        Some("standard error differs at byte 0 (line 1): cached=\"warn\", compiled=\"\"".into())
    );

    // The one that matters: the object itself. This is what every divergence
    // in a real qualification run turned out to be.
    let divergence = verification_divergence(
        &cached(b"", b"", CacheDigest::blake3(b"compiled elsewhere")),
        &compiled(b"", b""),
    )
    .expect("differing contents diverge");
    assert!(
        divergence.ends_with("has different contents"),
        "unexpected reason: {divergence}"
    );
    assert!(
        divergence.contains("hello.o"),
        "the reason names the file: {divergence}"
    );
}

#[cfg(unix)]
fn success_status() -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt as _;
    std::process::ExitStatus::from_raw(0)
}

#[cfg(windows)]
fn success_status() -> std::process::ExitStatus {
    use std::os::windows::process::ExitStatusExt as _;
    std::process::ExitStatus::from_raw(0)
}

/// The flags are the half that makes the compiler record a placeholder; the
/// output check is the half that refuses when something recorded the path
/// anyway. Either alone is wrong -- one silently, one unsoundly.
#[test]
fn a_portable_compilation_remaps_its_paths_and_refuses_an_output_that_kept_one() {
    let directory = tempfile::tempdir().unwrap();
    let out_dir = "/checkout/target/debug/build/widget-1234/out";
    let portable = Portable {
        msvc: false,
        arguments: vec![OsString::from(format!(
            "-fdebug-prefix-map={out_dir}=${{target}}/debug/build/widget-1234/out"
        ))],
        values: vec![out_dir.to_string()],
    };

    // The flag is appended, so it lands in the key like any other argument.
    let arguments = vec![OsString::from("-c"), OsString::from("src/hello.c")];
    let applied = portable.applied_to(&arguments);
    assert_eq!(applied.len(), 3);
    assert!(
        applied[2]
            .to_string_lossy()
            .starts_with("-fdebug-prefix-map="),
        "the remap is appended: {applied:?}"
    );

    let clean = directory.path().join("clean.o");
    std::fs::write(&clean, b"nothing here names a checkout").unwrap();
    assert!(portable.retained(&clean, &[]).is_clean());

    // A path the source kept as a string survives the remap, and an object
    // carrying one must not be published under a key that normalized it.
    let dirty = directory.path().join("dirty.o");
    std::fs::write(&dirty, format!("built in {out_dir} and says so").as_bytes()).unwrap();
    assert!(!portable.retained(&dirty, &[]).is_clean());

    // An unreadable output is not evidence of cleanliness.
    assert!(
        !portable
            .retained(&directory.path().join("absent.o"), &[])
            .is_clean()
    );

    // With nothing remapped there is nothing to promise, and every output
    // passes -- which is what a build with OUT_DIR sharing off looks like.
    let inert = Portable {
        msvc: false,
        arguments: Vec::new(),
        values: Vec::new(),
    };
    assert!(inert.retained(&dirty, &[]).is_clean());
    assert!(matches!(inert.applied_to(&arguments), Cow::Borrowed(_)));
}

/// `cl.exe` ignores `/pathmap` unless it is also deterministic, so the two
/// travel together and an inert compilation gets neither.
#[test]
fn a_remapped_msvc_compilation_is_also_deterministic() {
    let portable = Portable {
        msvc: true,
        arguments: vec![OsString::from("/pathmap:C:\\w\\target\\out=${target}\\out")],
        values: vec!["C:\\w\\target\\out".to_string()],
    };
    let arguments = vec![OsString::from("/c"), OsString::from("a.c")];
    let applied = portable.applied_to(&arguments);
    assert_eq!(
        &applied[3..],
        [
            OsString::from("/experimental:deterministic"),
            OsString::from("/wd5048")
        ]
    );
    let inert = Portable {
        msvc: true,
        arguments: Vec::new(),
        values: Vec::new(),
    };
    assert!(matches!(inert.applied_to(&arguments), Cow::Borrowed(_)));
}

/// A caller that chose how C5048 is treated keeps that choice, so a compile
/// that expands a timestamp macro still fails when the caller said it should.
#[test]
fn a_caller_policy_for_the_timestamp_warning_is_kept() {
    let portable = Portable {
        msvc: true,
        arguments: vec![OsString::from("/pathmap:C:\\w\\out=${target}")],
        values: Vec::new(),
    };
    for policy in ["/we5048", "/w15048", "/wd5048", "/wo5048", "-WE5048"] {
        let arguments = vec![
            OsString::from("/experimental:deterministic"),
            OsString::from(policy),
            OsString::from("/c"),
        ];
        let applied = portable.applied_to(&arguments);
        assert_eq!(applied.len(), 4, "{policy}: {applied:?}");
    }
    let arguments = vec![OsString::from("/c")];
    assert_eq!(portable.applied_to(&arguments).len(), 4);
}

/// Cargo can hand a build script an OUT_DIR that mixes both separators, which
/// a `/pathmap` source side must not.
#[cfg(windows)]
#[test]
fn the_msvc_out_dir_map_is_spelled_with_backslashes_only() {
    let directory = tempfile::tempdir().unwrap();
    let mappings = [PathMapping::new(directory.path(), "workspace")];
    let mixed = format!("{}/out", directory.path().to_str().unwrap());
    let portable = Portable::from_values(&mappings, CcCompilerFamily::Msvc, [mixed.clone()]);
    let flag = portable.arguments[0].to_string_lossy().into_owned();
    let source = flag
        .strip_prefix("/pathmap:")
        .and_then(|rest| rest.split_once('=').map(|(from, _)| from))
        .unwrap();
    assert!(!source.contains('/'), "{flag}");
    assert!(portable.values.contains(&mixed), "{:?}", portable.values);
}

fn map_flags(portable: &Portable) -> Vec<String> {
    portable
        .arguments
        .iter()
        .map(|flag| flag.to_string_lossy().into_owned())
        .collect()
}

/// `cl.exe` applies the first matching `/pathmap`, so the root goes last.
#[cfg(windows)]
#[test]
fn msvc_maps_the_shared_workspace_root_after_out_dir() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap().to_owned();
    let out = directory.path().join("out").to_str().unwrap().to_owned();
    let mappings = [PathMapping::new(directory.path(), "workspace")];
    let values = ordered_with_workspace_root(
        CcCompilerFamily::Msvc,
        vec![root.clone()],
        vec![out.clone()],
    );
    assert_eq!(values, [out.clone(), root.clone()]);
    let portable = Portable::from_values(&mappings, CcCompilerFamily::Msvc, values);
    let flags = map_flags(&portable);
    assert_eq!(flags.len(), 2, "{flags:?}");
    assert!(
        flags[0].starts_with(&format!("/pathmap:{out}=")),
        "{flags:?}"
    );
    assert!(
        flags[1].starts_with(&format!("/pathmap:{root}=")),
        "{flags:?}"
    );
}

/// GCC and Clang apply the last matching map, so the root goes first.
#[test]
fn gcc_and_clang_map_the_shared_workspace_root_before_more_specific_directories() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap().to_owned();
    let out = directory.path().join("out").to_str().unwrap().to_owned();
    let mappings = [PathMapping::new(directory.path(), "workspace")];
    for family in [CcCompilerFamily::Gcc, CcCompilerFamily::Clang] {
        let values = ordered_with_workspace_root(family, vec![root.clone()], vec![out.clone()]);
        assert_eq!(values, [root.clone(), out.clone()]);
        let flags = map_flags(&Portable::from_values(&mappings, family, values));
        assert_eq!(flags.len(), 2, "{flags:?}");
        let root_flag = format!("-fdebug-prefix-map={root}=");
        let out_flag = format!("-fdebug-prefix-map={out}=");
        assert!(flags[0].starts_with(&root_flag), "{flags:?}");
        assert!(flags[1].starts_with(&out_flag), "{flags:?}");
    }
}

/// With the root mapped, an object names `${workspace}/target/...`, never the
/// literal target root, and it is still the target's object.
#[test]
fn an_object_under_a_nested_target_stays_bound_to_it_when_the_root_is_mapped() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap().to_owned();
    let target = directory.path().join("target");
    std::fs::create_dir(&target).unwrap();
    let mappings = [
        PathMapping::new(directory.path(), "workspace"),
        PathMapping::new(&target, "target"),
    ];
    let portable = Portable::from_values(&mappings, CcCompilerFamily::Gcc, [root]);
    let object = directory.path().join("generated.o");
    std::fs::write(&object, b"\0${workspace}/target/gen/generated.c\0").unwrap();
    assert_eq!(
        portable.retained(&object, &mappings),
        Retained::Roots(BTreeSet::from(["target".to_owned()]))
    );
    std::fs::write(&object, b"\0${workspace}/src/lib.c\0").unwrap();
    assert_eq!(
        portable.retained(&object, &mappings),
        Retained::Roots(BTreeSet::new())
    );
}

/// A prefix map is textual: `/repo` also rewrites `/repo-target`, which is
/// still the target's object.
#[test]
fn a_sibling_target_sharing_the_root_text_stays_bound_when_the_root_is_mapped() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let target = directory.path().join("repo-target");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    let mappings = [
        PathMapping::new(&root, "workspace"),
        PathMapping::new(&target, "target"),
    ];
    let portable = Portable::from_values(
        &mappings,
        CcCompilerFamily::Gcc,
        [root.to_str().unwrap().to_owned()],
    );
    let object = directory.path().join("generated.o");
    std::fs::write(&object, b"\0${workspace}-target/gen.c\0").unwrap();
    assert_eq!(
        portable.retained(&object, &mappings),
        Retained::Roots(BTreeSet::from(["target".to_owned()]))
    );
}

/// On Unix a backslash is an ordinary character of a directory name.
#[cfg(unix)]
#[test]
fn a_target_with_a_backslash_in_its_name_stays_bound_when_the_root_is_mapped() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let target = root.join("tar\\get");
    std::fs::create_dir_all(&target).unwrap();
    let mappings = [
        PathMapping::new(&root, "workspace"),
        PathMapping::new(&target, "target"),
    ];
    let portable = Portable::from_values(
        &mappings,
        CcCompilerFamily::Gcc,
        [root.to_str().unwrap().to_owned()],
    );
    let object = directory.path().join("generated.o");
    std::fs::write(&object, b"\0${workspace}/tar\\get/gen.c\0").unwrap();
    assert_eq!(
        portable.retained(&object, &mappings),
        Retained::Roots(BTreeSet::from(["target".to_owned()]))
    );
}

/// The root the compiler was given can be a link to the directory the
/// mappings name, as `/var` is to `/private/var`; the binding still holds.
#[cfg(unix)]
#[test]
fn a_nested_target_stays_bound_when_the_root_is_given_through_a_link() {
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().join("real");
    let target = real.join("target");
    std::fs::create_dir_all(&target).unwrap();
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mappings = [
        PathMapping::new(&real, "workspace"),
        PathMapping::new(&target, "target"),
    ];
    let portable = Portable::from_values(
        &mappings,
        CcCompilerFamily::Gcc,
        [link.to_str().unwrap().to_owned()],
    );
    let object = directory.path().join("generated.o");
    std::fs::write(&object, b"\0${workspace}/target/gen/generated.c\0").unwrap();
    assert_eq!(
        portable.retained(&object, &mappings),
        Retained::Roots(BTreeSet::from(["target".to_owned()]))
    );
}

/// Without `share_workspace_root` there is no root to add.
#[test]
fn no_workspace_root_leaves_the_order_alone() {
    let values = vec!["/a".to_owned(), "/b".to_owned()];
    {
        let family = CcCompilerFamily::Gcc;
        assert_eq!(
            ordered_with_workspace_root(family, Vec::new(), values.clone()),
            values
        );
    }
}

/// PWD and OUT_DIR can repeat the working directory without changing the key.
#[test]
fn duplicate_portable_paths_do_not_change_compiler_arguments() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap().to_owned();
    let child = directory.path().join("out").to_str().unwrap().to_owned();
    let mappings = [PathMapping::new(directory.path(), "workspace")];
    for family in [
        CcCompilerFamily::Gcc,
        CcCompilerFamily::Clang,
        #[cfg(windows)]
        CcCompilerFamily::Msvc,
    ] {
        let unique = Portable::from_values(&mappings, family, [root.clone(), child.clone()]);
        let repeated = Portable::from_values(
            &mappings,
            family,
            [root.clone(), root.clone(), child.clone(), child.clone()],
        );
        assert_eq!(unique.arguments.len(), 2);
        assert_eq!(repeated.arguments, unique.arguments);
        assert_eq!(repeated.values, unique.values);
    }
}

#[test]
fn a_failed_before_snapshot_cannot_be_replaced_by_a_successful_later_walk() {
    let root = tempfile::tempdir().unwrap();
    let include = root.path().join("include");
    // A file where an include directory should be makes the first walk fail.
    std::fs::write(&include, b"not a directory").unwrap();
    let searchable = BTreeSet::from([include.clone()]);
    let before = manifest_snapshot(&searchable);
    assert!(before.is_err());
    std::fs::remove_file(&include).unwrap();
    std::fs::create_dir(&include).unwrap();
    assert!(manifest_snapshot(&searchable).is_ok());
    assert!(verify_search_path_unchanged(&searchable, before).is_err());
}

#[test]
fn successful_before_snapshots_still_detect_new_headers() {
    let root = tempfile::tempdir().unwrap();
    let searchable = BTreeSet::from([root.path().to_path_buf()]);
    let before = manifest_snapshot(&searchable);
    verify_search_path_unchanged(&searchable, before).unwrap();
    let before = manifest_snapshot(&searchable);
    std::fs::write(root.path().join("new.h"), b"header").unwrap();
    let error = verify_search_path_unchanged(&searchable, before).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<CcBypassReason>(),
        Some(CcBypassReason::SearchPathModifiedDuringCompilation(_))
    ));
}

/// Extended wire payloads must never replace a legacy prediction or flight.
#[test]
fn path_prediction_identity_is_separate_from_legacy() {
    let legacy = CacheDigest::blake3(b"invocation");
    let current = prediction_invocation(&legacy);
    assert_ne!(legacy, current);
    assert_eq!(current, prediction_invocation(&legacy));
    assert_ne!(ADAPTER, PREDICTION_ADAPTER);
}

/// Generated sources can retain a target root without any injected prefix map.
#[test]
fn output_scan_covers_roots_without_debug_remaps() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("target");
    std::fs::create_dir(&target).unwrap();
    let object = directory.path().join("object.o");
    std::fs::write(&object, target.join("generated.c").to_str().unwrap()).unwrap();
    let portable = Portable {
        msvc: false,
        arguments: Vec::new(),
        values: Vec::new(),
    };
    assert!(portable.retained(&object, &[]).is_clean());
    assert!(
        !portable
            .retained(&object, &[PathMapping::new(&target, "target")])
            .is_clean()
    );
}

/// The scan says which roots an output names, which decides who can reuse it.
#[test]
fn output_scan_reports_the_roots_an_object_names() {
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    let cargo_home = root.join("cargo-home");
    let workspace = root.join("checkout");
    let target = workspace.join("target");
    std::fs::create_dir_all(&cargo_home).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    let mappings = [
        PathMapping::new(&target, "target"),
        PathMapping::new(&workspace, "workspace"),
        PathMapping::new(&cargo_home, "cargo_home"),
    ];
    let portable = Portable {
        msvc: false,
        arguments: Vec::new(),
        values: Vec::new(),
    };
    let object = root.join("object.o");
    let roots =
        |names: &[&str]| Retained::Roots(names.iter().map(|name| (*name).to_owned()).collect());

    // `__FILE__` of a registry source: nothing of the checkout is named.
    let source = cargo_home.join("registry/src/index/aws-lc-sys-0.47.0/crypto/bcm.c");
    std::fs::write(&object, source.to_str().unwrap()).unwrap();
    let retained = portable.retained(&object, &mappings);
    assert_eq!(retained, roots(&["cargo_home"]));
    assert!(!retained.is_clean());
    assert!(!retained.names_the_checkout());
    assert_eq!(retained.bound_roots(), Some(vec!["cargo_home".to_owned()]));

    // A target directory inside the checkout names both.
    std::fs::write(&object, target.join("out/generated.c").to_str().unwrap()).unwrap();
    let retained = portable.retained(&object, &mappings);
    assert_eq!(retained, roots(&["target", "workspace"]));
    assert!(retained.names_the_checkout());

    std::fs::write(&object, b"no retained path").unwrap();
    let retained = portable.retained(&object, &mappings);
    assert_eq!(retained, roots(&[]));
    assert!(retained.is_clean());
    assert_eq!(retained.bound_roots(), None);

    // An output that was not read, or a path under no root, binds everything.
    let absent = portable.retained(&root.join("absent.o"), &mappings);
    assert_eq!(absent, Retained::Unknown);
    assert!(!absent.is_clean());
    assert!(absent.names_the_checkout());
    assert_eq!(absent.bound_roots(), None);
    let elsewhere = root.join("elsewhere");
    std::fs::write(&object, elsewhere.join("a.c").to_str().unwrap()).unwrap();
    let unmapped = Portable {
        msvc: false,
        arguments: Vec::new(),
        values: vec![elsewhere.to_str().unwrap().to_owned()],
    };
    assert_eq!(unmapped.retained(&object, &mappings), Retained::Unknown);
}

/// Two roots can be one directory, when one is a link to the other. An output
/// that names it is tied to both, whichever is listed first.
#[cfg(unix)]
#[test]
fn output_scan_reports_every_root_that_shares_a_spelling() {
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    let workspace = root.join("checkout");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let package = root.join("link");
    std::os::unix::fs::symlink(&workspace, &package).unwrap();
    let object = root.join("object.o");
    std::fs::write(&object, workspace.join("src/a.c").to_str().unwrap()).unwrap();
    let portable = Portable {
        msvc: false,
        arguments: Vec::new(),
        values: Vec::new(),
    };
    let both = Retained::Roots(BTreeSet::from([
        "package".to_owned(),
        "workspace".to_owned(),
    ]));
    for mappings in [
        [
            PathMapping::new(&workspace, "workspace"),
            PathMapping::new(&package, "package"),
        ],
        [
            PathMapping::new(&package, "package"),
            PathMapping::new(&workspace, "workspace"),
        ],
    ] {
        assert_eq!(portable.retained(&object, &mappings), both);
    }
}

/// A directory the compiler was given through a link is named by that
/// spelling, and belongs to the root the link resolves under.
#[cfg(unix)]
#[test]
fn output_scan_ties_an_aliased_directory_to_its_root() {
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    let workspace = root.join("checkout");
    std::fs::create_dir_all(workspace.join("out")).unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(workspace.join("out"), &alias).unwrap();
    let object = root.join("object.o");
    std::fs::write(&object, alias.join("generated.c").to_str().unwrap()).unwrap();
    let portable = Portable {
        msvc: false,
        arguments: Vec::new(),
        values: vec![alias.to_str().unwrap().to_owned()],
    };
    assert_eq!(
        portable.retained(&object, &[PathMapping::new(&workspace, "workspace")]),
        Retained::Roots(BTreeSet::from(["workspace".to_owned()]))
    );
}

/// Outside a build, a record lives in the shard of its own identity. Looking
/// for the earlier one in this release's shard would miss it.
#[test]
fn an_earlier_prediction_is_looked_up_in_the_task_it_was_filed_under() {
    // An invocation whose two identities fall in different shards, as nearly
    // all do.
    let (invocation, earlier) = (0u32..)
        .map(|seed| {
            let unversioned = CacheDigest::blake3(&seed.to_le_bytes());
            (
                prediction_invocation(&unversioned),
                versioned_invocation(EARLIER_PREDICTION_ADAPTER, &unversioned),
            )
        })
        .find(|(invocation, earlier)| invocation.hash[..2] != earlier.hash[..2])
        .unwrap();

    let [current, previous] = prediction_lookups(None, &invocation, &earlier);
    assert_eq!(
        current,
        (
            standalone_prediction_task(&invocation),
            invocation.clone(),
            PREDICTION_ADAPTER
        )
    );
    assert_eq!(
        previous,
        (
            standalone_prediction_task(&earlier),
            earlier.clone(),
            EARLIER_PREDICTION_ADAPTER
        )
    );
    assert_ne!(current.0, previous.0);
    // What the earlier release itself computed for this compile.
    assert_eq!(previous.0, task_in(None, &earlier));

    // Inside a build every record is in the build's task.
    let [current, previous] = prediction_lookups(Some("build".into()), &invocation, &earlier);
    assert_eq!(
        (current.0.as_str(), previous.0.as_str()),
        ("build", "build")
    );
    assert_eq!((current.1, previous.1), (invocation, earlier));
}

/// The earlier record must not cost this release's own: a task that cannot be
/// loaded fails the whole exchange, and the lookup then asks for its own alone.
#[test]
fn a_failed_exchange_for_both_records_still_finds_this_releases() {
    let invocation = CacheDigest::blake3(b"current");
    let earlier = CacheDigest::blake3(b"earlier");
    let recorded = |adapter: &str, source_name: &str| AgentResponse::ActionPrediction {
        prediction: Some(ActionPrediction {
            invocation: invocation.clone(),
            action: CacheDigest::blake3(b"action"),
            adapter: adapter.into(),
            payload: serde_json::to_string(&CcInputPrediction {
                path_specific: false,
                bound_roots: None,
                version: mbx_cache_cc::PREDICTION_VERSION,
                inputs: Vec::new(),
                environment: Vec::new(),
                compiler_duration_ns: 0,
                source_name: source_name.into(),
                search_order_dependent: None,
                search_order_scanned: None,
                search_order_operands: None,
                assembler_scanned: None,
            })
            .unwrap(),
        }),
    };
    let absent = || AgentResponse::ActionPrediction { prediction: None };
    let asked = std::cell::RefCell::new(Vec::new());

    // Asking for both fails; this release's record is then asked for alone.
    let found = find_prediction_with(
        |requests| {
            asked.borrow_mut().push(requests.len());
            if requests.len() == 2 {
                jdx_err::bail!("the earlier task could not be loaded");
            }
            Ok(vec![recorded(PREDICTION_ADAPTER, "current.c")])
        },
        None,
        &invocation,
        &earlier,
    )
    .unwrap();
    let found = found.unwrap();
    assert_eq!(found.source_name, "current.c");
    assert_eq!(*asked.borrow(), [2, 1]);

    // With nothing of its own, the record an earlier release wrote is used.
    let found = find_prediction_with(
        |_| {
            Ok(vec![
                absent(),
                recorded(EARLIER_PREDICTION_ADAPTER, "earlier.c"),
            ])
        },
        None,
        &invocation,
        &earlier,
    )
    .unwrap();
    let found = found.unwrap();
    assert_eq!(found.source_name, "earlier.c");

    // A record another adapter wrote is not this compile's.
    let found = find_prediction_with(
        |_| Ok(vec![recorded("rustc", "other.c"), absent()]),
        None,
        &invocation,
        &earlier,
    )
    .unwrap();
    assert!(found.is_none());

    // An exchange that keeps failing is still an error, as it was.
    assert!(
        find_prediction_with(|_| jdx_err::bail!("no agent"), None, &invocation, &earlier).is_err()
    );
}

/// A record an earlier release wrote is read from where that release filed it.
#[test]
fn earlier_predictions_are_filed_apart_from_this_release() {
    let invocation = CacheDigest::blake3(b"invocation");
    let earlier = versioned_invocation(EARLIER_PREDICTION_ADAPTER, &invocation);
    assert_ne!(prediction_invocation(&invocation), earlier);
    assert_eq!(
        earlier,
        CacheDigest::blake3(format!("cc-path-binding-v4\0{}", invocation.hash).as_bytes())
    );
}

/// Canonical Windows roots must match the non-verbatim strings compilers emit.
#[test]
fn output_scan_matches_plain_windows_drive_and_unc_paths() {
    let directory = tempfile::tempdir().unwrap();
    let object = directory.path().join("object.o");
    for (root, ordinary) in [
        (r"\\?\C:\resolved\source", r"C:\resolved\source"),
        (r"\\?\UNC\server\share\source", r"\\server\share\source"),
    ] {
        let portable = Portable {
            msvc: false,
            arguments: Vec::new(),
            values: vec![root.into()],
        };
        for spelling in [ordinary.to_owned(), ordinary.replace('\\', "/")] {
            std::fs::write(&object, format!("{spelling}/generated.c")).unwrap();
            assert!(
                !portable.retained(&object, &[]).is_clean(),
                "{root}: {spelling}"
            );
        }
        std::fs::write(&object, b"no retained path").unwrap();
        assert!(portable.retained(&object, &[]).is_clean());
    }
}

/// Non-working-directory mappings can use macOS aliases omitted by canonicalization.
#[cfg(target_os = "macos")]
#[test]
fn output_scan_matches_logical_macos_mapping_roots() {
    for parent in ["/private/tmp", "/private/var/tmp"] {
        let directory = tempfile::tempdir_in(parent).unwrap();
        let physical = std::fs::canonicalize(directory.path()).unwrap();
        let logical = Path::new("/").join(physical.strip_prefix("/private").unwrap());
        assert_eq!(std::fs::canonicalize(&logical).unwrap(), physical);
        let object = directory.path().join("object.o");
        std::fs::write(&object, logical.join("generated.c").to_str().unwrap()).unwrap();
        let portable = Portable {
            msvc: false,
            arguments: Vec::new(),
            values: Vec::new(),
        };
        assert!(
            !portable
                .retained(&object, &[PathMapping::new(&physical, "target")])
                .is_clean()
        );
    }
}

/// Runs the real `cl.exe` probe, so a change to its command line or output that
/// the parser rejects fails here instead of silently disabling caching.
#[cfg(windows)]
#[test]
fn probe_msvc_accepts_the_real_compiler() {
    let Ok(executable) = which::which("cl") else {
        eprintln!("skipping: cl.exe is not on PATH");
        return;
    };
    let probe = run_msvc_probe(&executable).unwrap();
    assert_eq!(
        mbx_cache_cc::CcCompilerFamily::classify(&probe).unwrap(),
        mbx_cache_cc::CcCompilerFamily::Msvc
    );
}

/// Nothing is read from the first directory, so only its file names can show a
/// header that `cl.exe` would now find there.
#[test]
fn a_new_header_in_an_include_variable_folder_changes_the_msvc_names() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    std::fs::write(second.join("config.h"), "#define VALUE 2").unwrap();
    let environment = BTreeMap::from([(
        "INCLUDE".to_owned(),
        Some(format!("{};{}", first.display(), second.display())),
    )]);
    let names = || msvc_include_names(&environment, directory.path()).unwrap();

    let before = names();
    assert!(before.is_some());
    assert_eq!(before, names());
    std::fs::write(first.join("config.h"), "#define VALUE 1").unwrap();
    assert_ne!(before, names());

    assert_eq!(
        msvc_include_names(&BTreeMap::new(), directory.path()).unwrap(),
        None
    );
}

/// A wide `__FILE__` is UTF-16 on Windows and UTF-32 elsewhere.
#[test]
fn a_wide_path_in_an_object_is_retained() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = std::fs::canonicalize(directory.path()).unwrap();
    let object = workspace.join("object.o");
    let portable = Portable {
        msvc: false,
        arguments: Vec::new(),
        values: Vec::new(),
    };
    let mappings = [PathMapping::new(&workspace, "workspace")];
    let path = workspace.join("main.c");
    let path = path.to_str().unwrap();
    let utf16 = path
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    let utf32 = path
        .chars()
        .flat_map(|character| u32::from(character).to_le_bytes())
        .collect::<Vec<_>>();
    for contents in [utf16, utf32] {
        std::fs::write(&object, contents).unwrap();
        assert_eq!(
            portable.retained(&object, &mappings),
            Retained::Roots(BTreeSet::from(["workspace".to_owned()]))
        );
    }

    // LTO data is packed, so no search shows that it names no path.
    std::fs::write(&object, b"BC\xc0\xde").unwrap();
    assert_eq!(portable.retained(&object, &mappings), Retained::Unknown);
}

#[test]
fn editing_a_clang_configuration_file_changes_its_digest() {
    let directory = tempfile::tempdir().unwrap();
    let main = directory.path().join("clang.cfg");
    let common = directory.path().join("common.cfg");
    std::fs::write(&main, "# see @missing.cfg\n-DVALUE=1 @\"common.cfg\"\n").unwrap();
    // A cycle ends.
    std::fs::write(&common, "-O1\n@<CFGDIR>/clang.cfg\n").unwrap();
    let digest = || read_configuration(vec![main.clone()]).map(|read| read.digest);

    let before = digest().unwrap();
    assert_eq!(before, digest().unwrap());
    std::fs::write(&common, "-O2\n@<CFGDIR>/clang.cfg\n").unwrap();
    let included = digest().unwrap();
    assert_ne!(before, included);
    std::fs::write(&main, "-DVALUE=2 @common.cfg\n").unwrap();
    assert_ne!(included, digest().unwrap());

    std::fs::write(&common, "-march=native\n").unwrap();
    assert!(digest().is_err());
    std::fs::remove_file(&common).unwrap();
    assert!(digest().is_err());
}

/// A relative directory resolves inside each checkout, and names the same
/// files there.
#[test]
fn a_relative_include_variable_folder_has_the_same_msvc_names_in_every_checkout() {
    let environment = BTreeMap::from([("INCLUDE".to_owned(), Some("one;two".to_owned()))]);
    let names = |first: &str, second: &str| {
        let checkout = tempfile::tempdir().unwrap();
        for (directory, header) in [("one", first), ("two", second)] {
            std::fs::create_dir_all(checkout.path().join(directory)).unwrap();
            std::fs::write(checkout.path().join(directory).join(header), "").unwrap();
        }
        msvc_include_names(&environment, checkout.path()).unwrap()
    };
    assert_eq!(names("a.h", "b.h"), names("a.h", "b.h"));
    assert_ne!(names("a.h", "b.h"), names("b.h", "a.h"));
}

/// The object names a checkout nothing here knows of.
#[test]
fn an_earlier_object_that_may_name_another_checkout_is_not_used() {
    let directory = tempfile::tempdir().unwrap();
    let object = directory.path().join("object.o");
    let wide = "/another/checkout/main.c\0"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    for (contents, usable) in [
        (b"machine code".to_vec(), true),
        (wide, false),
        (b"BC\xc0\xde".to_vec(), false),
    ] {
        std::fs::write(&object, contents).unwrap();
        assert_eq!(earlier_object_is_usable(&object), usable);
    }
    assert!(!earlier_object_is_usable(
        &directory.path().join("missing.o")
    ));
}

#[test]
fn adding_a_clang_configuration_file_changes_the_directory_state() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("etc");
    let directories = [directory.path().to_path_buf(), missing.clone()];
    let past = SystemTime::now() - std::time::Duration::from_secs(60);
    std::fs::File::open(directory.path())
        .and_then(|directory| directory.set_modified(past))
        .ok();
    let state = || configuration_directories_state(&directories);
    let before = state();
    assert_eq!(before, state());
    std::fs::create_dir(&missing).unwrap();
    assert_ne!(before, state());
}

#[test]
fn directories_clang_reports_are_searched_for_configuration_files() {
    let directories = reported_configuration_directories(
        "clang version 21.1.8\nConfiguration file: /sys tem/a.cfg\n\
         System configuration file directory: /sys tem\n\
         User configuration file directory: /user\n",
    );
    assert!(directories.eq(["/sys tem", "/user"].map(PathBuf::from)));
}

#[test]
fn a_wrapper_script_is_told_from_a_compiler() {
    let directory = tempfile::tempdir().unwrap();
    let driver = directory.path().join("clang");
    for (contents, script) in [("#!/bin/sh\n", true), ("\x7fELF", false), ("#", false)] {
        std::fs::write(&driver, contents).unwrap();
        assert_eq!(is_script(&driver), script, "{contents:?}");
    }
    assert!(!is_script(&directory.path().join("missing")));
}

/// Such as a wrapper that makes a new directory for every call.
#[cfg(unix)]
#[test]
fn a_clang_that_always_names_another_configuration_directory_is_not_identified() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let driver = directory.path().join("clang");
    std::fs::write(
        &driver,
        "#!/bin/sh\necho \"User configuration file directory: /new/$$\" >&2\n",
    )
    .unwrap();
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = clang_configuration(&driver, &[], "").unwrap_err();
    assert!(error.to_string().contains("keeps changing"), "{error}");
}

/// A shared cache may hold another object than the one a record is about.
#[test]
fn a_shared_result_without_the_wide_text_mark_is_searched() {
    let mut prediction = CcInputPrediction {
        path_specific: false,
        bound_roots: None,
        version: mbx_cache_cc::PREDICTION_VERSION,
        inputs: Vec::new(),
        environment: Vec::new(),
        compiler_duration_ns: 0,
        source_name: String::new(),
        search_order_dependent: None,
        search_order_scanned: None,
        search_order_operands: None,
        assembler_scanned: None,
    };
    assert!(needs_path_search(&prediction));
    prediction.path_specific = true;
    assert!(!needs_path_search(&prediction));

    // One this release marked was searched, whatever it is tied to.
    prediction.bound_roots = Some(vec!["workspace".into()]);
    assert!(needs_path_search(&prediction));
    prediction.environment = vec![WIDE_TEXT_KEY.into()];
    assert!(!needs_path_search(&prediction));
}

#[test]
fn clang_configuration_options_are_split_as_clang_splits_them() {
    let options = |contents: &str| configuration_options(contents);
    assert_eq!(
        options("  # -DA @b\n-DA=1 -O2 # -DB\r\n\t@\"my dir/x.cfg\"\n"),
        ["-DA=1", "-O2", "#", "-DB", "@my dir/x.cfg"]
    );
    assert_eq!(
        options("-march=na\"tive\" 'a\\'b' c\\ d \"\""),
        ["-march=native", "a'b", "c d", ""]
    );
    assert_eq!(options("-DA=\\\n1 -DB\n"), ["-DA=1", "-DB"]);
    assert_eq!(options("'open\n-DA"), ["open", "-DA"]);
}

#[test]
fn a_quoted_native_cpu_in_a_clang_configuration_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let main = directory.path().join("clang.cfg");
    std::fs::write(&main, "-march=na\"tive\"\n").unwrap();
    assert!(read_configuration(vec![main.clone()]).is_err());

    for option in ["-mcpu=native", "-mtune=native", "-O2 '-march=native'"] {
        std::fs::write(&main, option).unwrap();
        assert!(read_configuration(vec![main.clone()]).is_err(), "{option}");
    }

    // Here the same text is only the value of a macro.
    for value in ["target_cpu=native", "-march=native", "'-O2 -march=native'"] {
        for define in ["-D", "-D "] {
            std::fs::write(&main, format!("{define}VALUE={value}\n")).unwrap();
            assert!(read_configuration(vec![main.clone()]).is_ok(), "{value}");
        }
    }

    // A changed plugin would not change the text of the file.
    std::fs::write(&main, "-O2 -fplugin=/opt/p.so\n").unwrap();
    assert!(read_configuration(vec![main.clone()]).is_err());

    // An included file can hold the value of the option before it.
    let value = directory.path().join("value.cfg");
    std::fs::write(&main, "-D @value.cfg -O2\n").unwrap();
    std::fs::write(&value, "BUILT=1").unwrap();
    assert!(read_configuration(vec![main.clone()]).is_ok());
    std::fs::write(&value, "BUILT=__DATE__").unwrap();
    assert!(read_configuration(vec![main.clone()]).is_err());

    // The file with a space in its name is the one read.
    let nested = directory.path().join("my dir");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(&main, "@\"my dir/x.cfg\"\n").unwrap();
    std::fs::write(nested.join("x.cfg"), "-O1").unwrap();
    let before = read_configuration(vec![main.clone()]).unwrap().digest;
    std::fs::write(nested.join("x.cfg"), "-O2").unwrap();
    assert_ne!(before, read_configuration(vec![main]).unwrap().digest);
}

/// Clang searches these as if the command line named them, so a header that
/// appears in one has to change the key.
#[test]
fn directories_a_clang_configuration_file_adds_are_searched() {
    let directory = tempfile::tempdir().unwrap();
    let main = directory.path().join("clang.cfg");
    let nested = directory.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(
        &main,
        "-Iplain -I spaced\n-isystem system -isystemjoined\n-iquote quoted -idirafter after\n\
         --include-directory=long --include-directory apart\n-Xlinker -Ilinker -funknown-option\n\
         @nested/more.cfg -DNAME=-Imacro\n",
    )
    .unwrap();
    std::fs::write(nested.join("more.cfg"), "-I<CFGDIR>/include\n").unwrap();

    let read = read_configuration(vec![main]).unwrap();

    let expected = [
        "plain", "spaced", "system", "joined", "quoted", "after", "long", "apart",
    ]
    .iter()
    .map(PathBuf::from)
    .chain([nested.join("include")])
    .collect::<Vec<_>>();
    assert_eq!(read.include_dirs, expected);
}

#[test]
fn configured_include_directories_that_cannot_be_listed_are_unknown() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("file");
    std::fs::write(&file, "").unwrap();
    let listed = directory.path().join("listed");
    std::fs::create_dir(&listed).unwrap();

    assert!(configuration_include_names(&[]).unwrap().is_none());
    assert!(
        configuration_include_names(std::slice::from_ref(&listed))
            .unwrap()
            .is_some()
    );
    for unknown in [file, PathBuf::from("=/usr/include")] {
        assert!(configuration_include_names(&[listed.clone(), unknown]).is_err());
    }
}

/// A driver whose `-v` prints and exits as given and leaves a file named `ran`,
/// and whose dry run succeeds.
#[cfg(unix)]
fn fake_driver(directory: &Path, verbose: &str, status: i32, dry_run: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(directory.join("verbose"), verbose).unwrap();
    std::fs::write(directory.join("dry-run"), dry_run).unwrap();
    let driver = directory.join("clang");
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in\n*-###*) cat '{0}/dry-run' >&2 ;;\n\
         *) : >'{0}/ran'; cat '{0}/verbose' >&2; exit {status} ;;\nesac\n",
        directory.display()
    );
    std::fs::write(&driver, script).unwrap();
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755)).unwrap();
    driver
}

#[cfg(unix)]
#[test]
fn a_linker_option_in_a_clang_configuration_does_not_hide_the_compiler() {
    let directory = tempfile::tempdir().unwrap();
    let description =
        "clang version 21.1.8\nTarget: x86_64-pc-linux-gnu\nConfiguration file: /etc/clang.cfg\n";
    let probe = |verbose: &str, status, dry_run: &str| {
        let driver = fake_driver(directory.path(), verbose, status, dry_run);
        probe_driver(&driver, &["--target=x86_64-linux-gnu".into()], &driver)
    };

    // The command that would link can name a temporary file. `-v` would run it,
    // whether or not it succeeds, and so write to `a.out`.
    let dry_run = format!("{description} \"/usr/bin/ld\" \"-o\" \"/tmp/lto-1a2b.o\"\n");
    for status in [0, 1] {
        assert_eq!(probe("linked\n", status, &dry_run).unwrap(), description);
        assert!(!directory.path().join("ran").exists());
    }

    // The text is part of every key, so a probe that runs nothing is used as
    // it is.
    let verbose = "clang version 21.1.8\n \"a line\"\nno newline";
    assert_eq!(probe(verbose, 0, description).unwrap(), verbose);
    assert!(directory.path().join("ran").exists());

    // Without a configuration file, the failure has some other cause.
    let error = probe("", 1, "clang version 21.1.8\n").unwrap_err();
    assert!(error.to_string().contains("exit status: 1"), "{error}");
}

#[test]
fn replacing_a_compiler_changes_the_key_its_probe_is_remembered_under() {
    let directory = tempfile::tempdir().unwrap();
    let compiler = directory.path().join("cc");
    std::fs::write(&compiler, "one").unwrap();
    let before = probe_key(&compiler, &compiler);
    assert_eq!(before, probe_key(&compiler, &compiler));
    std::fs::write(&compiler, "another").unwrap();
    assert_ne!(before, probe_key(&compiler, &compiler));

    // One of the same length, renamed into place as an installer does.
    std::fs::write(&compiler, "one").unwrap();
    let before = probe_key(&compiler, &compiler);
    let replacement = directory.path().join("next");
    std::fs::write(&replacement, "two").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&replacement)
        .and_then(|file| file.set_modified(SystemTime::now() + std::time::Duration::from_secs(60)))
        .unwrap();
    std::fs::rename(&replacement, &compiler).unwrap();
    assert_ne!(before, probe_key(&compiler, &compiler));
}

/// Cleanup reads C records by adapter name and payload, both of which this
/// crate chooses. A record it does not recognise stays for as long as the
/// checkout does, so this stores what a compile would write and collects.
#[test]
fn cleanup_drops_c_records_of_packages_no_lockfile_names() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let checkout = directory.path().join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(
        checkout.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"native-sys\"\nversion = \"2.0.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
    )
    .unwrap();

    let cas = mbx_cache_core::LocalCas::new(&store);
    let store_bytes = |bytes: &[u8]| {
        let digest = CacheDigest::blake3(bytes);
        cas.store_bytes(&digest, bytes).unwrap();
        digest
    };
    let record = |adapter: &str, package: &str| {
        let label = format!("{adapter} {package}");
        let output = store_bytes(format!("{label} object").repeat(100).as_bytes());
        let tree = CacheDirectory {
            directories: Vec::new(),
            files: vec![CacheFileNode {
                digest: output.clone(),
                executable: false,
                mode: 0o644,
                name: "shim.o".into(),
            }],
            symlinks: Vec::new(),
            version: 1,
        };
        let action = store_bytes(label.as_bytes());
        mbx_cache_core::LocalActionCache::new(&store)
            .store(&RemoteActionResult {
                version: 1,
                action: action.clone(),
                metadata: None,
                output_root: Some(store_bytes(&serde_json::to_vec(&tree).unwrap())),
            })
            .unwrap();
        let root = format!("${{cargo_registry}}/src/index.crates.io-0000/{package}");
        // Read back and written again, so the payload is in the form a compile
        // records.
        let prediction: CcInputPrediction = serde_json::from_value(serde_json::json!({
            "version": 1,
            "inputs": [
                format!("@include-manifest:{root}/include"),
                format!("{root}/include/shim.h"),
                format!("{root}/src/shim.c"),
            ],
            "environment": [],
            "source_name": "shim.c",
        }))
        .unwrap();
        let payload = serde_json::to_string(&prediction).unwrap();
        let prediction = ActionPrediction {
            invocation: CacheDigest::blake3(format!("{label} invocation").as_bytes()),
            action,
            adapter: adapter.into(),
            payload,
        };
        (output, prediction)
    };
    let (locked, locked_prediction) = record(PREDICTION_ADAPTER, "native-sys-2.0.0");
    let (replaced, replaced_prediction) = record(PREDICTION_ADAPTER, "native-sys-1.0.0");
    let (earlier, earlier_prediction) = record(EARLIER_PREDICTION_ADAPTER, "native-sys-1.0.0");

    let build = "a".repeat(64);
    mbx_cache_store::record_checkout(&store, &build, &checkout, &checkout).unwrap();
    let manifests = store.join("task-manifests/v1");
    std::fs::create_dir_all(&manifests).unwrap();
    let manifest = serde_json::json!({
        "version": 1,
        "task": build,
        "predictions": [locked_prediction, replaced_prediction, earlier_prediction],
    });
    std::fs::write(
        manifests.join(format!("{build}.json")),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();

    // The object still wanted is the least recently used, so it goes first
    // unless cleanup knows that nothing asks for the other two.
    let used = SystemTime::now() - std::time::Duration::from_secs(60 * 60);
    std::fs::File::options()
        .write(true)
        .open(cas.path_for(&locked).unwrap())
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_accessed(used)
                .set_modified(used),
        )
        .unwrap();
    let total = mbx_cache_store::stats(&store).unwrap().total_bytes();
    mbx_cache_store::gc(&store, total - replaced.size - earlier.size).unwrap();

    let kept = |output| cas.find(output).unwrap().is_some();
    assert!(kept(&locked), "the lockfile still names this package");
    assert!(!kept(&replaced), "no lockfile names this package");
    assert!(!kept(&earlier), "nor this one, from an earlier release");
}
