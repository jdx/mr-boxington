use super::*;

/// Bypass kinds are the grouping keys in build statistics, `mbx explain`, and
/// the bypass log. Renaming one silently reclassifies historical output, so the
/// strings are pinned here and the payloads deliberately vary.
#[test]
fn bypass_kinds_are_stable_and_field_independent() {
    let cases: Vec<(CcBypassReason, &str)> = vec![
        (
            CcBypassReason::NonUtf8Argument { index: 3 },
            "non-utf8-argument",
        ),
        (CcBypassReason::ResponseFile("args".into()), "response-file"),
        (
            CcBypassReason::UnknownFlag("-fmagic".into()),
            "unknown-flag",
        ),
        (CcBypassReason::MissingValue("-o".into()), "missing-value"),
        (
            CcBypassReason::SysrootRelativeDirectory("=/include".into()),
            "sysroot-relative-directory",
        ),
        (CcBypassReason::CompilerQuery, "compiler-query"),
        (CcBypassReason::NotACompile, "not-a-compile"),
        (
            CcBypassReason::NonObjectOutput("-E".into()),
            "non-object-output",
        ),
        (CcBypassReason::StandardInput, "standard-input"),
        (CcBypassReason::MissingInput, "missing-input"),
        (CcBypassReason::MultipleInputs, "multiple-inputs"),
        (CcBypassReason::MissingOutput, "missing-output"),
        (
            CcBypassReason::UnsupportedLanguage("a.S".into()),
            "unsupported-language",
        ),
        (
            CcBypassReason::CallerDependencyFlags("-MMD".into()),
            "caller-dependency-flags",
        ),
        (
            CcBypassReason::PrecompiledHeader("-include-pch".into()),
            "precompiled-header",
        ),
        (
            CcBypassReason::CoverageInstrumentation("--coverage".into()),
            "coverage-instrumentation",
        ),
        (
            CcBypassReason::SplitDebugOutput("-gsplit-dwarf".into()),
            "split-debug-output",
        ),
        (
            CcBypassReason::SaveTemps("-save-temps".into()),
            "save-temps",
        ),
        (
            CcBypassReason::ToolPassthrough("-Xclang".into()),
            "tool-passthrough",
        ),
        (CcBypassReason::Plugin("-fplugin=x".into()), "plugin"),
        (
            CcBypassReason::SearchPathModifiedDuringCompilation("/w/inc".into()),
            "search-path-modified-during-compilation",
        ),
        (
            CcBypassReason::LocalCpuTarget("-march=native".into()),
            "local-cpu-target",
        ),
        (
            CcBypassReason::UnsupportedCompilerDriver("cl.exe".into()),
            "unsupported-compiler-driver",
        ),
        (
            CcBypassReason::CompilerIdentityUnavailable("probe failed".into()),
            "compiler-identity-unavailable",
        ),
        (
            CcBypassReason::UnsupportedEnvironment("COMPILER_PATH".into()),
            "unsupported-environment",
        ),
        (
            CcBypassReason::RealCompilerUnpinned,
            "real-compiler-unpinned",
        ),
        (
            CcBypassReason::EmbeddedTimestampMacro("/w/a.c".into()),
            "embedded-timestamp-macro",
        ),
        (
            CcBypassReason::AssemblerInputDirective("/w/a.S".into()),
            "assembler-input-directive",
        ),
        (
            CcBypassReason::MalformedDepfile("no rule".into()),
            "malformed-depfile",
        ),
        (
            CcBypassReason::DepfileRead {
                path: "/w/a.d".into(),
                message: "gone".into(),
            },
            "depfile-read",
        ),
        (CcBypassReason::TooManyInputs, "too-many-inputs"),
        (
            CcBypassReason::UnmappedAbsolutePath("/opt/x".into()),
            "unmapped-absolute-path",
        ),
        (CcBypassReason::NonUtf8Path("/w/a".into()), "non-utf8-path"),
        (
            CcBypassReason::RelativeWorkingDirectory("w".into()),
            "relative-working-directory",
        ),
        (
            CcBypassReason::RelativePathMapping("w".into()),
            "relative-path-mapping",
        ),
        (
            CcBypassReason::InvalidPathPlaceholder("bad name".into()),
            "invalid-path-placeholder",
        ),
        (
            CcBypassReason::MissingRequiredInput("${workspace}/a.c".into()),
            "missing-required-input",
        ),
        (
            CcBypassReason::InvalidInputDigest("/w/a.c".into()),
            "invalid-input-digest",
        ),
        (
            CcBypassReason::ConflictingInput("${workspace}/a.c".into()),
            "conflicting-input",
        ),
        (
            CcBypassReason::InputRead {
                path: "/w/a.c".into(),
                message: "gone".into(),
            },
            "input-read",
        ),
        (
            CcBypassReason::InputChanged("/w/a.c".into()),
            "input-changed",
        ),
        (
            CcBypassReason::InputModifiedDuringCompilation("/w/a.c".into()),
            "input-modified-during-compilation",
        ),
        (
            CcBypassReason::DiscoveryWorkingDirectory,
            "discovery-working-directory",
        ),
        (
            CcBypassReason::UnsupportedPrediction,
            "unsupported-prediction",
        ),
        (
            CcBypassReason::InvalidPredictedInput("../x".into()),
            "invalid-predicted-input",
        ),
        (
            CcBypassReason::Serialization("bad json".into()),
            "serialization",
        ),
    ];
    for (reason, kind) in cases {
        assert_eq!(reason.kind(), kind, "kind changed for {reason:?}");
    }
}

#[test]
fn actionable_bypasses_carry_remediation() {
    let remediation = CcBypassReason::UnsupportedEnvironment("COMPILER_PATH".into())
        .remediation()
        .unwrap();
    assert!(remediation.contains("Unset"));
    let remediation = CcBypassReason::ToolPassthrough("-Wa,--reads-input".into())
        .remediation()
        .unwrap();
    assert!(remediation.contains("If you control the build script"));
    assert!(CcBypassReason::CompilerQuery.remediation().is_none());
}

