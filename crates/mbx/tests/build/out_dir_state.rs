//! Incremental state of a program that reads its build script's output: it
//! survives the script writing something else, and never hides what it wrote.
#[cfg(target_os = "linux")]
use super::shared_state::fresh_runner;
use super::shared_state::reused_objects;
use super::*;

/// A program whose build script copies `version.txt` to `version.res`, which
/// no source reads, and generates a module with a warning in it.
fn write_versioned_program(directory: &Path) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"versioned\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("build.rs"),
        r#"use std::{env, fs, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-changed=version.txt");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(out.join("generated.rs"), "pub const BASE: u32 = 7;\nfn unused_generated() {}\n").unwrap();
    fs::copy("version.txt", out.join("version.res")).unwrap();
}
"#,
    )
    .unwrap();
    std::fs::write(directory.join("version.txt"), "1").unwrap();
    std::fs::write(
        directory.join("src/unedited.rs"),
        "#[inline(never)]\npub fn value() -> u32 { 7 }\n",
    )
    .unwrap();
    edit_program(directory, 0);
    generate_lockfile(directory);
}

fn edit_program(directory: &Path, value: u32) {
    std::fs::write(
        directory.join("src/main.rs"),
        format!(
            "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\nmod unedited;\n\
             fn main() {{ println!(\"{{}}\", BASE + unedited::value() + {value}); }}\n"
        ),
    )
    .unwrap();
}

fn run(project: &Path, name: &str) -> String {
    let binary = format!("target/debug/{name}{}", std::env::consts::EXE_SUFFIX);
    let output = Command::new(project.join(binary))
        .output()
        .expect("the built binary should run");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn a_program_keeps_its_state_when_its_build_script_writes_something_else() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = project.path();
    let build = |name: &str| {
        let report = reports.path().join(format!("{name}.json"));
        build_with(project, store.path(), &report, &[])
    };
    write_versioned_program(project);
    // Assembly that reads no file does not cost the program its state.
    std::fs::write(
        project.join("src/unedited.rs"),
        "#[inline(never)]\npub fn value() -> u32 {\n    \
         unsafe { std::arch::asm!(\"nop\") };\n    7\n}\n",
    )
    .unwrap();
    let (_, stderr) = build("first");
    // The generated file is shown where Cargo put it, not in the shared copy.
    assert!(stderr.contains("unused_generated"), "{stderr}");
    assert!(!stderr.contains("out_dirs"), "{stderr}");
    assert!(!stderr.contains("out-dirs"), "{stderr}");
    assert_eq!(run(project, "versioned"), "14");

    edit_program(project, 1);
    build("edit");
    assert_eq!(run(project, "versioned"), "15");
    assert!(reused_objects(store.path(), "versioned") > 0);

    edit_program(project, 2);
    std::fs::write(project.join("version.txt"), "2").unwrap();
    build("commit");
    assert_eq!(run(project, "versioned"), "16");
    assert!(
        reused_objects(store.path(), "versioned") > 0,
        "rustc discarded the state of a program whose build script wrote another file"
    );
}

/// The same program restores in a second checkout whose generated tree is the
/// same.
#[test]
fn a_program_reading_out_dir_still_hits_in_another_checkout() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let checkouts = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    for (index, checkout) in checkouts.iter().enumerate() {
        write_versioned_program(checkout.path());
        let (stats, stderr) = build_with(
            checkout.path(),
            store.path(),
            &reports.path().join(format!("{index}.json")),
            &[],
        );
        if index == 1 && cfg!(target_os = "linux") {
            assert_eq!(count(&stats, "misses"), 0, "{stats}\n{stderr}");
        }
        assert!(!stderr.contains("out_dirs"), "{stderr}");
        assert_eq!(run(checkout.path(), "versioned"), "14");
    }
}

/// A `harness = false` test is a program too, though Cargo names no crate type
/// for it.
#[test]
fn a_test_without_a_harness_keeps_its_state_too() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = project.path();
    write_versioned_program(project);
    std::fs::create_dir_all(project.join("tests")).unwrap();
    std::fs::rename(project.join("src"), project.join("tests/plain")).unwrap();
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/lib.rs"), "").unwrap();
    let mut manifest = std::fs::read_to_string(project.join("Cargo.toml")).unwrap();
    manifest.push_str("\n[[test]]\nname = \"plain\"\nharness = false\n");
    std::fs::write(project.join("Cargo.toml"), manifest).unwrap();
    for version in ["1", "2"] {
        std::fs::write(project.join("version.txt"), version).unwrap();
        let main = project.join("tests/plain/main.rs");
        let mut text = std::fs::read_to_string(&main).unwrap();
        text.push_str(&format!("#[used] static EDIT{version}: u32 = {version};\n"));
        std::fs::write(&main, text).unwrap();
        cargo_with(
            project,
            store.path(),
            &reports.path().join(format!("{version}.json")),
            &["test", "--offline", "--test", "plain"],
            &[],
        );
    }
    assert!(reused_objects(store.path(), "plain") > 0);
}

