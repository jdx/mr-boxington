#!/usr/bin/env bats

setup() {
  load "test_helper/common_setup"
  _common_setup

  unset CARGO_TARGET_DIR MBX_INCREMENTAL CARGO_INCREMENTAL CI
  unset CC CXX HOST_CC HOST_CXX TARGET_CC TARGET_CXX MBX_REAL_CC MBX_REAL_CXX
  export MBX_CACHE_DIR="$BATS_TEST_TMPDIR/store"
  export RUNS="$BATS_TEST_TMPDIR/runs"

  command -v cc >/dev/null && command -v ar >/dev/null || skip "no C toolchain"

  mkdir -p checkout/src
  cat >checkout/Cargo.toml <<'EOT'
[package]
name = "app"
version = "0.1.0"
edition = "2021"
EOT
  cat >checkout/src/main.rs <<'EOT'
extern "C" {
    fn toy() -> i32;
}

fn main() {
    println!("{}", unsafe { toy() });
}
EOT
  # Like ort-sys: fill a directory in the user cache and link from there.
  cat >checkout/build.rs <<'EOT'
use std::{env, fs, io::Write, path::PathBuf, process::Command};

fn main() {
    let runs = env::var("RUNS").unwrap();
    let mut log = fs::OpenOptions::new().create(true).append(true).open(runs).unwrap();
    writeln!(log, "run").unwrap();
    let dir = PathBuf::from(env::var("HOME").unwrap()).join(".cache/toy");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("toy.c"), "int toy(void) { return 7; }\n").unwrap();
    for (tool, args) in [("cc", &["-c", "toy.c", "-o", "toy.o"][..]), ("ar", &["rcs", "libtoyc.a", "toy.o"][..])] {
        assert!(Command::new(tool).args(args).current_dir(&dir).status().unwrap().success());
    }
    println!("cargo:rerun-if-env-changed=TOY_FORCE");
    println!("cargo:rustc-link-search=native={}", dir.display());
    println!("cargo:rustc-link-lib=static=toyc");
}
EOT
  (cd checkout && cargo generate-lockfile --offline)
}

# Build a fresh copy of the checkout against the shared store.
build_copy() {
  cp -R checkout "$1"
  (cd "$1" && "$MBX_BIN" build)
}

@test "a build script run is replayed only while its external link directory exists" {
  run build_copy first
  assert_success

  run build_copy second
  assert_success
  assert_equal "$(wc -l <"$RUNS" | tr -d ' ')" 1

  rm -rf "$HOME/.cache/toy"
  run build_copy third
  assert_success
  assert_equal "$(wc -l <"$RUNS" | tr -d ' ')" 2
  assert_file_exist "$HOME/.cache/toy/libtoyc.a"

  run build_copy fourth
  assert_success
  assert_equal "$(wc -l <"$RUNS" | tr -d ' ')" 2
}

@test "a directory the script never creates does not prevent replay" {
  sed -i.bak 's|println!("cargo:rerun-if-env-changed=TOY_FORCE");|&\n    println!("  cargo:rustc-link-search=native={}/absent", dir.display());|' checkout/build.rs
  rm checkout/build.rs.bak

  run build_copy first
  assert_success
  run build_copy second
  assert_success
  assert_equal "$(wc -l <"$RUNS" | tr -d ' ')" 1
}