fn argv(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

/// Build an absolute path that is absolute on this platform, since a key that
/// rejects relative roots would otherwise reject every fixture on Windows.
fn absolute(segments: &[&str]) -> PathBuf {
    let mut path = if cfg!(windows) {
        PathBuf::from(r"C:\")
    } else {
        PathBuf::from("/")
    };
    path.extend(segments);
    path
}

fn text(path: &Path) -> String {
    path.to_str().expect("fixture paths are UTF-8").to_string()
}

fn typical() -> Vec<OsString> {
    argv(&[
        "-O2",
        "-ffunction-sections",
        "-fdata-sections",
        "-fPIC",
        "-gdwarf-4",
        "-I",
        "/work/target/debug/build/zstd-sys-1234/out",
        "-Ilib/zstd",
        "-DZSTD_MULTITHREAD=1",
        "-Wall",
        "-Wextra",
        "-std=c11",
        "-o",
        "/work/target/debug/build/zstd-sys-1234/out/entropy.o",
        "-c",
        "lib/zstd/entropy.c",
    ])
}

#[test]
fn parses_a_typical_cc_crate_invocation() {
    let invocation = CcInvocation::parse(&typical()).expect("invocation should be admitted");
    assert_eq!(invocation.source(), Path::new("lib/zstd/entropy.c"));
    assert_eq!(
        invocation.output(),
        Path::new("/work/target/debug/build/zstd-sys-1234/out/entropy.o")
    );
    assert_eq!(invocation.language(), CcLanguage::C);
    assert_eq!(
        invocation.include_dirs(),
        [
            PathBuf::from("/work/target/debug/build/zstd-sys-1234/out"),
            PathBuf::from("lib/zstd"),
        ]
    );
    assert_eq!(
        invocation.required_inputs(),
        [PathBuf::from("lib/zstd/entropy.c")]
    );
}

#[test]
fn linking_without_dash_c_is_not_a_compile() {
    let arguments = argv(&["-o", "app", "main.c"]);
    assert_eq!(
        CcInvocation::parse(&arguments).unwrap_err().kind(),
        "not-a-compile"
    );
}

#[test]
fn assembly_modes_bypass_as_non_object_output() {
    let arguments = argv(&["-S", "-o", "out", "main.c"]);
    assert_eq!(
        CcInvocation::parse(&arguments).unwrap_err().kind(),
        "non-object-output"
    );
}

/// `-M` and `-MM` stop after preprocessing, `-MG` changes what a missing
/// header means, and a list modifier with no `-MD` or `-MMD` to modify is not
/// a shape any build produces: all of those still bypass.
#[test]
fn dependency_flags_that_are_not_a_compile_with_a_list_bypass() {
    for arguments in [
        vec!["-M", "-c", "-o", "a.o", "a.c"],
        vec!["-MM", "-c", "-o", "a.o", "a.c"],
        vec!["-MD", "-MG", "-c", "-o", "a.o", "a.c"],
        vec!["-MP", "-c", "-o", "a.o", "a.c"],
        vec!["-MF", "a.d", "-c", "-o", "a.o", "a.c"],
        vec!["-MT", "a.o", "-c", "-o", "a.o", "a.c"],
    ] {
        assert_eq!(
            CcInvocation::parse(&argv(&arguments)).unwrap_err().kind(),
            "caller-dependency-flags",
            "{arguments:?} should bypass"
        );
    }
}

/// A caller asking for a dependency list beside the object -- OpenSSL's
/// makefiles, CMake -- gets one from the shim. The flags shape that list and
/// nothing else, so they are neither key material nor passed to the driver,
/// which honors only one `-MF` and owes the shim its own.
#[test]
fn caller_dependency_lists_are_taken_from_the_flags_and_kept_out_of_the_key() {
    let plain = CcInvocation::parse(&argv(&["-O2", "-c", "-o", "out/a.o", "a.c"])).unwrap();
    assert_eq!(plain.caller_depfile(), None);

    let arguments = argv(&[
        "-O2",
        "-MMD",
        "-MF",
        "out/a.o.d",
        "-MT",
        "a.o",
        "-MQ",
        "$(OBJ)",
        "-MP",
        "-c",
        "-o",
        "out/a.o",
        "a.c",
    ]);
    let listed = CcInvocation::parse(&arguments).unwrap();
    let caller = listed.caller_depfile().expect("a list was asked for");
    assert_eq!(caller.path, PathBuf::from("out/a.o.d"));
    assert_eq!(
        caller.targets,
        vec![
            DepfileTarget {
                name: "a.o".into(),
                quoted: false
            },
            DepfileTarget {
                name: "$(OBJ)".into(),
                quoted: true
            },
        ]
    );
    assert!(caller.user_headers_only);
    assert!(caller.phony_targets);
    assert_eq!(
        listed.arguments, plain.arguments,
        "the list flags are not key material"
    );
    assert_eq!(
        listed.compiler_arguments(&arguments),
        argv(&["-O2", "-c", "-o", "out/a.o", "a.c"]),
        "the driver runs without the list flags"
    );

    // `-MD` alone: the driver would write `<object>.d` naming the object.
    let defaulted = CcInvocation::parse(&argv(&["-MD", "-c", "-o", "out/a.o", "a.c"])).unwrap();
    let caller = defaulted.caller_depfile().unwrap();
    assert_eq!(caller.path, PathBuf::from("out/a.d"));
    assert_eq!(
        caller.targets,
        vec![DepfileTarget {
            name: "out/a.o".into(),
            quoted: true
        }]
    );
    assert!(!caller.user_headers_only);
    assert!(!caller.phony_targets);

    // Attached spellings, as CMake writes them.
    let attached = CcInvocation::parse(&argv(&[
        "-MMD",
        "-MFout/b.d",
        "-MTb.o",
        "-c",
        "-o",
        "b.o",
        "a.c",
    ]))
    .unwrap();
    let caller = attached.caller_depfile().unwrap();
    assert_eq!(caller.path, PathBuf::from("out/b.d"));
    assert_eq!(caller.targets[0].name, "b.o");
}

#[test]
fn repeated_output_flags_follow_the_driver_and_the_last_one_wins() {
    let arguments = argv(&["-c", "-o", "first.o", "-o", "second.o", "a.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("invocation should be admitted");
    assert_eq!(invocation.output(), Path::new("second.o"));
    let keyed = invocation
        .arguments
        .iter()
        .filter(|argument| matches!(argument, Argument::Path { flag, .. } if flag == "-o"))
        .count();
    assert_eq!(keyed, 2, "both outputs must enter the key");
}

#[test]
fn unlisted_f_and_m_flags_bypass_with_the_flag_text() {
    for flag in ["-fmagic", "-mmagic"] {
        let arguments = argv(&[flag, "-c", "-o", "a.o", "a.c"]);
        let reason = CcInvocation::parse(&arguments).unwrap_err();
        assert_eq!(reason.kind(), "unknown-flag");
        assert!(reason.to_string().contains(flag), "{reason}");
    }
}

#[test]
fn tool_passthrough_flags_bypass_even_with_admitted_prefixes() {
    for flag in [
        "-Wl,-z,now",
        "-Wa,--defsym,version=1",
        "-Wp,-D_FORTIFY_SOURCE=2",
    ] {
        let arguments = argv(&[flag, "-c", "-o", "a.o", "a.c"]);
        assert_eq!(
            CcInvocation::parse(&arguments).unwrap_err().kind(),
            "tool-passthrough",
            "{flag} should bypass"
        );
    }
    let arguments = argv(&["-Xclang", "-ffake", "-c", "-o", "a.o", "a.c"]);
    assert_eq!(
        CcInvocation::parse(&arguments).unwrap_err().kind(),
        "tool-passthrough"
    );
    let arguments = argv(&["-mllvm", "-inline-threshold=0", "-c", "-o", "a.o", "a.c"]);
    assert_eq!(
        CcInvocation::parse(&arguments).unwrap_err().kind(),
        "tool-passthrough"
    );
}

#[test]
fn no_input_assembler_options_stay_admitted_key_material() {
    let flag = "-Wa,--noexecstack";
    let arguments = argv(&[flag, "-c", "-o", "a.o", "a.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("option should be admitted");
    assert!(invocation.arguments.contains(&Argument::Plain(flag.into())));
}

#[test]
fn openh264_cc_rs_flags_stay_admitted_key_material() {
    // cc-rs passes the space inside a single argument, even on Linux.
    let flag = "-undefined dynamic_lookup";
    let arguments = argv(&[
        "-O0",
        "-ffunction-sections",
        "-fdata-sections",
        "-fPIC",
        "-g",
        "-gdwarf-4",
        "-fno-omit-frame-pointer",
        "-Wall",
        "-Wextra",
        "-fno-strict-aliasing",
        "-fno-common",
        flag,
        "-fstack-protector-all",
        "-o",
        "a.o",
        "-c",
        "a.cpp",
    ]);
    let invocation = CcInvocation::parse(&arguments).unwrap();
    assert!(invocation.arguments.contains(&Argument::Plain(flag.into())));

    for other in ["-undefined", "-undefined other", "-fembed-bitcode"] {
        let args = argv(&[other, "-c", "-o", "a.o", "a.cpp"]);
        assert_eq!(
            CcInvocation::parse(&args).unwrap_err().kind(),
            "unknown-flag"
        );
    }
}

#[test]
fn plain_warning_flags_stay_admitted_key_material() {
    let arguments = argv(&["-Wall", "-Werror", "-Wno-unused", "-c", "-o", "a.o", "a.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("warnings should be admitted");
    assert!(
        invocation
            .arguments
            .contains(&Argument::Plain("-Werror".into()))
    );
}

#[test]
fn plain_assembly_and_objective_c_sources_bypass_as_unsupported_languages() {
    for source in ["a.s", "a.m", "a.mm", "a.C", "a.rs"] {
        let arguments = argv(&["-c", "-o", "a.o", source]);
        assert_eq!(
            CcInvocation::parse(&arguments).unwrap_err().kind(),
            "unsupported-language",
            "{source} should bypass"
        );
    }
}

#[test]
fn dash_x_overrides_source_extension_detection() {
    let arguments = argv(&["-x", "c++", "-c", "-o", "a.o", "a.inl"]);
    let invocation = CcInvocation::parse(&arguments).expect("explicit language should be admitted");
    assert_eq!(invocation.language(), CcLanguage::Cxx);

    let arguments = argv(&["-x", "assembler", "-c", "-o", "a.o", "a.s"]);
    assert_eq!(
        CcInvocation::parse(&arguments).unwrap_err().kind(),
        "unsupported-language"
    );
}

#[test]
fn response_file_arguments_bypass_with_the_stable_reason_kind() {
    let arguments = argv(&["@args.rsp"]);
    assert_eq!(
        CcInvocation::parse(&arguments).unwrap_err().kind(),
        "response-file"
    );
}

#[test]
fn apple_arch_flags_are_admitted_key_material() {
    let arguments = argv(&[
        "-arch", "arm64", "-arch", "x86_64", "-c", "-o", "a.o", "a.c",
    ]);
    let invocation = CcInvocation::parse(&arguments).expect("arch flags should be admitted");
    assert!(
        invocation
            .arguments
            .contains(&Argument::Plain("-arch=arm64".into()))
    );
    assert!(
        invocation
            .arguments
            .contains(&Argument::Plain("-arch=x86_64".into()))
    );
}

#[test]
fn multiple_sources_and_missing_pieces_bypass() {
    let arguments = argv(&["-c", "-o", "a.o", "a.c", "b.c"]);
    assert_eq!(
        CcInvocation::parse(&arguments).unwrap_err().kind(),
        "multiple-inputs"
    );
    let arguments = argv(&["-c", "-o", "a.o"]);
    assert_eq!(
        CcInvocation::parse(&arguments).unwrap_err().kind(),
        "missing-input"
    );
    let arguments = argv(&["-c", "a.c"]);
    assert_eq!(
        CcInvocation::parse(&arguments).unwrap_err().kind(),
        "missing-output"
    );
    let arguments = argv(&["-c", "-o", "a.o", "-"]);
    assert_eq!(
        CcInvocation::parse(&arguments).unwrap_err().kind(),
        "standard-input"
    );
}

#[test]
fn driver_queries_bypass_rather_than_compiling() {
    for flag in ["-v", "--version", "-dumpmachine", "-print-search-dirs"] {
        let arguments = argv(&[flag]);
        assert_eq!(
            CcInvocation::parse(&arguments).unwrap_err().kind(),
            "compiler-query",
            "{flag} should bypass"
        );
    }
}

fn identity() -> CcCompilerIdentity {
    CcCompilerIdentity {
        family: CcCompilerFamily::Clang,
        version_text: "clang version 17.0.6\nTarget: aarch64-apple-darwin\n".into(),
        target: "aarch64-apple-darwin".into(),
        assembler: String::new(),
    }
}

fn context(workspace: &Path, target: &Path) -> CcActionContext {
    CcActionContext {
        compiler: identity(),
        working_dir: workspace.to_path_buf(),
        path_mappings: vec![
            PathMapping::new(target, "target"),
            PathMapping::new(workspace, "workspace"),
        ],
        environment: BTreeMap::new(),
        inputs: Vec::new(),
        search_order_dependent: None,
        search_order_operands: None,
    }
}

/// A checkout and the target directory inside it.
fn checkout(name: &str) -> (PathBuf, PathBuf) {
    let workspace = absolute(&["work", name]);
    let target = workspace.join("target");
    (workspace, target)
}

fn digest_of(value: &str) -> CacheDigest {
    CacheDigest::blake3(value.as_bytes())
}

#[test]
fn equivalent_worktrees_produce_the_same_portable_action_key() {
    let build = |name: &str| {
        let (workspace, target) = checkout(name);
        let arguments = argv(&["-O2", "-c", "-o", "out.o", "src/a.c"]);
        let invocation = CcInvocation::parse(&arguments).expect("admitted");
        let mut context = context(&workspace, &target);
        context.inputs = vec![
            CcActionInput {
                path: workspace.join("src/a.c"),
                digest: digest_of("source"),
            },
            CcActionInput {
                path: workspace.join("src/a.h"),
                digest: digest_of("header"),
            },
        ];
        invocation.action(context).expect("action").digest
    };
    assert_eq!(build("one"), build("two"));
}

#[test]
fn path_specific_actions_bind_checkout_target_and_source_spelling() {
    let build = |checkout_name: &str, target_name: &str, source: &str, bound: bool| {
        let (workspace, _) = checkout(checkout_name);
        let invocation = CcInvocation::parse(&argv(&["-c", "-o", "out.o", source])).unwrap();
        let mut context = context(&workspace, &workspace.join(target_name));
        context.inputs.push(CcActionInput {
            path: workspace.join("src/a.c"),
            digest: digest_of("source"),
        });
        invocation
            .action_with_path_binding(context, bound)
            .unwrap()
            .digest
    };
    let portable = build("one", "target", "src/a.c", false);
    assert_eq!(portable, build("two", "other-target", "./src/a.c", false));
    let bound = build("one", "target", "src/a.c", true);
    assert_ne!(bound, portable);
    assert_eq!(bound, build("one", "target", "src/a.c", true));
    assert_ne!(bound, build("two", "target", "src/a.c", true));
    assert_ne!(bound, build("one", "other-target", "src/a.c", true));
    assert_ne!(bound, build("one", "target", "./src/a.c", true));
}

#[cfg(unix)]
#[test]
fn action_path_aliases_are_equivalent_and_refreshed_between_actions() {
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    for name in ["one", "two"] {
        std::fs::create_dir_all(root.join(name).join("src")).unwrap();
        std::fs::write(root.join(name).join("src/a.c"), "int a;").unwrap();
    }
    let alias = root.join("alias");
    std::os::unix::fs::symlink(root.join("one"), &alias).unwrap();
    let build = |source: &str| {
        let invocation = CcInvocation::parse(&argv(&["-c", "-o", "out.o", source])).unwrap();
        let mut context = context(&root, &root.join("target"));
        context.inputs.push(CcActionInput {
            path: root.join(source),
            digest: digest_of("int a;"),
        });
        invocation.action(context).unwrap().digest
    };
    let first = build("alias/src/a.c");
    assert_eq!(first, build("one/src/a.c"));
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(root.join("two"), &alias).unwrap();
    let second = build("alias/src/a.c");
    assert_eq!(second, build("two/src/a.c"));
    assert_ne!(first, second);
}

#[test]
fn registry_sources_normalize_under_the_cargo_home_placeholder() {
    // Cargo runs a registry crate's build script with its cwd inside the
    // registry checkout, which is nowhere near the user's workspace.
    let (workspace, target) = checkout("one");
    let cargo_home = absolute(&["home", "u", ".cargo"]);
    let package = cargo_home.join("registry/src/index/zstd-sys-2.0");
    let arguments = argv(&["-c", "-o", "out.o", "zstd.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("admitted");
    let mut context = context(&workspace, &target);
    context.working_dir = package.clone();
    context
        .path_mappings
        .push(PathMapping::new(cargo_home, "cargo_home"));
    context.inputs = vec![CcActionInput {
        path: package.join("zstd.c"),
        digest: digest_of("source"),
    }];
    let action = invocation.action(context).expect("action");
    let descriptor = String::from_utf8(action.bytes).expect("utf-8");
    assert!(
        descriptor.contains("${cargo_home}/registry/src/index/zstd-sys-2.0/zstd.c"),
        "{descriptor}"
    );
}

/// An object that names only a registry source, through `__FILE__`, is the
/// same object in every checkout that shares the Cargo home.
#[test]
fn actions_bound_to_the_roots_an_object_retains_are_shared_by_other_checkouts() {
    let build =
        |checkout_name: &str, target_name: &str, home: &str, source: &str, bound: &[&str]| {
            let (workspace, _) = checkout(checkout_name);
            let target = workspace.join(target_name);
            let cargo_home = absolute(&["home", home, ".cargo"]);
            let package = cargo_home.join("registry/src/index/aws-lc-sys-0.47.0");
            let include = text(&package.join("include"));
            let object = text(&target.join("debug/build/aws-lc-sys-1/out/bcm.o"));
            let arguments = argv(&["-c", "-I", &include, "-o", &object, source]);
            let invocation = CcInvocation::parse(&arguments).unwrap();
            let mut context = context(&workspace, &target);
            context.working_dir = package.clone();
            context
                .path_mappings
                .push(PathMapping::new(&cargo_home, "cargo_home"));
            context.inputs.push(CcActionInput {
                path: package.join("crypto/bcm.c"),
                digest: digest_of("source"),
            });
            let bound = bound
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>();
            invocation
                .action_bound_to(context, CcPathBindingScope::Roots(&bound))
                .unwrap()
                .digest
        };
    let registry = build("one", "target", "u", "crypto/bcm.c", &["cargo_home"]);
    // Neither the checkout nor its target directory is named by the object.
    assert_eq!(
        registry,
        build("two", "other-target", "u", "crypto/bcm.c", &["cargo_home"])
    );
    // Another Cargo home is another `__FILE__`, and so is another spelling.
    assert_ne!(
        registry,
        build("one", "target", "v", "crypto/bcm.c", &["cargo_home"])
    );
    assert_ne!(
        registry,
        build("one", "target", "u", "./crypto/bcm.c", &["cargo_home"])
    );
    // An object that also names its target directory stays with it.
    let bound = ["cargo_home", "target"];
    let with_target = build("one", "target", "u", "crypto/bcm.c", &bound);
    assert_ne!(with_target, registry);
    assert_ne!(
        with_target,
        build("one", "other-target", "u", "crypto/bcm.c", &bound)
    );
    assert_ne!(
        with_target,
        build("two", "target", "u", "crypto/bcm.c", &bound)
    );
    // A root this compilation has no path for matches nothing that was stored.
    assert_ne!(
        registry,
        build(
            "one",
            "target",
            "u",
            "crypto/bcm.c",
            &["cargo_home", "elsewhere"]
        )
    );
}

/// The usual layout: the checkouts and Cargo's home are all in the home
/// directory. A registry `__FILE__` then names the home directory too, and
/// binding it must not pull in the checkout paths that also lie under it.
#[test]
fn checkouts_in_the_home_directory_share_objects_that_name_the_registry() {
    let home = absolute(&["home", "u"]);
    let cargo_home = home.join(".cargo");
    let package = cargo_home.join("registry/src/index/aws-lc-sys-0.47.0");
    let build = |checkout_name: &str, bound: &[&str]| {
        let workspace = home.join(checkout_name);
        let target = workspace.join("target");
        let include = text(&package.join("include"));
        let generated = text(&target.join("debug/build/aws-lc-sys-1/out/include"));
        let object = text(&target.join("debug/build/aws-lc-sys-1/out/bcm.o"));
        let arguments = argv(&[
            "-c",
            "-I",
            &include,
            "-I",
            &generated,
            "-o",
            &object,
            "crypto/bcm.c",
        ]);
        let invocation = CcInvocation::parse(&arguments).unwrap();
        let mut context = context(&workspace, &target);
        context.working_dir = package.clone();
        context
            .path_mappings
            .push(PathMapping::new(&cargo_home, "cargo_home"));
        context.path_mappings.push(PathMapping::new(&home, "home"));
        context.inputs.push(CcActionInput {
            path: package.join("crypto/bcm.c"),
            digest: digest_of("source"),
        });
        let bound = bound
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        invocation
            .action_bound_to(context, CcPathBindingScope::Roots(&bound))
            .unwrap()
            .digest
    };
    let registry = ["cargo_home", "home"];
    assert_eq!(build("one", &registry), build("two", &registry));
    // An object that names its checkout is still that checkout's.
    let checkout = ["cargo_home", "home", "workspace"];
    assert_ne!(build("one", &checkout), build("two", &checkout));
}

/// Two links to one registry source are two `__FILE__` strings. The object
/// names the directory the links are in, not the registry, and the key has to
/// keep the spelling for that root too.
#[cfg(unix)]
#[test]
fn a_source_spelled_under_a_bound_root_keeps_its_spelling() {
    let directory = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(directory.path()).unwrap();
    let registry = home.join(".cargo/registry");
    let package = registry.join("src/index/widget-1.0");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("widget.c"), "int widget;").unwrap();
    let links = home.join("links");
    std::fs::create_dir(&links).unwrap();
    for name in ["one.c", "two.c"] {
        std::os::unix::fs::symlink(package.join("widget.c"), links.join(name)).unwrap();
    }
    let build = |source: &Path, scope: CcPathBindingScope<'_>| {
        let invocation = CcInvocation::parse(&argv(&["-c", "-o", "out.o", &text(source)])).unwrap();
        let mut context = context(&home.join("checkout"), &home.join("checkout/target"));
        context.working_dir = package.clone();
        context
            .path_mappings
            .push(PathMapping::new(&registry, "cargo_registry"));
        context.path_mappings.push(PathMapping::new(&home, "home"));
        context.inputs.push(CcActionInput {
            path: package.join("widget.c"),
            digest: digest_of("int widget;"),
        });
        invocation.action_bound_to(context, scope).unwrap().digest
    };
    // Both links are the same input, so an object that names no path is one.
    assert_eq!(
        build(&links.join("one.c"), CcPathBindingScope::Portable),
        build(&links.join("two.c"), CcPathBindingScope::Portable)
    );
    let bound = ["home".to_owned()];
    let scope = CcPathBindingScope::Roots(&bound);
    assert_ne!(
        build(&links.join("one.c"), scope),
        build(&links.join("two.c"), scope)
    );
    assert_eq!(
        build(&links.join("one.c"), scope),
        build(&links.join("one.c"), scope)
    );
}

/// A link from outside every root into a checkout is a spelling the output
/// scan cannot find by any root, so the key keeps it whatever is bound.
#[cfg(unix)]
#[test]
fn a_source_spelled_under_no_root_keeps_its_spelling() {
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    let home = root.join("home");
    let workspace = home.join("checkout");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::write(workspace.join("src/a.c"), "int a;").unwrap();
    let outside = root.join("outside");
    std::fs::create_dir(&outside).unwrap();
    for name in ["one", "two"] {
        std::os::unix::fs::symlink(workspace.join("src"), outside.join(name)).unwrap();
    }
    let build = |source: &Path, scope: CcPathBindingScope<'_>| {
        let invocation = CcInvocation::parse(&argv(&["-c", "-o", "out.o", &text(source)])).unwrap();
        let mut context = context(&workspace, &workspace.join("target"));
        context.path_mappings.push(PathMapping::new(&home, "home"));
        context.inputs.push(CcActionInput {
            path: workspace.join("src/a.c"),
            digest: digest_of("int a;"),
        });
        invocation.action_bound_to(context, scope).unwrap().digest
    };
    let (one, two) = (outside.join("one/a.c"), outside.join("two/a.c"));
    let direct = workspace.join("src/a.c");
    // All three are the same input.
    assert_eq!(
        build(&one, CcPathBindingScope::Portable),
        build(&direct, CcPathBindingScope::Portable)
    );
    let bound = ["home".to_owned()];
    let scope = CcPathBindingScope::Roots(&bound);
    assert_ne!(build(&one, scope), build(&two, scope));
    assert_ne!(build(&one, scope), build(&direct, scope));
    assert_eq!(build(&one, scope), build(&one, scope));
}

/// Narrowing the binding must not move the keys of objects already stored.
#[test]
fn portable_and_fully_bound_actions_keep_their_descriptors() {
    let (workspace, target) = checkout("one");
    let invocation = CcInvocation::parse(&argv(&["-c", "-o", "out.o", "src/a.c"])).unwrap();
    let build = |scope: CcPathBindingScope<'_>| {
        let mut context = context(&workspace, &target);
        context.inputs.push(CcActionInput {
            path: workspace.join("src/a.c"),
            digest: digest_of("source"),
        });
        let action = invocation.action_bound_to(context, scope).unwrap();
        String::from_utf8(action.bytes).unwrap()
    };
    let portable = build(CcPathBindingScope::Portable);
    assert!(!portable.contains("path_binding") && !portable.contains("bound_paths"));
    let every = build(CcPathBindingScope::EveryRoot);
    assert!(every.contains("path_binding") && !every.contains("bound_paths"));
    let bound = ["workspace".to_owned()];
    let some = build(CcPathBindingScope::Roots(&bound));
    assert!(!some.contains("path_binding") && some.contains("bound_paths"));
}

#[test]
fn a_prediction_says_which_roots_its_object_retains() {
    let mut prediction = header_heavy_prediction();
    assert_eq!(prediction.path_binding(), CcPathBindingScope::Portable);
    // What an earlier release recorded for an object that retains a path: no
    // list, so every root stays bound.
    prediction.path_specific = true;
    let earlier = serde_json::to_string(&prediction).unwrap();
    assert!(!earlier.contains("bound_roots"));
    let read: CcInputPrediction = serde_json::from_str(&earlier).unwrap();
    assert_eq!(read.path_binding(), CcPathBindingScope::EveryRoot);

    prediction.bound_roots = Some(vec!["cargo_home".into()]);
    let written = serde_json::to_string(&prediction).unwrap();
    let read: CcInputPrediction = serde_json::from_str(&written).unwrap();
    assert_eq!(read, prediction);
    assert_eq!(
        read.path_binding(),
        CcPathBindingScope::Roots(&["cargo_home".to_owned()])
    );
}

/// The system roots are POSIX paths, and the shims are only installed on unix.
#[cfg(unix)]
#[test]
fn system_headers_are_keyed_verbatim_under_admitted_roots() {
    let (workspace, target) = checkout("one");
    let arguments = argv(&["-c", "-o", "out.o", "src/a.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("admitted");
    let mut context = context(&workspace, &target);
    context.inputs = vec![
        CcActionInput {
            path: workspace.join("src/a.c"),
            digest: digest_of("source"),
        },
        CcActionInput {
            path: PathBuf::from("/usr/include/stdio.h"),
            digest: digest_of("stdio"),
        },
    ];
    let action = invocation.action(context).expect("action");
    let descriptor = String::from_utf8(action.bytes).expect("utf-8");
    assert!(descriptor.contains("/usr/include/stdio.h"), "{descriptor}");
}

#[cfg(unix)]
#[test]
fn unmapped_absolute_include_paths_bypass() {
    let (workspace, target) = checkout("one");
    let arguments = argv(&["-I/opt/homebrew/include", "-c", "-o", "out.o", "src/a.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("admitted");
    let mut context = context(&workspace, &target);
    context.inputs = vec![CcActionInput {
        path: workspace.join("src/a.c"),
        digest: digest_of("source"),
    }];
    assert_eq!(
        invocation.action(context).unwrap_err().kind(),
        "unmapped-absolute-path"
    );
}

#[test]
fn a_missing_required_input_is_not_publishable() {
    let (workspace, target) = checkout("one");
    let arguments = argv(&["-c", "-o", "out.o", "src/a.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("admitted");
    let context = context(&workspace, &target);
    assert_eq!(
        invocation.action(context).unwrap_err().kind(),
        "missing-required-input"
    );
}

#[test]
fn unmodeled_environment_variables_bypass_when_set() {
    for name in BYPASS_ENVIRONMENT {
        let reason = environment_inputs(
            |candidate| (candidate == *name).then(|| "/opt/include".to_string()),
            None,
        )
        .unwrap_err();
        assert_eq!(reason.kind(), "unsupported-environment");
        assert!(reason.to_string().contains(name), "{reason}");
    }
}

/// Apple's `/usr/bin/git` and `/usr/bin/python3` give everything they start
/// `CPATH=/usr/local/include`, so a build started from a git hook used to
/// compile every C file uncached.
#[test]
fn search_path_variables_are_inputs_rather_than_bypasses() {
    for name in SEARCH_PATH_ENVIRONMENT {
        assert!(!BYPASS_ENVIRONMENT.contains(name), "{name}");
        let environment = environment_inputs(
            |candidate| (candidate == *name).then(|| "include".to_string()),
            None,
        )
        .expect("a search-path variable is keyed");
        assert_eq!(environment.get(*name), Some(&Some("include".to_string())));
    }
    let unset = environment_inputs(|_| None, None).expect("nothing set");
    for name in SEARCH_PATH_ENVIRONMENT {
        assert!(
            !unset.contains_key(*name),
            "{name} is recorded only when set"
        );
    }
}

/// What separates the directories of a search-path variable on this platform.
const LIST_SEPARATOR: &str = if cfg!(windows) { ";" } else { ":" };

/// The action of one compile in checkout `name` under these search-path
/// variables.
fn action_under(name: &str, variables: &[(&str, String)]) -> Result<CcAction, CcBypassReason> {
    let (workspace, target) = checkout(name);
    let arguments = argv(&["-O2", "-c", "-o", "out.o", "src/a.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("admitted");
    let mut context = context(&workspace, &target);
    context.environment = search_path_environment(variables);
    context.inputs = vec![CcActionInput {
        path: workspace.join("src/a.c"),
        digest: digest_of("source"),
    }];
    invocation.action(context)
}

fn search_path_environment(variables: &[(&str, String)]) -> BTreeMap<String, Option<String>> {
    environment_inputs(
        |candidate| {
            variables
                .iter()
                .find(|(name, _)| *name == candidate)
                .map(|(_, value)| value.clone())
        },
        None,
    )
    .expect("keyed")
}

fn key_under(name: &str, variables: &[(&str, String)]) -> CacheDigest {
    action_under(name, variables).expect("action").digest
}

#[test]
fn an_unset_search_path_variable_leaves_the_key_as_it_was() {
    let unset = action_under("one", &[]).expect("action");
    let descriptor = String::from_utf8(unset.bytes.clone()).expect("JSON");
    assert!(
        !descriptor.contains("search_path_environment"),
        "{descriptor}"
    );
    let set = action_under("one", &[("CPATH", "include".into())]).expect("action");
    assert_ne!(unset.digest, set.digest);
    let descriptor = String::from_utf8(set.bytes).expect("JSON");
    assert!(
        descriptor.contains(
            r#""search_path_environment":{"CPATH":[{"directory":"${workspace}/include","spelling":"include"}]}"#
        ),
        "{descriptor}"
    );
    // The variable is keyed as its directories and not as its text.
    assert!(!descriptor.contains(r#""CPATH":"include""#), "{descriptor}");
}

#[test]
fn search_path_directories_are_keyed_by_variable_and_in_order() {
    let list = |entries: &[&str]| entries.join(LIST_SEPARATOR);
    let forward = key_under("one", &[("CPATH", list(&["first", "second"]))]);
    assert_eq!(
        forward,
        key_under("one", &[("CPATH", list(&["first", "second"]))])
    );
    // The driver takes the first directory that has the header.
    assert_ne!(
        forward,
        key_under("one", &[("CPATH", list(&["second", "first"]))])
    );
    assert_ne!(forward, key_under("one", &[("CPATH", "first".into())]));
    // `CPATH` is searched like `-I` and the others like `-isystem`.
    assert_ne!(
        key_under("one", &[("CPATH", "first".into())]),
        key_under("one", &[("C_INCLUDE_PATH", "first".into())])
    );
    assert_ne!(
        key_under("one", &[("C_INCLUDE_PATH", "first".into())]),
        key_under("one", &[("CPLUS_INCLUDE_PATH", "first".into())])
    );
}

#[test]
fn search_path_directories_are_shared_between_checkouts() {
    let absolute_in = |name: &str| text(&checkout(name).0.join("include"));
    // Two checkouts each naming their own directory share the object, and
    // the root's own text is not in the key.
    let action = action_under("one", &[("CPATH", absolute_in("one"))]).expect("action");
    assert_eq!(
        action.digest,
        key_under("two", &[("CPATH", absolute_in("two"))])
    );
    let descriptor = String::from_utf8(action.bytes).expect("JSON");
    // The directory is written with `/` on every platform. Where the text
    // after the root uses another separator, that text is the spelling.
    let spelling = match std::path::MAIN_SEPARATOR {
        '/' => String::new(),
        separator => format!(
            r#","spelling":{}"#,
            serde_json::to_string(&format!("${{workspace}}{separator}include")).expect("JSON")
        ),
    };
    assert!(
        descriptor.contains(&format!(
            r#""search_path_environment":{{"CPATH":[{{"directory":"${{workspace}}/include"{spelling}}}]}}"#
        )),
        "{descriptor}"
    );
    // So do two that spell it relative to the compiler's working directory.
    assert_eq!(
        key_under("one", &[("CPATH", "include".into())]),
        key_under("two", &[("CPATH", "include".into())])
    );
    // The same relative text in another directory is another directory.
    assert_ne!(
        key_under("one", &[("CPATH", "include".into())]),
        key_under("one", &[("CPATH", "src/include".into())])
    );
}

/// The driver spells a header's `__FILE__`, its line markers and its debug
/// information with the directory as the variable gave it, so one directory
/// spelled two ways is two different outputs.
#[test]
fn a_search_path_directory_is_keyed_with_its_spelling() {
    let (workspace, _) = checkout("one");
    let absolute = text(&workspace.join("include"));
    let separator = std::path::MAIN_SEPARATOR;
    let spellings = [
        "include".to_string(),
        format!(".{separator}include"),
        format!("include{separator}"),
        format!("include{separator}."),
        absolute.clone(),
        format!("{absolute}{separator}"),
        format!("{absolute}{separator}."),
    ];
    let keys = spellings
        .iter()
        .map(|spelling| key_under("one", &[("CPATH", spelling.clone())]))
        .collect::<BTreeSet<_>>();
    assert_eq!(keys.len(), spellings.len(), "{spellings:?}");

    // The rest of an absolute spelling is kept as written after the root.
    let action =
        action_under("one", &[("CPATH", format!("{absolute}{separator}."))]).expect("action");
    let descriptor = String::from_utf8(action.bytes).expect("JSON");
    let expected = serde_json::to_string(&format!("${{workspace}}{separator}include{separator}."))
        .expect("JSON");
    assert!(
        descriptor.contains(&format!(r#""spelling":{expected}"#)),
        "{descriptor}"
    );
    // And another checkout that writes its own the same way shares it.
    let other = text(&checkout("two").0.join("include"));
    assert_eq!(
        action.digest,
        key_under("two", &[("CPATH", format!("{other}{separator}."))])
    );
}

/// `link/../include` is not `include` when `link` is a symlink, and the
/// driver lets the filesystem decide, so neither the key nor the name
/// manifest could say which directory was searched.
#[test]
fn a_search_path_directory_reached_through_a_parent_is_a_bypass() {
    let list = |entries: &[&str]| entries.join(LIST_SEPARATOR);
    for value in [
        "alias/../early".to_string(),
        "..".to_string(),
        list(&["late", "alias/../early"]),
        text(&checkout("one").0.join("alias").join("..").join("early")),
    ] {
        for name in SEARCH_PATH_ENVIRONMENT {
            let reason = environment_inputs(
                |candidate| (candidate == *name).then(|| value.clone()),
                None,
            )
            .unwrap_err();
            assert_eq!(reason.kind(), "unsupported-environment", "{value}");
            assert!(reason.to_string().contains(name), "{reason}");
        }
        assert!(
            unmodeled_search_path(std::ffi::OsStr::new(&value)),
            "{value}"
        );

        // A context built without `environment_inputs` is refused as well.
        let (workspace, target) = checkout("one");
        let arguments = argv(&["-c", "-o", "out.o", "src/a.c"]);
        let invocation = CcInvocation::parse(&arguments).expect("admitted");
        let mut context = context(&workspace, &target);
        context
            .environment
            .insert("CPATH".into(), Some(value.clone()));
        assert_eq!(
            invocation.invocation_digest(&context).unwrap_err().kind(),
            "unsupported-environment",
            "{value}"
        );
    }
    // A name that merely contains dots is a name.
    for value in ["include", "..hidden", "a..b", "include/...", ""] {
        assert!(
            !unmodeled_search_path(std::ffi::OsStr::new(value)),
            "{value}"
        );
        assert!(
            environment_inputs(
                |candidate| (candidate == "CPATH").then(|| value.to_string()),
                None
            )
            .is_ok(),
            "{value}"
        );
    }
}

/// The manifests have to list the directory the driver opens, so the path is
/// joined and left alone, as a `-I` directory is.
#[test]
fn environment_search_directories_are_joined_and_not_resolved() {
    let (workspace, _) = checkout("one");
    let environment = BTreeMap::from([(
        "CPATH".to_string(),
        Some(["alias/../early", "late"].join(LIST_SEPARATOR)),
    )]);
    assert_eq!(
        environment_search_directories(&environment, &workspace),
        [
            workspace.join("alias").join("..").join("early"),
            workspace.join("late")
        ]
    );
}

#[test]
fn an_empty_search_path_element_is_the_working_directory() {
    let with = |value: &str| key_under("one", &[("CPATH", value.replace(':', LIST_SEPARATOR))]);
    assert_eq!(with("include:"), with("include:."));
    assert_eq!(with(":include"), with(".:include"));
    assert_eq!(with("first::second"), with("first:.:second"));
    assert_ne!(with("include:"), with("include"));
    // An empty value adds no directory, which is still not the unset key:
    // nothing is gained by proving the two alike.
    assert_ne!(with(""), key_under("one", &[]));

    let (workspace, _) = checkout("one");
    let directories = |value: &str| {
        environment_search_directories(
            &search_path_environment(&[("CPATH", value.replace(':', LIST_SEPARATOR))]),
            &workspace,
        )
    };
    assert_eq!(
        directories("include:"),
        [workspace.join("include"), workspace.clone()]
    );
    assert_eq!(directories(""), Vec::<PathBuf>::new());
}

#[test]
fn every_search_path_variable_contributes_its_directories() {
    let (workspace, _) = checkout("one");
    let variables = SEARCH_PATH_ENVIRONMENT
        .iter()
        .map(|name| (*name, name.to_lowercase()))
        .collect::<Vec<_>>();
    let directories =
        environment_search_directories(&search_path_environment(&variables), &workspace);
    assert_eq!(
        directories,
        SEARCH_PATH_ENVIRONMENT
            .iter()
            .map(|name| workspace.join(name.to_lowercase()))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        environment_search_directories(&search_path_environment(&[]), &workspace),
        Vec::<PathBuf>::new()
    );
}

/// A directory nothing maps cannot be named in a key two machines agree on,
/// which is what `-I` with the same directory already says.
#[test]
fn a_search_path_directory_outside_every_root_is_a_bypass() {
    let outside = text(&absolute(&["opt", "vendor", "include"]));
    let reason = action_under("one", &[("CPATH", outside.clone())]).unwrap_err();
    assert_eq!(reason.kind(), "unmapped-absolute-path");
    assert!(reason.to_string().contains(&outside), "{reason}");

    let (workspace, target) = checkout("one");
    let arguments = argv(&["-c", "-o", "out.o", "-I", &outside, "src/a.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("admitted");
    assert_eq!(
        invocation
            .invocation_digest(&context(&workspace, &target))
            .unwrap_err()
            .kind(),
        "unmapped-absolute-path"
    );
}

/// The roots are POSIX paths; see `SYSTEM_ROOTS`.
#[cfg(unix)]
#[test]
fn a_system_search_path_directory_is_keyed_verbatim() {
    let action = action_under("one", &[("CPATH", "/usr/local/include".into())]).expect("action");
    let descriptor = String::from_utf8(action.bytes.clone()).expect("JSON");
    assert!(
        descriptor.contains(
            r#""search_path_environment":{"CPATH":[{"directory":"/usr/local/include"}]}"#
        ),
        "{descriptor}"
    );
    assert_ne!(
        action.digest,
        key_under("one", &[("CPATH", "/usr/local/include/".into())])
    );
}

/// A prediction names the directories whose listings enter the key, so one
/// recorded under another search path would list the wrong ones.
#[test]
fn the_prediction_identity_follows_the_search_path() {
    let identity = |name: &str, variables: &[(&str, String)]| {
        let (workspace, target) = checkout(name);
        let arguments = argv(&["-O2", "-c", "-o", "out.o", "src/a.c"]);
        let invocation = CcInvocation::parse(&arguments).expect("admitted");
        let mut context = context(&workspace, &target);
        context.environment = search_path_environment(variables);
        invocation.invocation_digest(&context).expect("identity")
    };
    let unset = identity("one", &[]);
    let set = identity("one", &[("CPATH", "include".into())]);
    assert_ne!(unset, set);
    assert_eq!(set, identity("two", &[("CPATH", "include".into())]));
    assert_ne!(set, identity("one", &[("CPATH", "other".into())]));
    // Unset, the identity is the one earlier releases recorded under.
    let (workspace, target) = checkout("one");
    let arguments = argv(&["-O2", "-c", "-o", "out.o", "src/a.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("admitted");
    assert_eq!(
        unset,
        invocation
            .invocation_digest(&context(&workspace, &target))
            .expect("identity")
    );
}

#[test]
fn deployment_target_and_sdkroot_enter_the_key_verbatim() {
    let environment = environment_inputs(
        |name| match name {
            "MACOSX_DEPLOYMENT_TARGET" => Some("11.0".into()),
            "SDKROOT" => Some("/sdk".into()),
            _ => None,
        },
        None,
    )
    .expect("environment should be admitted");
    assert_eq!(
        environment.get("MACOSX_DEPLOYMENT_TARGET"),
        Some(&Some("11.0".to_string()))
    );
    assert_eq!(environment.get("SDKROOT"), Some(&Some("/sdk".to_string())));
    // Unset variables are still recorded, so setting one later is a miss
    // rather than an unnoticed change.
    assert_eq!(environment.get("SOURCE_DATE_EPOCH"), Some(&None));
}

#[test]
fn an_explicit_sysroot_argument_replaces_the_sdkroot_variable_in_the_key() {
    let environment = environment_inputs(
        |name| (name == "SDKROOT").then(|| "/sdk".into()),
        Some(Path::new("/other")),
    )
    .expect("environment should be admitted");
    assert!(!environment.contains_key("SDKROOT"));
}

#[test]
fn compiler_families_classify_from_probe_text() {
    assert_eq!(
        CcCompilerFamily::classify("Apple clang version 15.0.0 (clang-1500.3.9.4)").unwrap(),
        CcCompilerFamily::AppleClang
    );
    assert_eq!(
        CcCompilerFamily::classify("clang version 17.0.6").unwrap(),
        CcCompilerFamily::Clang
    );
    assert_eq!(
        CcCompilerFamily::classify("gcc version 13.2.0 (Debian 13.2.0-1)").unwrap(),
        CcCompilerFamily::Gcc
    );
}

#[cfg(windows)]
#[test]
fn msvc_style_probe_output_selects_the_msvc_adapter() {
    let probe = msvc_identity(
        "mbx_msc_ver 1938\nmbx_msc_full_ver 193833135\nmbx_msc_build 0\nmbx_clang __clang__\n",
    )
    .unwrap();
    assert_eq!(
        CcCompilerFamily::classify(&probe).unwrap(),
        CcCompilerFamily::Msvc
    );
}

#[test]
fn msvc_identity_reads_macros_not_banner_text() {
    let identity = msvc_identity(
        "mbx_msc_ver 1938\r\nmbx_msc_full_ver 193833135\r\nmbx_msc_build 0\r\nmbx_clang __clang__\r\nmbx_x64 1\r\nmbx_x86 _M_IX86\r\nmbx_arm64 _M_ARM64\r\n",
    )
    .unwrap();
    assert_eq!(
        identity,
        "mbx-msvc-identity _MSC_VER=1938 _MSC_FULL_VER=193833135 _MSC_BUILD=0 ARCH=_M_X64\n"
    );
}

#[test]
fn msvc_identity_rejects_compilers_that_do_not_define_the_macros() {
    assert!(msvc_identity("mbx_msc_ver _MSC_VER\nmbx_msc_full_ver _MSC_FULL_VER\n").is_none());
    assert!(msvc_identity("").is_none());
}

#[test]
fn msvc_identity_rejects_clang_cl() {
    assert!(
        msvc_identity(
            "mbx_msc_ver 1938\nmbx_msc_full_ver 193833135\nmbx_msc_build 0\nmbx_clang 1\n"
        )
        .is_none()
    );
}

#[test]
fn only_gcc_carries_an_external_assembler_in_its_identity() {
    assert!(CcCompilerFamily::Gcc.uses_external_assembler());
    assert!(!CcCompilerFamily::Clang.uses_external_assembler());
    assert!(!CcCompilerFamily::AppleClang.uses_external_assembler());
    #[cfg(windows)]
    assert!(!CcCompilerFamily::Msvc.uses_external_assembler());
}

#[test]
fn parses_a_typical_msvc_cc_crate_invocation() {
    let arguments = argv(&[
        "/nologo",
        "/MD",
        "/Z7",
        "/Brepro",
        "/Iinclude",
        "/D",
        "FEATURE=1",
        "/Foout\\widget.obj",
        "/c",
        "src\\widget.c",
    ]);
    let invocation =
        CcInvocation::parse_msvc(&arguments).expect("MSVC invocation should be admitted");
    assert_eq!(invocation.source(), Path::new("src\\widget.c"));
    assert_eq!(invocation.output(), Path::new("out\\widget.obj"));
    assert_eq!(invocation.include_dirs(), [PathBuf::from("include")]);
    assert_eq!(invocation.language(), CcLanguage::C);
    assert_eq!(
        invocation.msvc_dependency_arguments(Path::new("deps.json")),
        argv(&["/sourceDependencies", "deps.json"])
    );
}

#[test]
fn msvc_processor_and_floating_point_flags_are_admitted() {
    for flag in ["/favor:AMD64", "/fp:precise", "/fp:fast"] {
        let arguments = argv(&[flag, "/Foout.obj", "/c", "a.c"]);
        CcInvocation::parse_msvc(&arguments)
            .unwrap_or_else(|reason| panic!("{flag} should be admitted: {reason}"));
    }
}

#[test]
fn a_definition_that_can_expand_the_compile_time_bypasses() {
    for definition in [
        "BUILT=__DATE__",
        "STAMP=__TIME__",
        "WHEN=__TIMESTAMP__",
        "JOIN(a,b)=a##b",
        "JOIN(a,b)=a%:%:b",
    ] {
        let attached = format!("-D{definition}");
        let gcc = argv(&[&attached, "-c", "-o", "out.o", "a.c"]);
        assert!(
            matches!(
                CcInvocation::parse(&gcc),
                Err(CcBypassReason::EmbeddedTimestampMacro(_))
            ),
            "-D{definition} should bypass"
        );
        let split = argv(&["-D", definition, "-c", "-o", "out.o", "a.c"]);
        assert!(CcInvocation::parse(&split).is_err(), "-D {definition}");
        let attached = format!("/D{definition}");
        let msvc = argv(&[&attached, "/Foout.obj", "/c", "a.c"]);
        assert!(
            matches!(
                CcInvocation::parse_msvc(&msvc),
                Err(CcBypassReason::EmbeddedTimestampMacro(_))
            ),
            "/D{definition} should bypass"
        );
        let split = argv(&["/D", definition, "/Foout.obj", "/c", "a.c"]);
        assert!(CcInvocation::parse_msvc(&split).is_err(), "/D {definition}");
    }
}

/// mbx appends these flags itself, before the command line is parsed for the
/// key, so the parser has to admit them or every compilation would bypass.
#[test]
fn msvc_deterministic_mode_flags_are_admitted() {
    let arguments = argv(&[
        "/Brepro",
        "/pathmap:C:\\w\\out=${target}",
        "/experimental:deterministic",
        "/wd5048",
        "/Foout.obj",
        "/c",
        "a.c",
    ]);
    CcInvocation::parse_msvc(&arguments).expect("deterministic mode is admitted");
}

/// The bypass message names the macro and never carries its value, whichever
/// separator the compiler accepts between them.
#[test]
fn a_refused_definition_reports_its_name_and_not_its_value() {
    for definition in [
        "BUILT=secret__DATE__",
        "BUILT#secret__DATE__",
        "BUILT(a)=secret##a",
    ] {
        let msvc = argv(&["/D", definition, "/Foout.obj", "/c", "a.c"]);
        let message = CcInvocation::parse_msvc(&msvc).unwrap_err().to_string();
        assert!(message.contains("BUILT"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }
}

#[test]
fn ordinary_definitions_are_still_admitted() {
    let gcc = argv(&["-DFEATURE=1", "-UOTHER", "-c", "-o", "out.o", "a.c"]);
    CcInvocation::parse(&gcc).expect("plain definitions are admitted");
    let msvc = argv(&["/DFEATURE=1", "/UOTHER", "/Foout.obj", "/c", "a.c"]);
    CcInvocation::parse_msvc(&msvc).expect("plain definitions are admitted");
}

#[test]
fn msvc_unmodeled_outputs_and_dependency_flags_bypass() {
    for flag in [
        "/showIncludes",
        "/sourceDependencies",
        "/Faassembly.asm",
        "/Fpheader.pch",
        "/Zi",
        "/Fdcompile.pdb",
    ] {
        let arguments = argv(&[flag, "/Foout.obj", "/c", "a.c"]);
        assert!(
            CcInvocation::parse_msvc(&arguments).is_err(),
            "{flag} should bypass"
        );
    }
}

#[test]
fn the_assembler_identity_changes_the_action_key() {
    let build = |assembler: &str| {
        let (workspace, target) = checkout("one");
        let arguments = argv(&["-c", "-o", "out.o", "src/a.c"]);
        let invocation = CcInvocation::parse(&arguments).expect("admitted");
        let mut context = context(&workspace, &target);
        context.compiler.family = CcCompilerFamily::Gcc;
        context.compiler.assembler = assembler.into();
        context.inputs = vec![CcActionInput {
            path: workspace.join("src/a.c"),
            digest: digest_of("source"),
        }];
        invocation.action(context).expect("action").digest
    };
    assert_ne!(
        build("/usr/bin/as; GNU assembler 2.40"),
        build("/usr/bin/as; GNU assembler 2.42"),
    );
}

#[test]
fn predictions_round_trip_through_normalized_names() {
    let (workspace, target) = checkout("one");
    let arguments = argv(&["-c", "-o", "out.o", "src/a.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("admitted");
    let mut context = context(&workspace, &target);
    context.inputs = vec![
        CcActionInput {
            path: workspace.join("src/a.c"),
            digest: digest_of("source"),
        },
        CcActionInput {
            path: PathBuf::from(format!(
                "{INCLUDE_MANIFEST_PREFIX}{}",
                text(&workspace.join("src"))
            )),
            digest: digest_of("manifest"),
        },
    ];
    let prediction = invocation.prediction(&context, 42).expect("prediction");
    assert_eq!(prediction.version, PREDICTION_VERSION);
    assert_eq!(prediction.compiler_duration_ns, 42);
    assert_eq!(prediction.source_name, "a.c");
    assert!(
        prediction
            .inputs
            .iter()
            .any(|i| i == "${workspace}/src/a.c")
    );
    assert!(
        prediction
            .inputs
            .contains(&format!("{INCLUDE_MANIFEST_PREFIX}${{workspace}}/src"))
    );
}

#[cfg(unix)]
#[test]
fn predicted_system_paths_only_denormalize_under_admitted_roots() {
    let mappings = PathMapping::ordered(&[PathMapping::new("/work/one", "workspace")]);
    assert_eq!(
        denormalize_path("${workspace}/src/a.c", &mappings).unwrap(),
        PathBuf::from("/work/one/src/a.c")
    );
    assert_eq!(
        denormalize_path("/usr/include/stdio.h", &mappings).unwrap(),
        PathBuf::from("/usr/include/stdio.h")
    );
    for hostile in ["/etc/passwd", "${workspace}/../escape", "relative/path"] {
        assert_eq!(
            denormalize_path(hostile, &mappings).unwrap_err().kind(),
            "invalid-predicted-input",
            "{hostile} should not resolve"
        );
    }
}

fn header_heavy_prediction() -> CcInputPrediction {
    let mut inputs: Vec<String> = (0..120)
        .map(|index| {
            format!(
                "${{cargo_home}}/registry/src/index.crates.io-1949cf8c6b5b557f/\
                 aws-lc-sys-0.47.0/aws-lc/include/openssl/header_{index:03}.h"
            )
        })
        .collect();
    inputs.push(format!(
        "{INCLUDE_MANIFEST_PREFIX}${{cargo_home}}/registry/src/aws-lc-sys-0.47.0/include"
    ));
    inputs.push("${workspace}/src/aes.c".into());
    inputs.sort();
    CcInputPrediction {
        path_specific: false,
        bound_roots: None,
        version: PREDICTION_VERSION,
        inputs,
        environment: vec!["CFLAGS".into()],
        compiler_duration_ns: 42,
        source_name: "aes.c".into(),
        search_order_dependent: Some(false),
        search_order_scanned: Some("abc".into()),
        search_order_operands: Some(
            [
                "asm-generic/errno.h",
                "asm-generic/ioctl.h",
                "openssl/base.h",
            ]
            .map(String::from)
            .into(),
        ),
        assembler_scanned: None,
    }
}

/// Header lists made C-compile predictions the bulk of a task manifest; the
/// compact form has to round-trip and be several times smaller.
#[test]
fn a_prediction_front_codes_its_inputs_on_the_wire() {
    let prediction = header_heavy_prediction();
    let compact = serde_json::to_string(&prediction).unwrap();
    let plain = serde_json::to_string(&CcInputPrediction {
        version: 1,
        ..prediction.clone()
    })
    .unwrap();
    assert!(
        compact.len() * 4 < plain.len(),
        "compact {} bytes, plain {} bytes",
        compact.len(),
        plain.len()
    );
    assert!(compact.contains("\"12:ioctl.h\""), "{compact}");
    assert_eq!(
        serde_json::from_str::<CcInputPrediction>(&compact).unwrap(),
        prediction
    );
}

/// A cache written by an earlier release holds version 1 payloads. They still
/// predict, and a hit re-records them in the compact form.
#[test]
fn a_version_one_prediction_reads_as_the_current_version() {
    let prediction = header_heavy_prediction();
    let plain = serde_json::to_string(&CcInputPrediction {
        version: 1,
        ..prediction.clone()
    })
    .unwrap();
    assert!(plain.contains("\"version\":1"));
    let read: CcInputPrediction = serde_json::from_str(&plain).unwrap();
    assert_eq!(read, prediction);
    assert_eq!(
        serde_json::to_string(&read).unwrap(),
        serde_json::to_string(&prediction).unwrap()
    );
}

/// An earlier release reads a version 2 payload with the same field names and
/// `deny_unknown_fields`, then refuses the version as unsupported, which means
/// "no prediction": it compiles and records its own. A parse failure instead
/// would abort its cache path.
#[test]
fn an_earlier_release_parses_a_compact_prediction_and_sees_its_version() {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct ReleasedCcInputPrediction {
        #[serde(default)]
        path_specific: bool,
        version: u8,
        inputs: Vec<String>,
        environment: Vec<String>,
        #[serde(default)]
        compiler_duration_ns: u64,
        #[serde(default)]
        source_name: String,
        #[serde(default)]
        search_order_dependent: Option<bool>,
        #[serde(default)]
        search_order_scanned: Option<String>,
        #[serde(default)]
        search_order_operands: Option<Vec<String>>,
    }
    let compact = serde_json::to_string(&header_heavy_prediction()).unwrap();
    let released: ReleasedCcInputPrediction = serde_json::from_str(&compact).unwrap();
    assert_ne!(released.version, 1);
}

#[test]
fn a_malformed_compact_prediction_is_refused() {
    let payload = r#"{"version":2,"inputs":["0:/a","9:b"],"environment":[]}"#;
    assert!(serde_json::from_str::<CcInputPrediction>(payload).is_err());
}

#[test]
fn a_prediction_from_a_future_schema_bypasses() {
    let prediction = CcInputPrediction {
        path_specific: false,
        bound_roots: None,
        version: PREDICTION_VERSION + 1,
        inputs: Vec::new(),
        environment: Vec::new(),
        compiler_duration_ns: 0,
        source_name: String::new(),
        search_order_dependent: None,
        search_order_scanned: None,
        search_order_operands: None,
        assembler_scanned: None,
    };
    assert_eq!(
        prediction
            .discover(
                Path::new("/work/one"),
                &[],
                &mbx_cache_core::NoFileDigestCache
            )
            .unwrap_err()
            .kind(),
        "unsupported-prediction"
    );
}

/// Flags observed on real sys-crate builds, which the first cut of the
/// allowlist rejected. Each one is deterministic key material.
#[test]
fn flags_real_sys_crates_pass_are_admitted() {
    let cases = [
        "--include=/registry/aws-lc-sys-0.44.0/generated-include/prefix.h",
        "-mno-omit-leaf-frame-pointer",
        "-fmerge-all-constants",
        "--param=ssp-buffer-size=4",
    ];
    for flag in cases {
        let arguments = argv(&[flag, "-c", "-o", "a.o", "a.c"]);
        assert!(
            CcInvocation::parse(&arguments).is_ok(),
            "{flag} should be admitted"
        );
    }
}

/// The `cc` crate probes drivers with `-?` to tell MSVC from gcc. That is a
/// question, not a compilation, and must not read as an unmodeled flag.
#[test]
fn the_msvc_probe_flag_reads_as_a_compiler_query() {
    let arguments = argv(&["-?"]);
    assert_eq!(
        CcInvocation::parse(&arguments).unwrap_err().kind(),
        "compiler-query"
    );
}

/// A prefix map rewrites paths inside the object. Normalizing its left side is
/// what lets two checkouts agree on the key, since the path being rewritten is
/// itself checkout-specific.
#[test]
fn prefix_map_sources_normalize_while_replacements_stay_verbatim() {
    let build = |name: &str| {
        let (workspace, target) = checkout(name);
        let flag = format!("-ffile-prefix-map={}=", text(&workspace));
        let arguments = argv(&[&flag, "-c", "-o", "out.o", "src/a.c"]);
        let invocation = CcInvocation::parse(&arguments).expect("admitted");
        let mut context = context(&workspace, &target);
        context.inputs = vec![CcActionInput {
            path: workspace.join("src/a.c"),
            digest: digest_of("source"),
        }];
        invocation.action(context).expect("action")
    };
    let one = build("one");
    let two = build("two");
    assert_eq!(one.digest, two.digest);
    let descriptor = String::from_utf8(one.bytes).expect("utf-8");
    assert!(
        descriptor.contains("-ffile-prefix-map=${workspace}="),
        "{descriptor}"
    );
}

/// A separate `--param` consumes its value rather than leaving it to be
/// mistaken for the source file.
#[test]
fn a_separate_param_value_is_not_mistaken_for_a_source() {
    let arguments = argv(&["--param", "ssp-buffer-size=4", "-c", "-o", "a.o", "a.c"]);
    let invocation = CcInvocation::parse(&arguments).expect("admitted");
    assert_eq!(invocation.source(), Path::new("a.c"));
}

/// `-I` is the glued include flag, and the lowercase `-i…` family is a
/// different set of flags entirely. Prefix-stripping the first must not
/// swallow the second, so each one still reaches the handler that knows
/// whether it names a search directory, a forced include, or a sysroot.
#[test]
fn lowercase_include_flags_are_not_swallowed_by_the_include_path_prefix() {
    let (workspace, target) = checkout("one");
    let sysroot = text(&workspace.join("sdk"));
    let arguments = argv(&[
        "-isystem",
        "vendor/include",
        "-iquote",
        "quoted",
        "-idirafter",
        "after",
        "-isysroot",
        &sysroot,
        "-include",
        "forced.h",
        "-imacros",
        "macros.h",
        "-c",
        "-o",
        "out.o",
        "src/a.c",
    ]);
    let invocation = CcInvocation::parse(&arguments).expect("admitted");

    // The source is still the source: a swallowed flag would have consumed it.
    assert_eq!(invocation.source(), Path::new("src/a.c"));
    assert_eq!(invocation.sysroot(), Some(workspace.join("sdk").as_path()));
    assert_eq!(
        invocation.include_dirs(),
        [
            PathBuf::from("vendor/include"),
            PathBuf::from("quoted"),
            PathBuf::from("after"),
        ]
    );
    // Forced includes are keyed but not required to exist beside the working
    // directory; the include chain decides where they come from.
    assert_eq!(invocation.required_inputs(), [PathBuf::from("src/a.c")]);

    // Each one is keyed under its own flag rather than as an include path.
    let mut context = context(&workspace, &target);
    context.inputs = vec![CcActionInput {
        path: workspace.join("src/a.c"),
        digest: digest_of("source"),
    }];
    let action = invocation.action(context).expect("action");
    let descriptor = String::from_utf8(action.bytes).expect("utf-8");
    for flag in [
        "-isystem=",
        "-iquote=",
        "-idirafter=",
        "-include=",
        "-imacros=",
    ] {
        assert!(
            descriptor.contains(flag),
            "{flag} missing from {descriptor}"
        );
    }
}

/// A flag that resolves against the machine's own CPU makes the object depend
/// on something the key cannot name, so another machine must not restore it.
#[test]
fn tuning_for_the_local_cpu_bypasses() {
    for flag in [
        "-march=native",
        "-mcpu=native",
        "-mtune=native",
        "-march=host",
        "-mcpu=native+crc",
        "-mcpu=Native",
    ] {
        let arguments = argv(&[flag, "-c", "-o", "a.o", "a.c"]);
        assert_eq!(
            CcInvocation::parse(&arguments).unwrap_err().kind(),
            "local-cpu-target",
            "{flag} should bypass"
        );
    }
    // A named architecture is ordinary key material.
    let arguments = argv(&["-march=armv8-a", "-mtune=generic", "-c", "-o", "a.o", "a.c"]);
    assert!(CcInvocation::parse(&arguments).is_ok());
}

/// A forced include is resolved through the include chain, not against the
/// working directory, so it must not be asserted as a required input: the
/// dependency list names it at whatever path it was actually found at.
#[test]
fn forced_includes_are_not_required_to_sit_beside_the_working_directory() {
    for flag in [
        &["-Iinc", "-include", "prefix.h"][..],
        &["-Iinc", "-imacros", "prefix.h"][..],
        &["-Iinc", "--include=prefix.h"][..],
    ] {
        let mut values = flag.to_vec();
        values.extend(["-c", "-o", "out.o", "src/a.c"]);
        let invocation = CcInvocation::parse(&argv(&values)).expect("admitted");
        assert_eq!(
            invocation.required_inputs(),
            [PathBuf::from("src/a.c")],
            "only the source is a required input for {flag:?}"
        );
    }
}

/// The forced header still enters the key, so two compilations that force
/// different headers cannot share an entry.
#[test]
fn forced_includes_still_enter_the_key() {
    let build = |header: &str| {
        let (workspace, target) = checkout("one");
        let invocation =
            CcInvocation::parse(&argv(&["-include", header, "-c", "-o", "out.o", "src/a.c"]))
                .expect("admitted");
        let mut context = context(&workspace, &target);
        context.inputs = vec![CcActionInput {
            path: workspace.join("src/a.c"),
            digest: digest_of("source"),
        }];
        invocation.action(context).expect("action").digest
    };
    assert_ne!(build("one.h"), build("two.h"));
}

/// Instruction-set selections and code-generation switches change the object
/// as a pure function of their text, so they are key material: a `-sys` crate
/// that compiles its SIMD kernels with `-mavx512f`, or turns off LTO for one
/// file, still caches. Selections that resolve against this machine's CPU are
/// a different case and keep bypassing.
#[test]
fn isa_and_codegen_switches_are_admitted_key_material() {
    for flag in [
        "-mavx512f",
        "-mavx512vl",
        "-mbmi2",
        "-mssse3",
        "-mpclmul",
        "-mvpclmulqdq",
        "-mxsave",
        "-fno-lto",
        "-fno-semantic-interposition",
        "-ftls-model=initial-exec",
        "-fsanitize-undefined-strip-path-components=-1",
        // What cc-rs adds when Cargo builds Rust with `-Zsanitizer=address`.
        "-fsanitize=address",
        "-fno-ipa-icf-variables",
        "-fno-sanitize=address",
    ] {
        let invocation = CcInvocation::parse(&argv(&[flag, "-c", "-o", "a.o", "a.c"]))
            .unwrap_or_else(|reason| panic!("{flag} should be admitted: {reason}"));
        assert!(
            invocation.arguments.contains(&Argument::Plain(flag.into())),
            "{flag} must enter the key"
        );
    }
    assert_eq!(
        CcInvocation::parse(&argv(&["-march=native", "-c", "-o", "a.o", "a.c"]))
            .unwrap_err()
            .kind(),
        "local-cpu-target"
    );
    // A list of functions to leave uninstrumented is a file the key does not
    // describe.
    assert_eq!(
        CcInvocation::parse(&argv(&[
            "-fsanitize-ignorelist=ignore.txt",
            "-c",
            "-o",
            "a.o",
            "a.c"
        ]))
        .unwrap_err()
        .kind(),
        "unknown-flag"
    );
}

/// `-o` is often relative to the compiler's working directory -- OpenSSL's
/// makefiles name every object that way -- and a path handed to the cache
/// agent has to mean the same file from the agent's own directory.
#[test]
fn the_object_is_addressed_absolutely_from_the_working_directory() {
    let relative = CcInvocation::parse(&argv(&[
        "-c",
        "-o",
        "ssl/./lib/../ssl_lib.o",
        "ssl/ssl_lib.c",
    ]))
    .unwrap();
    assert_eq!(
        relative.output_in(Path::new("/build/openssl")),
        PathBuf::from("/build/openssl/ssl/ssl_lib.o")
    );
    assert_eq!(
        relative.output(),
        Path::new("ssl/./lib/../ssl_lib.o"),
        "the spelling the key sees is the caller's"
    );

    let absolute = CcInvocation::parse(&argv(&["-c", "-o", "/out/a.o", "a.c"])).unwrap();
    assert_eq!(
        absolute.output_in(Path::new("/elsewhere")),
        PathBuf::from("/out/a.o")
    );
}

/// Preprocessed assembly compiles like C: the preprocessor reports the
/// includes it read, and the assembler is already part of the identity. Plain
/// assembly is not preprocessed, reports nothing, and stays out.
#[test]
fn preprocessed_assembly_is_admitted_and_plain_assembly_is_not() {
    let by_extension = CcInvocation::parse(&argv(&["-c", "-o", "a.o", "curve25519.S"])).unwrap();
    assert_eq!(by_extension.language(), CcLanguage::C);

    let explicit = CcInvocation::parse(&argv(&[
        "-x",
        "assembler-with-cpp",
        "-c",
        "-o",
        "a.o",
        "a.S",
    ]))
    .unwrap();
    assert_eq!(explicit.language(), CcLanguage::C);
    assert!(
        explicit
            .arguments
            .contains(&Argument::Plain("-xassembler-with-cpp".into())),
        "the explicit language enters the key"
    );

    for arguments in [
        vec!["-c", "-o", "a.o", "a.s"],
        vec!["-x", "assembler", "-c", "-o", "a.o", "a.S"],
    ] {
        assert_eq!(
            CcInvocation::parse(&argv(&arguments)).unwrap_err().kind(),
            "unsupported-language"
        );
    }
}

fn collect_file(path: &Path) -> CcDiscoveredInputs {
    CcDiscoveredInputs::collect(
        path.parent().unwrap(),
        BTreeSet::from([path.to_path_buf()]),
        BTreeSet::new(),
        &mbx_cache_core::NoFileDigestCache,
    )
    .unwrap()
}

#[test]
fn assembler_input_directives_bypass_assembly_and_inline_assembly() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("a.S");
    let assembly = CcInvocation::parse(&argv(&["-c", "-o", "a.o", "a.S"])).unwrap();
    for directive in [".include", ".INCBIN", ".SInclude"] {
        std::fs::write(&source, format!("{directive} \"constants.inc\"\n")).unwrap();
        assert_eq!(
            assembly
                .validate_discovered_inputs(&collect_file(&source))
                .unwrap_err()
                .kind(),
            "assembler-input-directive",
            "{directive} must bypass"
        );
    }

    let c = CcInvocation::parse(&argv(&["-c", "-o", "a.o", "a.c"])).unwrap();
    std::fs::write(&source, r#"__asm__(".incbin \"blob\"");"#).unwrap();
    assert_eq!(
        c.validate_discovered_inputs(&collect_file(&source))
            .unwrap_err()
            .kind(),
        "assembler-input-directive"
    );
    let preprocess = CcInvocation::parse(&argv(&["-E", "-o", "a.i", "a.c"])).unwrap();
    preprocess
        .validate_discovered_inputs(&collect_file(&source))
        .expect("preprocessing assembles nothing");
}

/// The input scan reads files, so a definition has to be refused by itself,
/// without its value reaching the message.
#[test]
fn a_definition_that_names_an_assembler_input_is_refused() {
    let error = CcInvocation::parse(&argv(&[
        r#"-DEMBED=".incbin \"secret\"""#,
        "-c",
        "-o",
        "a.o",
        "a.c",
    ]))
    .unwrap_err();
    assert_eq!(error.kind(), "assembler-input-directive");
    assert!(
        error.to_string().ends_with("definition of EMBED"),
        "{error}"
    );
    CcInvocation::parse(&argv(&["-DGET=opts.include()", "-c", "-o", "a.o", "a.c"])).unwrap();

    // `-E` writes the directive out as text, wherever it stands.
    let define = r#"-DEMBED=".incbin \"secret\"""#;
    for arguments in [
        ["-E", define, "-o", "a.i", "a.c"],
        [define, "-E", "-o", "a.i", "a.c"],
    ] {
        CcInvocation::parse(&argv(&arguments)).unwrap();
    }
}

/// A release that did not look at C left records with no word on it, and a
/// record speaks only for the contents it was made from.
#[test]
fn a_prediction_rescans_contents_it_does_not_vouch_for() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("a.c");
    let invocation = CcInvocation::parse(&argv(&["-c", "-o", "a.o", "a.c"])).unwrap();
    let mut earlier = header_heavy_prediction();
    assert_eq!(earlier.assembler_scanned, None);

    std::fs::write(&source, "int a;").unwrap();
    let clean = collect_file(&source);
    earlier
        .confirm_assembler_inputs(&invocation, &clean)
        .unwrap();
    assert!(earlier.assembler_scanned.is_some());

    // Contents already vouched for are not read again.
    std::fs::remove_file(&source).unwrap();
    earlier
        .confirm_assembler_inputs(&invocation, &clean)
        .unwrap();

    std::fs::write(&source, r#"__asm__(".incbin \"blob\"");"#).unwrap();
    let embeds = collect_file(&source);
    for mut prediction in [header_heavy_prediction(), earlier] {
        assert_eq!(
            prediction
                .confirm_assembler_inputs(&invocation, &embeds)
                .unwrap_err()
                .kind(),
            "assembler-input-directive"
        );
    }
}

/// A pass is recorded against the digests taken earlier, so it must not come
/// from other contents that happened to be there when the scan ran.
#[test]
fn a_scan_of_other_contents_vouches_for_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("a.c");
    let invocation = CcInvocation::parse(&argv(&["-c", "-o", "a.o", "a.c"])).unwrap();
    std::fs::write(&source, r#"__asm__(".incbin \"blob\"");"#).unwrap();
    let embeds = collect_file(&source);
    std::fs::write(&source, "int a;").unwrap();
    let mut prediction = header_heavy_prediction();
    assert!(matches!(
        prediction.confirm_assembler_inputs(&invocation, &embeds),
        Err(CcBypassReason::InputChanged(path)) if path == source
    ));
    assert_eq!(prediction.assembler_scanned, None);
}

#[test]
fn debug_dialects_and_levels_have_distinct_action_keys() {
    let mut keys = BTreeSet::new();
    for flag in [
        "-g0", "-gfull", "-ggdb", "-ggdb0", "-ggdb1", "-ggdb2", "-ggdb3",
    ] {
        let (workspace, target) = checkout("debug");
        let invocation = CcInvocation::parse(&argv(&[flag, "-c", "-o", "out.o", "src/a.c"]))
            .expect("object-only debug option should be admitted");
        let mut context = context(&workspace, &target);
        context.inputs.push(CcActionInput {
            path: workspace.join("src/a.c"),
            digest: digest_of("source"),
        });
        let action = invocation.action(context).unwrap();
        assert!(
            keys.insert(action.digest.hash),
            "{flag} must remain in the key"
        );
    }
    for flag in ["-ggdb4", "-gfull-extra", "-gmodules", "-gsplit-dwarf"] {
        assert!(CcInvocation::parse(&argv(&[flag, "-c", "-o", "out.o", "src/a.c"])).is_err());
    }
}

#[test]
fn preprocessing_requires_a_named_output_and_unambiguous_dependencies() {
    for flags in [
        vec!["-E", "main.c"],
        vec!["-E", "main.c", "-o", "-"],
        vec!["-E", "main.c", "-o", "main.i", "-MD"],
        vec!["-E", "main.c", "-o", "main.i", "-MMD"],
        vec!["-E", "main.c", "-o", "main.i", "-MD", "-MF", "-"],
        vec!["-E", "-x", "c", "/", "-o", "main.i", "-MD", "-MF", "main.d"],
    ] {
        assert!(CcInvocation::parse(&argv(&flags)).is_err(), "{flags:?}");
    }
    let invocation = CcInvocation::parse(&argv(&[
        "-E", "main.c", "-o", "main.i", "-MD", "-MF", "main.d",
    ]))
    .unwrap();
    assert!(invocation.is_preprocessing());
    assert_eq!(invocation.output(), Path::new("main.i"));
    assert_eq!(
        invocation.caller_depfile().unwrap().path,
        Path::new("main.d")
    );
}

#[test]
fn preprocessor_keys_retain_checkout_and_argument_spellings() {
    let (first, first_target) = checkout("first");
    let (second, second_target) = checkout("second");
    let invocation = CcInvocation::parse(&argv(&["-E", "main.c", "-o", "main.i"])).unwrap();
    let digest = invocation
        .invocation_digest(&context(&first, &first_target))
        .unwrap();
    assert_ne!(
        digest,
        invocation
            .invocation_digest(&context(&second, &second_target))
            .unwrap()
    );
    let spelled = CcInvocation::parse(&argv(&["-E", "./main.c", "-o", "main.i"])).unwrap();
    assert_ne!(
        digest,
        spelled
            .invocation_digest(&context(&first, &first_target))
            .unwrap()
    );
    let compiled = CcInvocation::parse(&argv(&["-c", "main.c", "-o", "main.i"])).unwrap();
    assert_ne!(
        digest,
        compiled
            .invocation_digest(&context(&first, &first_target))
            .unwrap()
    );
}

#[test]
fn preprocessing_dependency_targets_follow_the_driver_family() {
    let arguments = argv(&[
        "-E",
        "src/main.c",
        "-o",
        "result.i",
        "-MD",
        "-MF",
        "result.d",
    ]);
    for (family, expected) in [
        (CcCompilerFamily::Gcc, "main.o"),
        (CcCompilerFamily::Clang, "result.i"),
    ] {
        let invocation = CcInvocation::parse_for(&arguments, family).unwrap();
        assert_eq!(
            invocation.caller_depfile().unwrap().targets[0].name,
            expected
        );
        let mut explicit = arguments.clone();
        explicit.extend(argv(&["-MT", "custom"]));
        let invocation = CcInvocation::parse_for(&explicit, family).unwrap();
        assert_eq!(
            invocation.caller_depfile().unwrap().targets[0].name,
            "custom"
        );
    }
}

#[cfg(unix)]
#[test]
fn active_developer_roots_cover_beta_and_renamed_xcode() {
    for selected in [
        "/Applications/Xcode-beta.app",
        "/Applications/Xcode-beta.app/Contents/Developer",
        "/opt/toolchains/Xcode-custom.app",
    ] {
        let roots = developer_directory_roots(PathBuf::from(selected));
        let root = if selected.ends_with(".app") {
            PathBuf::from(selected).join("Contents/Developer")
        } else {
            PathBuf::from(selected)
        };
        let sdk = root.join("Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk/SDKSettings.json");
        assert!(roots.iter().any(|root| sdk.starts_with(root)));
        assert!(
            !roots
                .iter()
                .any(|root| Path::new("/Applications/Other.app/private.h").starts_with(root))
        );
    }
    assert!(developer_directory_roots(PathBuf::from("relative")).is_empty());
    assert!(developer_directory_roots(PathBuf::from("/")).is_empty());
}

#[cfg(unix)]
#[test]
fn active_developer_roots_include_resolved_symlinks() {
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().join("developer");
    std::fs::create_dir(&real).unwrap();
    let alias = directory.path().join("selected");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let roots = developer_directory_roots(alias.clone());
    assert!(roots.contains(&alias));
    assert!(roots.contains(&std::fs::canonicalize(real).unwrap()));
}

#[test]
fn msvc_identity_distinguishes_target_architectures() {
    let for_arch = |x64: &str, arm64: &str| {
        msvc_identity(&format!(
            "mbx_msc_ver 1938\nmbx_msc_full_ver 193833135\nmbx_msc_build 0\nmbx_clang __clang__\nmbx_x64 {x64}\nmbx_arm64 {arm64}\n"
        ))
        .unwrap()
    };
    assert_ne!(for_arch("1", "_M_ARM64"), for_arch("_M_X64", "1"));
}

/// A checkout whose `-I` directories hold the given headers.
fn include_checkout(headers: &[(&str, &str)]) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/a.c"), "#include <one.h>\n").unwrap();
    for (directory, name) in headers {
        let path = root.path().join(directory).join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }
    root
}

fn include_keys(root: &Path, order: &[&str]) -> (CacheDigest, CacheDigest) {
    include_keys_with(root, order, None)
}

fn include_keys_with(
    root: &Path,
    order: &[&str],
    recorded: Option<bool>,
) -> (CacheDigest, CacheDigest) {
    let mut arguments = vec!["-O0", "-c", "-o", "out.o"];
    let flags = order
        .iter()
        .flat_map(|directory| ["-I", directory])
        .collect::<Vec<_>>();
    arguments.extend(flags);
    arguments.push("src/a.c");
    let invocation = CcInvocation::parse(&argv(&arguments)).expect("admitted");
    let target = root.join("target");
    let mut context = context(root, &target);
    context.search_order_dependent = recorded;
    context.search_order_operands = recorded.map(|_| Vec::new());
    context.inputs.push(CcActionInput {
        path: root.join("src/a.c"),
        digest: digest_of("source"),
    });
    let invocation_digest = invocation.invocation_digest(&context).unwrap();
    (
        invocation.action(context).unwrap().digest,
        invocation_digest,
    )
}

#[test]
fn include_directories_in_a_different_order_share_a_key_when_no_header_is_in_two() {
    // A generator that gathers its include directories in a hash set emits
    // them in a new order every run.
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h"), ("c", "sub/three.h")]);
    let first = include_keys(root.path(), &["a", "b", "c"]);
    assert_eq!(first, include_keys(root.path(), &["c", "a", "b"]));
    assert_eq!(first, include_keys(root.path(), &["b", "c", "a"]));
}

#[test]
fn include_directory_order_stays_in_the_key_when_a_header_is_in_two() {
    let root = include_checkout(&[("a", "shared.h"), ("b", "shared.h")]);
    std::fs::write(root.path().join("src/a.c"), "#include <shared.h>\n").unwrap();
    let (forward, _) = include_keys(root.path(), &["a", "b"]);
    let (reverse, _) = include_keys(root.path(), &["b", "a"]);
    assert_ne!(forward, reverse);
}

#[test]
fn a_header_appearing_in_a_second_directory_changes_the_key() {
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h")]);
    let (before, _) = include_keys(root.path(), &["b", "a"]);
    std::fs::write(root.path().join("b/one.h"), "").unwrap();
    let (after, _) = include_keys(root.path(), &["b", "a"]);
    assert_ne!(before, after);
    assert_ne!(after, include_keys(root.path(), &["a", "b"]).0);
}

#[test]
fn prediction_identity_ignores_include_order_even_when_headers_collide() {
    // The prediction only names files to look at; the action key still
    // separates the two orders.
    let root = include_checkout(&[("a", "shared.h"), ("b", "shared.h")]);
    let (_, forward) = include_keys(root.path(), &["a", "b"]);
    let (_, reverse) = include_keys(root.path(), &["b", "a"]);
    assert_eq!(forward, reverse);
}

#[test]
fn only_a_run_of_consecutive_include_flags_is_reordered() {
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h")]);
    let build = |arguments: &[&str]| {
        let invocation = CcInvocation::parse(&argv(arguments)).unwrap();
        let mut context = context(root.path(), &root.path().join("target"));
        context.inputs.push(CcActionInput {
            path: root.path().join("src/a.c"),
            digest: digest_of("source"),
        });
        invocation.action(context).unwrap().digest
    };
    let base = ["-c", "-o", "out.o"];
    let split = |first: &str, second: &str| {
        let mut arguments = base.to_vec();
        arguments.extend(["-I", first, "-DX=1", "-I", second, "src/a.c"]);
        build(&arguments)
    };
    assert_ne!(split("a", "b"), split("b", "a"));
}

fn order_is_shared(root: &Path) -> bool {
    include_keys(root, &["a", "b"]).0 == include_keys(root, &["b", "a"]).0
}

#[test]
fn any_file_extension_counts_as_a_possible_include_target() {
    let root = include_checkout(&[("a", "config.cuh"), ("b", "config.cuh")]);
    std::fs::write(root.path().join("src/a.c"), "#include <config.cuh>\n").unwrap();
    assert!(!order_is_shared(root.path()));
}

#[test]
fn names_differing_only_in_letter_case_keep_the_order() {
    let root = include_checkout(&[("a", "Foo.h"), ("b", "foo.h")]);
    std::fs::write(root.path().join("src/a.c"), "#include <foo.h>\n").unwrap();
    assert!(!order_is_shared(root.path()));
}

#[cfg(unix)]
#[test]
fn a_symlinked_directory_keeps_the_order() {
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h"), ("real", "x.h")]);
    std::os::unix::fs::symlink(root.path().join("real"), root.path().join("a/sub")).unwrap();
    assert!(!order_is_shared(root.path()));
}

#[test]
fn headers_that_read_the_search_order_keep_it() {
    for line in [
        "#include_next <two.h>\n",
        "#  include <../config.h>\n",
        "#include \"../missing.h\"\n",
        "#include\\\n<../config.h>\n",
        "#if __has_include_next(<two.h>)\n#endif\n",
        "#define H \"../config.h\"\n#include H\n",
        "#/**/include <../config.h>\n",
        "/* note */ #include /* x */ <../config.h>\n",
        "#include MACRO // \"x.h\"\n",
        "const char *m = \"/*\";\n#include_next <two.h>\n",
        "// see a/*.h\n#include_next <two.h>\n",
        "int x; /*\n*/ int y;\n#include_next <two.h>\n",
        "#include /*\n*/ <../config.h>\n",
        "#include <sub//../../config.h>\n",
        "#include /* \"x.h\" */ MACRO\n",
    ] {
        let root = include_checkout(&[("a", "one.h"), ("b", "two.h")]);
        std::fs::write(root.path().join("src/a.c"), line).unwrap();
        assert!(!order_is_shared(root.path()), "{line}");
    }
    // A quoted parent include that resolves beside its includer never reaches
    // the search path.
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h"), ("", "near.h")]);
    std::fs::write(root.path().join("src/a.c"), "#include \"../near.h\"\n").unwrap();
    assert!(order_is_shared(root.path()));
}

#[test]
fn a_collision_that_appears_later_changes_the_key_even_for_the_sorted_order() {
    // A prediction recorded under `-I b -I a` names `b/foo.data`; once
    // `a/foo.data` exists the sorted order must not reuse that key.
    let root = include_checkout(&[("a", "one.h"), ("b", "foo.data")]);
    std::fs::write(root.path().join("src/a.c"), "#include <foo.data>\n").unwrap();
    let before = include_keys(root.path(), &["a", "b"]).0;
    assert_eq!(before, include_keys(root.path(), &["b", "a"]).0);
    std::fs::write(root.path().join("a/foo.data"), "other").unwrap();
    assert_ne!(before, include_keys(root.path(), &["a", "b"]).0);
}

#[test]
fn a_recorded_search_order_answer_replaces_the_header_scan() {
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h")]);
    let shared = |recorded| {
        include_keys_with(root.path(), &["a", "b"], recorded).0
            == include_keys_with(root.path(), &["b", "a"], recorded).0
    };
    assert!(shared(None));
    assert!(shared(Some(false)));
    assert!(!shared(Some(true)));
    // The scan is skipped when an answer is recorded.
    std::fs::write(root.path().join("src/a.c"), "#include_next <two.h>\n").unwrap();
    assert!(!shared(None));
    assert!(shared(Some(false)));
}

#[test]
fn a_prediction_records_whether_headers_read_the_search_order() {
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h")]);
    let record = |text: &str| {
        std::fs::write(root.path().join("src/a.c"), text).unwrap();
        let invocation = CcInvocation::parse(&argv(&[
            "-c", "-o", "out.o", "-I", "a", "-I", "b", "src/a.c",
        ]))
        .expect("admitted");
        let mut context = context(root.path(), &root.path().join("target"));
        context.inputs.push(CcActionInput {
            path: root.path().join("src/a.c"),
            digest: digest_of("source"),
        });
        invocation
            .prediction(&context, 0)
            .unwrap()
            .search_order_dependent
    };
    assert_eq!(record("int x;\n"), Some(false));
    assert_eq!(record("#include_next <two.h>\n"), Some(true));
}

#[test]
fn a_fresh_predictions_search_order_answer_keys_the_action_as_a_scan_would() {
    // Publishing lends the prediction's answer to the action so the headers
    // are read once. The key must be the one a second scan would have built,
    // whatever the headers say and whichever order the directories come in.
    for (headers, source) in [
        (&[("a", "one.h"), ("b", "two.h")][..], "int x;\n"),
        (
            &[("a", "one.h"), ("b", "two.h")][..],
            "#include_next <two.h>\n",
        ),
        (
            &[("a", "shared.h"), ("b", "shared.h")][..],
            "#include <shared.h>\n",
        ),
        (
            &[("a", "shared.h"), ("b", "shared.h")][..],
            "#include <one.h>\n",
        ),
    ] {
        let root = include_checkout(headers);
        std::fs::write(root.path().join("src/a.c"), source).unwrap();
        for order in [["a", "b"], ["b", "a"]] {
            let mut arguments = vec!["-c", "-o", "out.o"];
            arguments.extend(order.iter().flat_map(|directory| ["-I", *directory]));
            arguments.push("src/a.c");
            let invocation = CcInvocation::parse(&argv(&arguments)).expect("admitted");
            let mut context = context(root.path(), &root.path().join("target"));
            context.inputs.push(CcActionInput {
                path: root.path().join("src/a.c"),
                digest: digest_of(source),
            });
            let scanned = invocation.action(context.clone()).unwrap().digest;
            let prediction = invocation.prediction(&context, 0).unwrap();
            assert!(prediction.search_order_dependent.is_some(), "{source}");
            prediction.lend_search_order_to(&mut context);
            assert_eq!(
                invocation.action(context).unwrap().digest,
                scanned,
                "{source} with {order:?}"
            );
        }
    }
}

#[test]
fn a_recorded_answer_is_dropped_when_the_scanned_files_change() {
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h")]);
    let header = root.path().join("a/one.h");
    let digest = |path: &Path| CacheDigest::blake3(&std::fs::read(path).unwrap());
    let invocation = CcInvocation::parse(&argv(&[
        "-c", "-o", "out.o", "-I", "a", "-I", "b", "src/a.c",
    ]))
    .expect("admitted");
    let mut context = context(root.path(), &root.path().join("target"));
    for path in [root.path().join("src/a.c"), header.clone()] {
        context.inputs.push(CcActionInput {
            digest: digest(&path),
            path,
        });
    }
    let prediction = invocation.prediction(&context, 0).unwrap();
    let discover = |prediction: &CcInputPrediction| {
        prediction
            .discover(
                root.path(),
                &context.path_mappings,
                &mbx_cache_core::NoFileDigestCache,
            )
            .unwrap()
            .search_order_dependent
    };
    assert_eq!(discover(&prediction), Some(false));
    std::fs::write(&header, "#include_next <two.h>\n").unwrap();
    assert_eq!(discover(&prediction), None);
}

#[test]
fn orders_that_differ_across_mapped_roots_share_a_key() {
    // `workspace` sorts after `target` once normalized, though `include` sorts
    // before `target/generated` as spelled.
    let root = include_checkout(&[("include", "one.h"), ("target/generated", "two.h")]);
    assert_eq!(
        include_keys(root.path(), &["include", "target/generated"]).0,
        include_keys(root.path(), &["target/generated", "include"]).0
    );
}

/// A checkout whose `-I` directories both hold `shared.h`, included by the
/// source as `operand`.
fn shadowed_checkout(operand: &str) -> tempfile::TempDir {
    let root = include_checkout(&[("a", "shared.h"), ("b", "shared.h"), ("b", "two.h")]);
    std::fs::write(root.path().join("src/a.c"), format!("#include {operand}\n")).unwrap();
    root
}

#[test]
fn a_name_in_two_directories_blocks_sharing_only_when_a_header_asks_for_it() {
    // Nothing includes `shared.h`, so no order can find the wrong copy.
    let root = shadowed_checkout("<two.h>");
    assert!(order_is_shared(root.path()));
    // Something does, and the first directory searched decides which one.
    for operand in [
        "<shared.h>",
        "<./SHARED.h>",
        "\"shared.h\"",
        "<sub/../shared.h>",
    ] {
        let root = shadowed_checkout(operand);
        assert!(!order_is_shared(root.path()), "{operand}");
    }
    // Other spellings of the directive look the name up the same way.
    for directive in [
        "#import <shared.h>",
        "%:include <shared.h>",
        "# import \"shared.h\"",
        "??=include <shared.h>",
    ] {
        let root = shadowed_checkout("<two.h>");
        std::fs::write(root.path().join("src/a.c"), format!("{directive}\n")).unwrap();
        assert!(!order_is_shared(root.path()), "{directive}");
    }
}

#[test]
fn a_forced_include_of_a_shadowed_name_keeps_the_order() {
    let root = shadowed_checkout("<two.h>");
    let key = |forced: &str, order: [&str; 2]| {
        let invocation = CcInvocation::parse(&argv(&[
            "-c", "-o", "out.o", "-I", order[0], "-I", order[1], forced, "shared.h", "src/a.c",
        ]))
        .expect("admitted");
        let mut context = context(root.path(), &root.path().join("target"));
        context.inputs.push(CcActionInput {
            path: root.path().join("src/a.c"),
            digest: digest_of("source"),
        });
        invocation.action(context).unwrap().digest
    };
    for forced in ["-include", "-imacros"] {
        assert_ne!(key(forced, ["a", "b"]), key(forced, ["b", "a"]), "{forced}");
    }
}

#[test]
fn a_forced_include_through_a_parent_directory_keeps_the_order() {
    // No listed directory shows `src/../x.h`, so only the order can decide it.
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h")]);
    let key = |order: [&str; 2]| {
        let invocation = CcInvocation::parse(&argv(&[
            "-c",
            "-o",
            "out.o",
            "-I",
            order[0],
            "-I",
            order[1],
            "-include",
            "src/../x.h",
            "src/a.c",
        ]))
        .expect("admitted");
        let mut context = context(root.path(), &root.path().join("target"));
        context.inputs.push(CcActionInput {
            path: root.path().join("src/a.c"),
            digest: digest_of("source"),
        });
        invocation.action(context).unwrap().digest
    };
    assert_ne!(key(["a", "b"]), key(["b", "a"]));
}

#[test]
fn a_recorded_dependence_is_trusted_without_reading_headers() {
    // A header that is gone cannot be scanned, and a scan would answer
    // "dependent"; the recorded `false` with no operands shares the order, so
    // the two answers differ only if the recorded one was used.
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h")]);
    let key = |recorded: bool| {
        let invocation = CcInvocation::parse(&argv(&[
            "-c", "-o", "out.o", "-I", "a", "-I", "b", "src/a.c",
        ]))
        .expect("admitted");
        let mut context = context(root.path(), &root.path().join("target"));
        for (name, content) in [("src/a.c", "source"), ("gone.h", "gone")] {
            context.inputs.push(CcActionInput {
                path: root.path().join(name),
                digest: digest_of(content),
            });
        }
        context.search_order_dependent = Some(recorded);
        context.search_order_operands = (!recorded).then(Vec::new);
        invocation.action(context).unwrap().digest
    };
    assert_ne!(key(true), key(false));
}

#[test]
fn a_quoted_include_beside_its_includer_ignores_a_shadowed_name() {
    // `src/shared.h` is found beside `src/a.c` before any `-I` directory.
    let root = shadowed_checkout("\"shared.h\"");
    std::fs::write(root.path().join("src/shared.h"), "").unwrap();
    assert!(order_is_shared(root.path()));
    // An angle-bracket include never looks there.
    std::fs::write(root.path().join("src/a.c"), "#include <shared.h>\n").unwrap();
    assert!(!order_is_shared(root.path()));
}

#[test]
fn a_prediction_records_the_operands_it_scanned() {
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h")]);
    std::fs::write(
        root.path().join("src/a.c"),
        "#include <One.h>\n#include \"./sub//x.h\"\n",
    )
    .unwrap();
    let invocation = CcInvocation::parse(&argv(&[
        "-c", "-o", "out.o", "-I", "a", "-I", "b", "src/a.c",
    ]))
    .expect("admitted");
    let mut context = context(root.path(), &root.path().join("target"));
    context.inputs.push(CcActionInput {
        path: root.path().join("src/a.c"),
        digest: digest_of("source"),
    });
    let prediction = invocation.prediction(&context, 0).unwrap();
    assert_eq!(
        prediction.search_order_operands,
        Some(vec!["one.h".to_string(), "sub/x.h".to_string()])
    );
}

#[cfg(unix)]
#[test]
fn include_next_in_a_system_header_does_not_keep_the_order() {
    // `/usr/include` headers are found after every `-I` directory, so their
    // `#include_next` never walks through the permuted ones.
    let system = Path::new("/usr/include/limits.h");
    if !system.is_file() {
        return;
    }
    let root = include_checkout(&[("a", "one.h"), ("b", "two.h")]);
    let invocation = CcInvocation::parse(&argv(&[
        "-c", "-o", "out.o", "-I", "a", "-I", "b", "src/a.c",
    ]))
    .expect("admitted");
    let mut context = context(root.path(), &root.path().join("target"));
    for path in [root.path().join("src/a.c"), system.to_path_buf()] {
        context.inputs.push(CcActionInput {
            path,
            digest: digest_of("input"),
        });
    }
    let prediction = invocation.prediction(&context, 0).unwrap();
    assert_eq!(prediction.search_order_dependent, Some(false));
}

#[cfg(windows)]
#[test]
fn msvc_include_variables_name_the_directories_cl_searches() {
    let (workspace, _) = checkout("one");
    let environment = environment_inputs_for(
        |name| match name {
            "INCLUDE" => Some("first;;second;".into()),
            "EXTERNAL_INCLUDE" => Some("external".into()),
            _ => None,
        },
        None,
        CcCompilerFamily::Msvc,
    )
    .unwrap();
    assert_eq!(environment["EXTERNAL_INCLUDE"], Some("external".into()));
    assert_eq!(
        msvc_search_directories(&environment, &workspace),
        ["first", "second", "external"].map(|name| workspace.join(name))
    );

    let unset = environment_inputs_for(|_| None, None, CcCompilerFamily::Msvc).unwrap();
    assert!(!unset.contains_key("EXTERNAL_INCLUDE"));
    assert!(msvc_search_directories(&unset, &workspace).is_empty());
}

#[test]
fn target_options_leave_out_the_values_of_other_options() {
    let options = |arguments: &[&str]| {
        let arguments = arguments.iter().map(OsString::from).collect::<Vec<_>>();
        CcInvocation::parse(&arguments)
            .unwrap()
            .target_options()
            .to_vec()
    };
    assert!(options(&["-c", "a.c", "-o", "-main.o", "-D", "-m32"]).is_empty());
    assert_eq!(
        options(&[
            "-target",
            "a",
            "-m32",
            "--target=b",
            "-arch",
            "arm64",
            "-mavx2",
            "-c",
            "a.c",
            "-o",
            "a.o",
        ]),
        [
            "--target=a",
            "-m32",
            "--target=b",
            "-arch",
            "arm64",
            "-mavx2"
        ]
    );
}

#[test]
fn configuration_files_obey_the_refusals_of_the_command_line() {
    let check = |options: &[&str]| {
        let options = options
            .iter()
            .map(|&option| option.into())
            .collect::<Vec<_>>();
        CcInvocation::check_configuration(&options)
    };
    for options in [
        &["-fplugin=/opt/p.so"][..],
        &["-fpass-plugin=/opt/p.so"],
        &["--unknown", "-Xclang", "-load", "-Xclang", "/opt/p.so"],
        &["-include-pch", "a.pch"],
        &["-fprofile-use=/a.profdata"],
        &["--coverage"],
        &["-gsplit-dwarf"],
        &["-save-temps"],
        &["-mcpu=native"],
        &["-DBUILT=__DATE__"],
        &["-D", "DATA=.incbin \"a.bin\""],
        &["-Xlinker", "-D", "-fplugin=/opt/p.so"],
        &["--unknown", "-o", "-mcpu=native"],
    ] {
        assert!(check(options).is_err(), "{options:?}");
    }
    // What distributions write, and values that only look like such options.
    for options in [
        &["--gcc-triple=x86_64-redhat-linux"][..],
        &[
            "--rtlib=compiler-rt",
            "--unwindlib=libunwind",
            "-fuse-ld=lld",
        ],
        &["-isysroot", "/Library/SDKs/MacOSX.sdk", "-L/opt/lib"],
        &["-Wl,-z,relro", "-Xlinker", "--as-needed"],
        &["-include", "/usr/include/fortify.h", "@common.cfg"],
        &["-Xlinker", "--coverage", "-DVALUE=-march=native"],
    ] {
        check(options).unwrap_or_else(|error| panic!("{options:?}: {error}"));
    }
}

/// The driver looks for these beneath a sysroot, so their names say nothing
/// about where a header that shadows another would appear.
#[test]
fn include_directories_relative_to_the_sysroot_are_reported() {
    let relative_in = |family, environment: &BTreeMap<String, Option<String>>, options: &[&str]| {
        let arguments = options
            .iter()
            .chain(&["-c", "src/a.c", "-o", "a.o"])
            .map(OsString::from)
            .collect::<Vec<_>>();
        CcInvocation::parse(&arguments)
            .unwrap()
            .sysroot_relative_dir(family, environment)
    };
    let relative = |options: &[&str]| {
        let found = relative_in(CcCompilerFamily::Gcc, &BTreeMap::new(), options);
        // Only GCC gives `$SYSROOT` a meaning.
        let literal = options.iter().any(|option| option.contains("$SYSROOT"));
        for family in [CcCompilerFamily::Clang, CcCompilerFamily::AppleClang] {
            assert_eq!(
                relative_in(family, &BTreeMap::new(), options),
                found.clone().filter(|_| !literal),
                "{family:?} {options:?}"
            );
        }
        found
    };

    for directory in ["=/include", "=include", "$SYSROOT/include"] {
        let expected = Some(PathBuf::from(directory));
        assert_eq!(relative(&[&format!("-I{directory}")]), expected);
        for flag in ["-I", "-isystem", "-iquote", "-idirafter"] {
            assert_eq!(relative(&["-Ib", flag, directory]), expected, "{flag}");
        }
    }
    assert_eq!(relative(&["-Ia=b", "-I./=/a", "-isysroot", "/sdk"]), None);
    // A file is never looked for there.
    assert_eq!(relative(&["-include", "=/a.h"]), None);

    let listed = std::env::join_paths(["late", "=/a"]).unwrap();
    let listed = Some(listed.into_string().unwrap());
    // GCC takes the variable's entries literally.
    for (family, name, expected) in [
        (CcCompilerFamily::Clang, "CPATH", Some("=/a")),
        (CcCompilerFamily::AppleClang, "CPATH", Some("=/a")),
        (CcCompilerFamily::Gcc, "CPATH", None),
        (CcCompilerFamily::Clang, "C_INCLUDE_PATH", None),
    ] {
        let environment = BTreeMap::from([(name.to_string(), listed.clone())]);
        assert_eq!(
            relative_in(family, &environment, &[]),
            expected.map(PathBuf::from),
            "{family:?} {name}"
        );
    }
    #[cfg(windows)]
    {
        let environment = BTreeMap::from([("CPATH".to_string(), listed)]);
        let found = relative_in(CcCompilerFamily::Msvc, &environment, &["-I=/a"]);
        assert_eq!(found, None);
    }
}

#[test]
fn fp_contract_flag_is_admitted_and_distinguishes_modes_in_key() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("src.c");
    std::fs::write(
        &source,
        "double fma_test(double a, double b, double c) { return a * b + c; }\n",
    )
    .unwrap();
    let digest = CacheDigest::blake3_file(&source).unwrap();
    let modes = [
        None,
        Some("off"),
        Some("on"),
        Some("fast"),
        Some("fast-honor-pragmas"),
    ];
    let mut keys = BTreeSet::new();
    for mode in modes {
        let mut arguments = argv(&["-c", "src.c", "-o", "out.o"]);
        if let Some(mode) = mode {
            arguments.push(format!("-ffp-contract={mode}").into());
        }
        let invocation = CcInvocation::parse(&arguments)
            .unwrap_or_else(|err| panic!("mode {mode:?} should be admitted: {err}"));
        let mut context = context(root.path(), &root.path().join("target"));
        context.inputs.push(CcActionInput {
            path: source.clone(),
            digest: digest.clone(),
        });
        let key = invocation.action(context).unwrap().digest.hash;
        assert!(keys.insert(key), "duplicate cache key for mode {mode:?}");
    }
    assert_eq!(keys.len(), modes.len());
}