/// Where a program finds the file its assembly includes, and who writes the
/// assembly.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
struct Embedded {
    case: &'static str,
    /// What the build script does with `blob`, the path of the file, and
    /// `generated`, the source it writes to `OUT_DIR`.
    script: &'static str,
    /// The path, as the program spells it.
    path: &'static str,
    /// Whether the program calls a dependency's macro instead of holding the
    /// assembly itself.
    from_dependency: bool,
    /// How the program brings in the file that may spell the path.
    module: &'static str,
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
const MODULE: &str = "#[macro_use] mod blob_path;";

/// rustc does not track what `.incbin` reads. However the program names the
/// file, a new one must reach the binary.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn a_file_only_the_assembler_reads_is_never_stale() {
    let cases = [
        Embedded {
            case: "OUT_DIR",
            script: "",
            path: r#"concat!(env!("OUT_DIR"), "/blob")"#,
            from_dependency: true,
            module: MODULE,
        },
        Embedded {
            case: "a variable",
            script: r#"println!("cargo:rustc-env=BLOB={blob}");"#,
            path: r#"env!("BLOB")"#,
            from_dependency: true,
            module: MODULE,
        },
        Embedded {
            case: "a generated file",
            script: r#"generated = format!("macro_rules! blob_path {{ () => {{ {blob:?} }} }}\n");"#,
            path: "blob_path!()",
            from_dependency: true,
            module: MODULE,
        },
        Embedded {
            // A zero byte does not make a file anything but source to rustc.
            case: "a generated file with a zero byte",
            script: r#"generated = format!("pub const ZERO: &[u8] = b\"\0\";\nmacro_rules! blob_path {{ () => {{ {blob:?} }} }}\n");"#,
            path: "blob_path!()",
            from_dependency: true,
            module: MODULE,
        },
        Embedded {
            case: "a source file",
            script: r#"std::fs::write("src/blob_path.rs", format!("macro_rules! blob_path {{ () => {{ {blob:?} }} }}\n")).unwrap();"#,
            path: "blob_path!()",
            from_dependency: true,
            module: MODULE,
        },
        Embedded {
            case: "pieces",
            script: r#"let (start, end) = blob.split_at(blob.len() - "/out/blob".len() - 8);
                generated = format!("macro_rules! blob_path {{ () => {{ concat!({start:?}, {end:?}) }} }}\n");"#,
            path: "blob_path!()",
            from_dependency: false,
            module: MODULE,
        },
        Embedded {
            case: "an included file",
            script: r#"std::fs::write("src/blob_path.inc", format!("macro_rules! blob_path {{ () => {{ {blob:?} }} }}\n")).unwrap();"#,
            path: "blob_path!()",
            from_dependency: true,
            module: r#"include!("blob_path.inc");"#,
        },
        Embedded {
            case: "a module elsewhere",
            script: r#"std::fs::write("shared/blob_path.rs", format!("macro_rules! blob_path {{ () => {{ {blob:?} }} }}\n")).unwrap();"#,
            path: "blob_path!()",
            from_dependency: true,
            module: r#"#[macro_use] #[path = "../shared/blob_path.rs"] mod blob_path;"#,
        },
        Embedded {
            case: "a linked module",
            script: r#"std::fs::write("shared/blob_path.rs", format!("macro_rules! blob_path {{ () => {{ {blob:?} }} }}\n")).unwrap();"#,
            path: "blob_path!()",
            from_dependency: true,
            module: "#[macro_use] mod linked;",
        },
    ];
    // Side by side, since each is a series of builds of its own.
    let stale: Vec<_> = std::thread::scope(|scope| {
        let checks: Vec<_> = cases
            .iter()
            .map(|embedded| scope.spawn(|| stale_builds(embedded)))
            .collect();
        checks
            .into_iter()
            .flat_map(|check| check.join().unwrap())
            .collect()
    });
    assert!(stale.is_empty(), "the old file was embedded: {stale:?}");
}

