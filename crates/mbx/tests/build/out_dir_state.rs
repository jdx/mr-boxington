//! Incremental state of a program that reads its build script's output: it
//! survives the script writing something else, and never hides what it wrote.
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

/// rustc does not track what `.incbin` reads. However the program names the
/// file, a new one must reach the binary.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn a_file_only_the_assembler_reads_is_never_stale() {
    for (case, path, directive, generated) in [
        ("out_dir", r#"concat!(env!("OUT_DIR"), "/blob")"#, "", ""),
        (
            "variable",
            r#"env!("BLOB")"#,
            r#"println!("cargo:rustc-env=BLOB={}", out.join("blob").display());"#,
            "",
        ),
        (
            "generated",
            "blob_path!()",
            "",
            r#"format!("macro_rules! blob_path {{ () => {{ {:?} }} }}\n", out.join("blob"))"#,
        ),
        // A zero byte does not make a file anything but source to rustc.
        (
            "generated beside a zero byte",
            "blob_path!()",
            "",
            r#"format!("pub const ZERO: &[u8] = b\"\0\";\nmacro_rules! blob_path {{ () => {{ {:?} }} }}\n", out.join("blob"))"#,
        ),
    ] {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let project = project.path();
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"embeds\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let generated = if generated.is_empty() {
            "String::new()"
        } else {
            generated
        };
        std::fs::write(
            project.join("build.rs"),
            format!(
                "fn main() {{\n\
                 println!(\"cargo:rerun-if-changed=blob.txt\");\n\
                 let out = std::path::PathBuf::from(std::env::var(\"OUT_DIR\").unwrap());\n\
                 std::fs::copy(\"blob.txt\", out.join(\"blob\")).unwrap();\n\
                 std::fs::write(out.join(\"generated.rs\"), {generated}).unwrap();\n\
                 {directive}\n}}\n"
            ),
        )
        .unwrap();
        let edit = |edit: u32, blob: &str| {
            std::fs::write(project.join("blob.txt"), blob).unwrap();
            std::fs::write(
                project.join("src/main.rs"),
                format!(
                    "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n\
                     mod embedded {{\n\
                     core::arch::global_asm!(\".pushsection .rodata\", \".globl embedded_blob\", \
                     \"embedded_blob:\", concat!(\".incbin \\\"\", {path}, \"\\\"\"), \".popsection\");\n\
                     extern \"C\" {{ static embedded_blob: u8; }}\n\
                     pub fn value() -> char {{ unsafe {{ embedded_blob as char }} }}\n}}\n\
                     fn main() {{ println!(\"{{}}{edit}\", embedded::value()); }}\n"
                ),
            )
            .unwrap();
        };
        edit(0, "a");
        generate_lockfile(project);
        for (index, blob) in ["a", "a", "b"].into_iter().enumerate() {
            edit(index as u32, blob);
            build_with(
                project,
                store.path(),
                &reports.path().join(format!("{index}.json")),
                &[],
            );
            assert_eq!(run(project, "embeds"), format!("{blob}{index}"), "{case}");
        }
    }
}