/// Builds the program after each change to the file, and returns what those
/// printed that did not hold the new one.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn stale_builds(embedded: &Embedded) -> Vec<(&'static str, String)> {
    let Embedded {
        script,
        path,
        from_dependency,
        module,
        ..
    } = embedded;
    let mut stale = Vec::new();
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = project.path();
    let write = |name: &str, text: &str| {
        let path = project.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "Cargo.toml",
        "[package]\nname = \"embeds\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nembed = { path = \"embed\" }\n",
    );
    write(
        "embed/Cargo.toml",
        "[package]\nname = \"embed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let embed = r#"macro_rules! embed { ($path:expr) => {
    core::arch::global_asm!(
        ".pushsection .rodata", ".globl embedded_blob", "embedded_blob:",
        concat!(".incbin \"", $path, "\""), ".popsection"
    );
} }
"#;
    write("embed/src/lib.rs", &format!("#[macro_export]\n{embed}"));
    write(
        "build.rs",
        &format!(
            "#![allow(unused)]\nfn main() {{\n\
                 println!(\"cargo:rerun-if-changed=blob.txt\");\n\
                 let out = std::path::PathBuf::from(std::env::var(\"OUT_DIR\").unwrap());\n\
                 std::fs::copy(\"blob.txt\", out.join(\"blob\")).unwrap();\n\
                 let blob = out.join(\"blob\").display().to_string();\n\
                 let mut generated = String::new();\n{script}\n\
                 std::fs::write(out.join(\"generated.rs\"), generated).unwrap();\n}}\n"
        ),
    );
    write("src/blob_path.rs", "");
    write("shared/blob_path.rs", "");
    std::os::unix::fs::symlink("../shared/blob_path.rs", project.join("src/linked.rs")).unwrap();
    let (own, call) = if *from_dependency {
        ("", "embed::embed!")
    } else {
        (embed, "embed!")
    };
    let edit = |edit: usize, blob: &str| {
        write("blob.txt", blob);
        write(
            "src/main.rs",
            &format!(
                "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n\
                     {module}\n{own}\
                     mod embedded {{\n{call}({path});\n\
                     extern \"C\" {{ static embedded_blob: u8; }}\n\
                     pub fn value() -> char {{ unsafe {{ embedded_blob as char }} }}\n}}\n\
                     fn main() {{ println!(\"{{}}{edit}\", embedded::value()); }}\n"
            ),
        );
    };
    edit(0, "a");
    generate_lockfile(project);
    let ci = [("MBX_SHARED_INCREMENTAL", "1"), ("CARGO_INCREMENTAL", "0")];
    // The last two builds run where only the cache was restored, so the
    // state they start from is what an earlier result carried.
    for (index, (blob, settings)) in [
        ("a", &[][..]),
        ("a", &[]),
        ("b", &[]),
        ("c", &ci),
        ("d", &ci),
    ]
    .into_iter()
    .enumerate()
    {
        edit(index, blob);
        if !settings.is_empty() {
            fresh_runner(project, store.path());
        }
        build_with(
            project,
            store.path(),
            &reports.path().join(format!("{index}.json")),
            settings,
        );
        let printed = run(project, "embeds");
        if printed != format!("{blob}{index}") {
            stale.push((embedded.case, printed));
        }
    }
    stale
}

/// A program can start assembling the file in a build that has state from
/// before and no dep-info to say what the program is compiled from. Neither
/// that build nor the next may embed an old file, also when linking failed in
/// between, which rustc does after it has finished the state.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn a_file_the_assembler_starts_to_read_is_never_stale() {
    let shared = [("MBX_SHARED_INCREMENTAL", "1"), ("CARGO_INCREMENTAL", "0")];
    let clean = ("clean", "a", "-");
    let links = [clean, ("asm", "b", "b"), ("asm", "c", "c")];
    let fails = [clean, ("asm", "b", ""), ("asm", "c", "c")];
    let mut stale = Vec::new();
    for (case, steps, settings, only_cache) in [
        ("local state", links, &[][..], false),
        ("carried state", links, &shared, true),
        ("a failed link", fails, &[], false),
    ] {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let project = project.path();
        let write = |name: &str, text: &str| std::fs::write(project.join(name), text).unwrap();
        std::fs::create_dir_all(project.join("src")).unwrap();
        write(
            "Cargo.toml",
            "[package]\nname = \"starts\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "build.rs",
            r#"fn main() {
    println!("cargo:rerun-if-changed=blob.txt");
    println!("cargo:rerun-if-changed=mode.txt");
    let blob = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("blob");
    std::fs::copy("blob.txt", &blob).unwrap();
    std::fs::write(blob.with_file_name("generated.rs"), "").unwrap();
    let part = if std::fs::read_to_string("mode.txt").unwrap() == "clean" {
        "pub fn value() -> char { '-' }".to_string()
    } else {
        format!(
            "core::arch::global_asm!(\".pushsection .rodata\", \".globl embedded_blob\", \
             \"embedded_blob:\", \".incbin \\\"{}\\\"\", \".popsection\");
             extern \"C\" {{ static embedded_blob: u8; }}
             pub fn value() -> char {{ unsafe {{ embedded_blob as char }} }}",
            blob.display()
        )
    };
    std::fs::write("src/part.inc", part).unwrap();
}
"#,
        );
        for (index, (mode, blob, expected)) in steps.into_iter().enumerate() {
            write("mode.txt", mode);
            write("blob.txt", blob);
            let missing = if expected.is_empty() {
                "extern \"C\" { fn nowhere_to_be_found(); }\n\
                 #[used] static MISSING: unsafe extern \"C\" fn() = nowhere_to_be_found;\n"
            } else {
                ""
            };
            write(
                "src/main.rs",
                &format!(
                    "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n\
                     mod part {{ include!(\"part.inc\"); }}\n{missing}\
                     fn main() {{ println!(\"{{}}{index}\", part::value()); }}\n"
                ),
            );
            if index == 0 {
                generate_lockfile(project);
            } else if only_cache {
                fresh_runner(project, store.path());
            } else {
                wipe_target(project);
            }
            let report = reports.path().join(format!("{index}.json"));
            if expected.is_empty() {
                let output = isolated_cargo_command(
                    mbx_command(),
                    project,
                    store.path(),
                    &report,
                    &["build", "--offline"],
                    settings,
                )
                .output()
                .unwrap();
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(!output.status.success());
                assert!(stderr.contains("nowhere_to_be_found"), "{stderr}");
                continue;
            }
            build_with(project, store.path(), &report, settings);
            let printed = run(project, "starts");
            if printed != format!("{expected}{index}") {
                stale.push((case, printed));
            }
        }
    }
    assert!(stale.is_empty(), "the old file was embedded: {stale:?}");
}

/// rustc does not track a file the assembler reads, so state would keep what
/// it held. Cargo compiles without state here, and so has to mbx, whichever
/// file asks for the assembly and whichever names the file.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn a_crate_that_assembles_a_file_keeps_no_state() {
    let symbol = "extern \"C\" { static embedded_blob: u8; }\n\
                  pub fn value() -> char { unsafe { embedded_blob as char } }\n";
    let text = |path: &str| {
        format!(
            ".pushsection .rodata\\n.globl embedded_blob\\nembedded_blob:\\n\
             .incbin \\\"{path}\\\"\\n.popsection"
        )
    };
    let local: &[(&str, &str)] = &[];
    let carried: &[(&str, &str)] = &[("CI", "true")];
    let mut stale = Vec::new();
    std::thread::scope(|scope| {
        let mut cases = Vec::new();
        for (kind, crate_type) in [
            ("in source", ""),
            ("in a text file", ""),
            ("in source", "cdylib"),
            ("in a text file", "cdylib"),
        ] {
            for (mode, settings) in [("local", local), ("carried", carried)] {
                let text = &text;
                cases.push(scope.spawn(move || {
                    let store = tempfile::tempdir().unwrap();
                    let project = tempfile::tempdir().unwrap();
                    let reports = tempfile::tempdir().unwrap();
                    let project = project.path();
                    let write =
                        |name: &str, text: &str| std::fs::write(project.join(name), text).unwrap();
                    std::fs::create_dir_all(project.join("src")).unwrap();
                    std::fs::create_dir_all(project.join("asm")).unwrap();
                    let library = if crate_type.is_empty() {
                        String::new()
                    } else {
                        format!("[lib]\ncrate-type = [\"{crate_type}\", \"rlib\"]\n")
                    };
                    write(
                        "Cargo.toml",
                        &format!(
                            "[package]\nname = \"assembles\"\nversion = \"0.1.0\"\n\
                             edition = \"2021\"\n{library}"
                        ),
                    );
                    write(
                        "build.rs",
                        "fn main() {\n    println!(\"cargo:rerun-if-changed=blob.txt\");\n    \
                         std::fs::copy(\"blob.txt\", \"asm/blob\").unwrap();\n}\n",
                    );
                    let blob = project.join("asm/blob").display().to_string();
                    let assembly = if kind == "in a text file" {
                        write(
                            "asm/blob.s",
                            &text(&blob).replace("\\n", "\n").replace("\\\"", "\""),
                        );
                        "core::arch::global_asm!(include_str!(\"../asm/blob.s\"));".to_owned()
                    } else {
                        format!("core::arch::global_asm!(\"{}\");", text(&blob))
                    };
                    let mut printed = Vec::new();
                    for (index, contents) in ["a", "b", "c", "d"].into_iter().enumerate() {
                        write("blob.txt", contents);
                        // Of its own, so that the edit leaves its object alone.
                        write("src/embedded.rs", &format!("{assembly}\n{symbol}"));
                        let main = if crate_type.is_empty() {
                            format!(
                                "mod embedded;\nfn main() {{ \
                                 println!(\"{{}}{index}\", embedded::value()); }}\n"
                            )
                        } else {
                            write(
                                "src/lib.rs",
                                &format!(
                                    "mod embedded;\npub use embedded::value;\n\
                                     pub const EDIT: usize = {index};\n"
                                ),
                            );
                            "fn main() { println!(\"{}{}\", assembles::value(), \
                             assembles::EDIT); }\n"
                                .to_owned()
                        };
                        write("src/main.rs", &main);
                        if index == 0 {
                            generate_lockfile(project);
                        } else if mode == "carried" {
                            fresh_runner(project, store.path());
                        }
                        let mut environment = vec![("CARGO_INCREMENTAL", "0")];
                        environment.extend(settings);
                        build_with(
                            project,
                            store.path(),
                            &reports.path().join(format!("{index}.json")),
                            &environment,
                        );
                        printed.push(run(project, "assembles"));
                    }
                    (kind, crate_type, mode, printed)
                }));
            }
        }
        for case in cases {
            let (kind, crate_type, mode, printed) = case.join().unwrap();
            if printed != ["a0", "b1", "c2", "d3"] {
                stale.push((kind, crate_type, mode, printed));
            }
        }
    });
    assert!(stale.is_empty(), "{stale:#?}");
}

/// The cache key cannot name a file that rustc does not report, so going back
/// to earlier source must not restore what the file held then, in this target
/// directory or in a new one. Other crates are still cached.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn a_crate_that_assembles_a_file_is_not_cached() {
    let cases = [("warm", false), ("fresh", true)];
    std::thread::scope(|scope| {
        for (case, fresh) in cases {
            scope.spawn(move || {
                let store = tempfile::tempdir().unwrap();
                let project = tempfile::tempdir().unwrap();
                let reports = tempfile::tempdir().unwrap();
                let project = project.path();
                let write = |name: &str, text: &str| {
                    let path = project.join(name);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, text).unwrap();
                };
                write(
                    "Cargo.toml",
                    "[package]\nname = \"embeds\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                     [dependencies]\nplain = { path = \"plain\" }\n",
                );
                write(
                    "plain/Cargo.toml",
                    "[package]\nname = \"plain\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                );
                write("plain/src/lib.rs", "pub fn plain() {}\n");
                write(
                    "src/embedded.rs",
                    &format!(
                        "core::arch::global_asm!(\".pushsection .rodata\", \
                         \".globl embedded_blob\", \"embedded_blob:\", \
                         \".incbin \\\"{}\\\"\", \".popsection\");\n\
                         extern \"C\" {{ static embedded_blob: u8; }}\n\
                         pub fn value() -> char {{ unsafe {{ embedded_blob as char }} }}\n",
                        project.join("blob").display()
                    ),
                );
                for (index, (blob, edit)) in [("a", 1), ("b", 2), ("c", 1)].into_iter().enumerate()
                {
                    write("blob", blob);
                    write(
                        "src/main.rs",
                        &format!(
                            "mod embedded;\nfn main() {{ plain::plain(); \
                             println!(\"{{}}{edit}\", embedded::value()); }}\n"
                        ),
                    );
                    if index == 0 {
                        generate_lockfile(project);
                    } else if fresh {
                        fresh_runner(project, store.path());
                    }
                    let log = reports.path().join(format!("{index}.tsv"));
                    let (stats, stderr) = build_with(
                        project,
                        store.path(),
                        &reports.path().join(format!("{index}.json")),
                        &[
                            ("CARGO_INCREMENTAL", "0"),
                            ("MBX_BYPASS_LOG", log.to_str().unwrap()),
                        ],
                    );
                    let log = std::fs::read_to_string(log).unwrap_or_default();
                    assert_eq!(log.matches("assembled-file\t").count(), 1, "{case}: {log}");
                    assert_eq!(run(project, "embeds"), format!("{blob}{edit}"), "{case}");
                    assert!(!stderr.contains("not stored"), "{case}: {stderr}");
                    // Only `plain` is restored, where there is no copy of it.
                    let hits = u64::from(fresh && index > 0);
                    assert_eq!(count(&stats, "hits"), hits, "{case}: {stats}");
                }
            });
        }
    });
}

/// A crate that starts to assemble a file is compiled without the state it had,
/// which must not wait there for it to stop.
#[test]
fn a_crate_that_starts_to_assemble_a_file_loses_its_state() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let source = project.path().join("src/lib.rs");
    let plain = std::fs::read_to_string(&source).unwrap();
    let state = |prefix: &str, name: &str| {
        std::fs::write(&source, format!("{prefix}{plain}")).unwrap();
        build_with(
            project.path(),
            store.path(),
            &reports.path().join(name),
            &[("CARGO_INCREMENTAL", "0")],
        );
        find_files(&store.path().join("incremental"), |path| {
            file_name_is(path, |name| name == "dep-graph.bin")
        })
        .len()
    };
    assert_eq!(state("", "before.json"), 1);
    let assembles = "// `.incbin`\ncore::arch::global_asm!(\"\");\n";
    assert_eq!(state(assembles, "after.json"), 0);
}

/// A field named `include` is not the directive of that name, so inline assembly
/// elsewhere in the crate costs it neither its state nor the cache.
#[test]
fn a_crate_with_a_field_named_include_keeps_its_state() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let write = |name: &str, text: &str| {
        std::fs::write(project.path().join("src").join(name), text).unwrap();
    };
    write(
        "config.rs",
        "pub struct Config { pub include: bool }\n\
         pub fn included(config: &Config) -> u8 { if config.include { 1 } else { 0 } }\n",
    );
    let source = project.path().join("src/lib.rs");
    let plain = std::fs::read_to_string(&source).unwrap();
    for edit in 0..2 {
        write(
            "lib.rs",
            &format!(
                "{plain}\npub mod config;\npub const EDIT: u8 = {edit};\n\
                 pub fn nop() {{ unsafe {{ core::arch::asm!(\"nop\") }} }}\n"
            ),
        );
        let log = reports.path().join(format!("{edit}.tsv"));
        let (stats, _) = build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{edit}.json")),
            &[
                ("CARGO_INCREMENTAL", "0"),
                ("MBX_BYPASS_LOG", log.to_str().unwrap()),
            ],
        );
        let log = std::fs::read_to_string(log).unwrap_or_default();
        assert!(!log.contains("assembled-file"), "{log}");
        assert_eq!(
            count(&stats, "private_state_existing_compilations"),
            edit,
            "the edit starts from the first build's state: {stats}"
        );
    }
}

/// State that such a crate does not use cannot make its result wrong, so the
/// build goes on and names what has to be removed.
#[cfg(unix)]
#[test]
fn unused_state_that_cannot_be_removed_is_warned_about() {
    use std::os::unix::fs::PermissionsExt as _;

    // Permissions do not stop root.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let build = |name: &str| {
        build_with(
            project.path(),
            store.path(),
            &reports.path().join(name),
            &[("CARGO_INCREMENTAL", "0")],
        )
        .1
    };
    build("before.json");
    let graphs = find_files(&store.path().join("incremental"), |path| {
        file_name_is(path, |name| name == "dep-graph.bin")
    });
    let [graph] = graphs.as_slice() else {
        panic!("one unit should have state: {graphs:?}");
    };
    // The directory that holds the session.
    let holder = graph.ancestors().nth(2).unwrap();
    let writable = std::fs::metadata(holder).unwrap().permissions();
    std::fs::set_permissions(holder, std::fs::Permissions::from_mode(0o555)).unwrap();

    let source = project.path().join("src/lib.rs");
    let plain = std::fs::read_to_string(&source).unwrap();
    std::fs::write(
        &source,
        format!("// `.incbin`\ncore::arch::global_asm!(\"\");\n{plain}"),
    )
    .unwrap();
    let stderr = build("after.json");
    std::fs::set_permissions(holder, writable).unwrap();
    assert!(
        stderr.contains("mbx[warning]: incremental state that may hide a changed file was kept"),
        "{stderr}"
    );
}
