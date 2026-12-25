#!/usr/bin/env bats

setup() {
  load "test_helper/common_setup"
  local developer_home="$HOME"
  export RUSTUP_HOME="${RUSTUP_HOME:-$developer_home/.rustup}"
  export CARGO_HOME="${CARGO_HOME:-$developer_home/.cargo}"
  _common_setup

  # MBX_CACHE_LINKS above all: two cases here state what an unconfigured
  # machine does, and an inherited value would answer for it -- a leftover
  # 1 hiding a regression in the default, a leftover 0 failing the counts.
  unset CARGO_TARGET_DIR MBX_INCREMENTAL CARGO_INCREMENTAL CI MBX_CACHE_LINKS
  export MBX_CACHE_DIR="$BATS_TEST_TMPDIR/store"

  export PROJECT="$BATS_TEST_TMPDIR/project"
  mkdir -p "$PROJECT/src"
  # Debug info is what makes a macOS link unportable, and rustc records it by
  # default in the test profile. Turning it off is what the predicate asks for,
  # and keeps this test the same on both platforms.
  cat >"$PROJECT/Cargo.toml" <<'EOF'
[package]
name = "native-fixture"
version = "0.1.0"
edition = "2021"

[profile.test]
debug = false
EOF
  cat >"$PROJECT/src/lib.rs" <<'EOF'
pub fn double(value: u32) -> u32 {
    value * 2
}

#[test]
fn doubles() {
    assert_eq!(double(21), 42);
}
EOF

  run cargo generate-lockfile --offline --manifest-path "$PROJECT/Cargo.toml"
  assert_success
}

# The unit's test binary, which has no extension to match on. Cargo links it
# into `deps/` before 1.100 and into `build/native_fixture/<hash>/out/` from
# 1.100.
test_binary() {
  find "$1/debug/deps" "$1/debug/build" -type f -name 'native_fixture-*' ! -name '*.d' 2>/dev/null | head -1
}

# MBX_VERIFY turns carried incremental state off, and a result stored with it
# has a key of its own. A test that verifies what an earlier build stored
# turns it off for all its builds, or on a CI runner, where it is on by
# default, the verifying build would find nothing to check.
without_carried_state() {
  export MBX_SHARED_INCREMENTAL=0
}

@test "a remapped Linux test restores every split DWARF object" {
  [[ "$(uname -s)" == Linux ]] || skip "Linux split DWARF"
  [[ "$(cargo --version | cut -d. -f2)" -ge 100 ]] || skip "requires per-unit Cargo output directories"
  without_carried_state
  export CARGO_PROFILE_TEST_DEBUG=line-tables-only
  export CARGO_PROFILE_TEST_SPLIT_DEBUGINFO=unpacked
  export RUSTC_BOOTSTRAP=1
  local first="$BATS_TEST_TMPDIR/first" second="$BATS_TEST_TMPDIR/second" target
  local third="$BATS_TEST_TMPDIR/third" object blob
  for target in "$first" "$second" "$third"; do
    if [[ "$target" == "$third" ]]; then
      object=$(find "$second/debug" -name '*.rcgu.dwo' -type f -print -quit)
      blob=$(find "$MBX_CACHE_DIR/actions/cas" -type f -exec cmp -s "$object" {} \; -print -quit)
      mv "$blob" "$BATS_TEST_TMPDIR/withheld"
    fi
    run env CARGO_TARGET_DIR="$target" \
      RUSTFLAGS="-Zunstable-options --remap-path-scope=all --remap-path-prefix=$target=/cargo/build-dir" \
      MBX_STATS_REPORT="$target.json" \
      "$MBX_BIN" test --lib --offline --manifest-path "$PROJECT/Cargo.toml"
    assert_success
    assert_output --partial "1 passed"
    (cd "$target" && find debug -name '*.rcgu.dwo' -type f -exec sha256sum {} + | sort) >"$target.objects"
  done
  run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$second.json"
  assert_success
  run grep -E '"hits"[[:space:]]*:[[:space:]]*0' "$third.json"
  assert_success
  [ -s "$first.objects" ]
  run cmp "$first.objects" "$second.objects"
  assert_success
  run cmp "$first.objects" "$third.objects"
  assert_success

  # Editing in place in a directory that already has restored `.rcgu.dwo` files
  # clears stale sidecars and publishes the new result for another target dir.
  printf '\npub fn edited_helper() -> u32 { 7 }\n' >>"$PROJECT/src/lib.rs"
  run env CARGO_TARGET_DIR="$second" \
    MBX_LEARNED_INCREMENTAL=0 \
    RUSTFLAGS="-Zunstable-options --remap-path-scope=all --remap-path-prefix=$second=/cargo/build-dir" \
    MBX_STATS_REPORT="$second-edited.json" \
    "$MBX_BIN" test --lib --offline --manifest-path "$PROJECT/Cargo.toml"
  assert_success
  assert_output --partial "1 passed"
  local fourth="$BATS_TEST_TMPDIR/fourth"
  run env CARGO_TARGET_DIR="$fourth" \
    MBX_LEARNED_INCREMENTAL=0 \
    RUSTFLAGS="-Zunstable-options --remap-path-scope=all --remap-path-prefix=$fourth=/cargo/build-dir" \
    MBX_STATS_REPORT="$fourth.json" \
    "$MBX_BIN" test --lib --offline --manifest-path "$PROJECT/Cargo.toml"
  assert_success
  assert_output --partial "1 passed"
  run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$fourth.json"
  assert_success
}

@test "a linked test binary restores into a distinct target directory" {
  local first_target="$BATS_TEST_TMPDIR/first-target"
  local second_target="$BATS_TEST_TMPDIR/second-target"
  local cold_report="$BATS_TEST_TMPDIR/cold.json"
  local warm_report="$BATS_TEST_TMPDIR/warm.json"

  run env \
    CARGO_TARGET_DIR="$first_target" \
    MBX_CACHE_LINKS=1 \
    MBX_STATS_REPORT="$cold_report" \
    "$MBX_BIN" test --offline --no-run --manifest-path "$PROJECT/Cargo.toml"
  assert_success
  run grep -E '"hits"[[:space:]]*:[[:space:]]*0' "$cold_report"
  assert_success

  run env \
    CARGO_TARGET_DIR="$second_target" \
    MBX_CACHE_LINKS=1 \
    MBX_STATS_REPORT="$warm_report" \
    "$MBX_BIN" test --offline --no-run --manifest-path "$PROJECT/Cargo.toml"
  assert_success
  # Two hits, not merely one: the library and the linked test binary. A host
  # whose linker mbx cannot identify bypasses the link and still restores the
  # library, so a laxer assertion would pass while the feature did nothing.
  run grep -E '"hits"[[:space:]]*:[[:space:]]*[2-9]' "$warm_report"
  assert_success
  # And it bypassed nothing beyond the probes cargo always makes.
  run grep -E '"(other|unsupported-crate-type|unportable-native-link)"' "$warm_report"
  assert_failure

  local first second
  first="$(test_binary "$first_target")"
  second="$(test_binary "$second_target")"
  assert_file_exists "$first"
  assert_file_exists "$second"

  # Byte-identical, still executable, and it still runs: a restored program
  # that cannot be executed would be a cache hit worth nothing.
  run cmp "$first" "$second"
  assert_success
  assert_file_executable "$second"
  run "$second"
  assert_success
}

@test "a bypassed link replaces the test binary an earlier build restored" {
  [[ "$(uname -s)" == Linux ]] || skip "a Linux linker override"
  local first="$BATS_TEST_TMPDIR/first" second="$BATS_TEST_TMPDIR/second" target
  for target in "$first" "$second"; do
    run env CARGO_TARGET_DIR="$target" \
      "$MBX_BIN" test --no-run --offline --manifest-path "$PROJECT/Cargo.toml"
    assert_success
  done
  # A restore reflinks where the filesystem can, which leaves a writable file.
  # Link the binary to a read-only copy, as a restore elsewhere does.
  local binary
  binary="$(test_binary "$second")"
  cp "$binary" "$BATS_TEST_TMPDIR/stored"
  chmod a-w "$BATS_TEST_TMPDIR/stored"
  ln -f "$BATS_TEST_TMPDIR/stored" "$binary"
  # A linker mbx cannot identify, so the link is compiled outside the cache.
  local linker="$BATS_TEST_TMPDIR/linker.sh" host variable
  printf '#!/bin/sh\nexec cc "$@"\n' >"$linker"
  chmod +x "$linker"
  host=$(rustc -vV | sed -n 's/^host: //p')
  variable="CARGO_TARGET_$(tr 'a-z-' 'A-Z_' <<<"$host")_LINKER"

  local report="$BATS_TEST_TMPDIR/bypassed.json"
  run env CARGO_TARGET_DIR="$second" "$variable=$linker" MBX_STATS_REPORT="$report" \
    "$MBX_BIN" test --offline --manifest-path "$PROJECT/Cargo.toml"
  assert_success
  assert_output --partial "1 passed"
  run grep -E '"unportable-native-link"' "$report"
  assert_success
}

@test "a linked test binary is cached without being asked for" {
  local first_target="$BATS_TEST_TMPDIR/default-first"
  local second_target="$BATS_TEST_TMPDIR/default-second"
  local warm_report="$BATS_TEST_TMPDIR/default-warm.json"

  # No MBX_CACHE_LINKS anywhere: this is what an unconfigured machine does.
  run env \
    CARGO_TARGET_DIR="$first_target" \
    "$MBX_BIN" test --offline --no-run --manifest-path "$PROJECT/Cargo.toml"
  assert_success

  run env \
    CARGO_TARGET_DIR="$second_target" \
    MBX_STATS_REPORT="$warm_report" \
    "$MBX_BIN" test --offline --no-run --manifest-path "$PROJECT/Cargo.toml"
  assert_success
  # The library and the linked test binary, as in the asked-for case above.
  run grep -E '"hits"[[:space:]]*:[[:space:]]*[2-9]' "$warm_report"
  assert_success

  local restored
  restored="$(test_binary "$second_target")"
  assert_file_exists "$restored"
  assert_file_executable "$restored"
  run "$restored"
  assert_success
}

@test "a -fuse-ld selection restores a linked test binary" {
  # Any alternate linker proves the path: the selection must resolve, join
  # the linker identity, and still restore. Skip where none works here. Two
  # environments must agree. mbx identifies ld.<linker> from this shell's
  # PATH, so it must run here; a version manager's shim can be on PATH and
  # still fail once HOME is isolated. The build links through the toolchain,
  # which may run with another PATH (a wrapper can rebuild it, and rustc
  # supplies its own ld.lld), so a small program must also link that way.
  local probe="$BATS_TEST_TMPDIR/fuse-ld-probe"
  mkdir -p "$probe"
  printf 'fn main() {}\n' >"$probe/main.rs"
  local selection candidate
  for candidate in mold lld; do
    if "ld.$candidate" --version >/dev/null 2>&1 &&
      rustc -C "link-arg=-fuse-ld=$candidate" -o "$probe/$candidate" \
        "$probe/main.rs" >/dev/null 2>&1; then
      selection=$candidate
      break
    fi
  done
  if [[ -z ${selection:-} ]]; then
    skip "no alternate linker (mold or lld) works here"
  fi

  local first_target="$BATS_TEST_TMPDIR/fuse-ld-first"
  local second_target="$BATS_TEST_TMPDIR/fuse-ld-second"
  local warm_report="$BATS_TEST_TMPDIR/fuse-ld-warm.json"
  local bypasses="$BATS_TEST_TMPDIR/fuse-ld-bypasses.tsv"

  run env \
    CARGO_TARGET_DIR="$first_target" \
    RUSTFLAGS="-C link-arg=-fuse-ld=$selection" \
    "$MBX_BIN" test --offline --no-run --manifest-path "$PROJECT/Cargo.toml"
  assert_success

  run env \
    CARGO_TARGET_DIR="$second_target" \
    RUSTFLAGS="-C link-arg=-fuse-ld=$selection" \
    MBX_STATS_REPORT="$warm_report" \
    MBX_BYPASS_LOG="$bypasses" \
    "$MBX_BIN" test --offline --no-run --manifest-path "$PROJECT/Cargo.toml"
  assert_success
  # The library and the linked test binary, as in the default-linker case.
  run grep -E '"hits"[[:space:]]*:[[:space:]]*[2-9]' "$warm_report"
  assert_success
  # The selection is modeled, so nothing may bypass as unmodeled.
  run grep -E '^unmodeled-link-argument' "$bypasses"
  assert_failure

  local restored
  restored="$(test_binary "$second_target")"
  assert_file_exists "$restored"
  assert_file_executable "$restored"
  run "$restored"
  assert_success
}

@test "linker-features=-lld restores a library, a proc macro, and a binary" {
  # The only target where stable rustc accepts the option.
  [[ "$(rustc -vV | sed -n 's/^host: //p')" == x86_64-unknown-linux-gnu ]] ||
    skip "-C linker-features=-lld is stable on x86_64-unknown-linux-gnu only"
  export RUSTFLAGS="-C linker-features=-lld"
  printf 'fn main() {}\n' >"$BATS_TEST_TMPDIR/main.rs"
  rustc -C linker-features=-lld -o "$BATS_TEST_TMPDIR/main" "$BATS_TEST_TMPDIR/main.rs" ||
    skip "this rustc or its default linker does not support the option"

  local first="$BATS_TEST_TMPDIR/features-a" second="$BATS_TEST_TMPDIR/features-b"
  mkdir -p "$first/macros/src" "$first/src"
  cat >"$first/Cargo.toml" <<'TOML'
[package]
name = "features-fixture"
version = "0.1.0"
edition = "2021"
[dependencies]
features-macro = { path = "macros" }
TOML
  cat >"$first/macros/Cargo.toml" <<'TOML'
[package]
name = "features-macro"
version = "0.1.0"
edition = "2021"
[lib]
proc-macro = true
TOML
  cat >"$first/macros/src/lib.rs" <<'RUST'
extern crate proc_macro;
use proc_macro::TokenStream;
#[proc_macro]
pub fn identity(input: TokenStream) -> TokenStream { input }
RUST
  echo 'features_macro::identity! { pub fn answer() -> u32 { 42 } }' >"$first/src/lib.rs"
  echo 'fn main() { println!("{}", features_fixture::answer()); }' >"$first/src/main.rs"
  cargo generate-lockfile --offline --manifest-path "$first/Cargo.toml"
  cp -R "$first" "$second"

  cd "$first"
  run "$MBX_BIN" build --offline
  assert_success

  cd "$second"
  local report="$BATS_TEST_TMPDIR/features.json"
  local bypasses="$BATS_TEST_TMPDIR/features-bypasses.tsv"
  run env MBX_STATS_REPORT="$report" MBX_BYPASS_LOG="$bypasses" "$MBX_BIN" build --offline
  assert_success
  run grep -E '"hits"[[:space:]]*:[[:space:]]*3' "$report"
  assert_success
  run grep -E '^unknown-codegen-option' "$bypasses"
  assert_failure
  run target/debug/features-fixture
  assert_success
  assert_output 42

  # Another ld that reports the same version is still another linker.
  local linkers="$BATS_TEST_TMPDIR/features-linkers"
  mkdir -p "$linkers"
  # The driver prints a bare name for an ld it leaves to PATH.
  cp -L "$(command -v "$(cc -print-prog-name=ld)")" "$linkers/ld"
  if [[ "$(COMPILER_PATH="$linkers" cc -print-prog-name=ld)" == "$linkers/ld" ]]; then
    rm "$report"
    run env COMPILER_PATH="$linkers" CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/features-c" \
      MBX_STATS_REPORT="$report" "$MBX_BIN" build --offline
    assert_success
    # Both links miss, and so does the library, which is keyed by the link
    # that produced the macro it uses.
    run grep -E '"misses"[[:space:]]*:[[:space:]]*3' "$report"
    assert_success
  fi
}

# Build $PROJECT's test binary into a new target directory and count the hits.
link_hits() {
  local report="$BATS_TEST_TMPDIR/link-hits.json"
  rm -f "$report"
  CARGO_TARGET_DIR="$(mktemp -d "$BATS_TEST_TMPDIR/link-XXXXXX")" MBX_STATS_REPORT="$report" \
    "$MBX_BIN" test --offline --lib --no-run >/dev/null 2>&1 || return 1
  sed -n 's/.*"hits"[[:space:]]*:[[:space:]]*\([0-9]*\).*/\1/p' "$report" | head -1
}

@test "a Linux link misses when the linker the driver runs changes" {
  [[ "$(uname -s)" == Linux ]] || skip "macOS and Windows name their linker otherwise"
  without_carried_state
  cd "$PROJECT"
  printf 'fn main() {}\n' >"$BATS_TEST_TMPDIR/main.rs"

  # The same version of ld at another path.
  local linkers="$BATS_TEST_TMPDIR/linkers"
  mkdir -p "$linkers"
  cp -L "$(command -v "$(cc -print-prog-name=ld)")" "$linkers/ld"
  [[ "$(COMPILER_PATH="$linkers" cc -print-prog-name=ld)" == "$linkers/ld" ]] ||
    skip "this driver does not search COMPILER_PATH"

  run link_hits
  assert_output 0
  run link_hits
  assert_output 1
  export COMPILER_PATH="$linkers"
  if rustc --print link-args -o "$BATS_TEST_TMPDIR/main" "$BATS_TEST_TMPDIR/main.rs" |
    grep -q -- '-fuse-ld=lld'; then
    # rustc runs the LLD it bundles, whatever ld the driver would find.
    run link_hits
    assert_output 1
  else
    run link_hits
    assert_output 0
    run link_hits
    assert_output 1
  fi
}

@test "a Linux link through a driver named by -C linker follows the linker rustc has it run" {
  [[ "$(uname -s)" == Linux ]] || skip "macOS and Windows name their linker otherwise"
  local name driver expected linkers="$BATS_TEST_TMPDIR/named-linkers"
  mkdir -p "$linkers"
  cp -L "$(command -v "$(cc -print-prog-name=ld)")" "$linkers/ld"
  [[ "$(COMPILER_PATH="$linkers" cc -print-prog-name=ld)" == "$linkers/ld" ]] ||
    skip "this cc does not search COMPILER_PATH"
  printf 'fn main() {}\n' >"$BATS_TEST_TMPDIR/main.rs"
  without_carried_state
  cd "$PROJECT"

  for name in cc gcc; do
    driver="$(command -v "$name")" || continue
    export RUSTFLAGS="-C linker=$name"
    run link_hits
    assert_output 0
    run link_hits
    assert_output 1
    # Another ld matters only where rustc does not select its own LLD, which
    # for the same host depends on the driver's name.
    expected=0
    if rustc -C linker="$name" --print link-args -o "$BATS_TEST_TMPDIR/main" \
      "$BATS_TEST_TMPDIR/main.rs" | grep -q -- -fuse-ld=lld; then
      expected=1
    fi
    export COMPILER_PATH="$linkers"
    run link_hits
    assert_output "$expected"
    run link_hits
    assert_output 1
    # GCC would run this one, and still report the other.
    if [[ "$expected" == 0 ]] && "$name" -print-prog-name=collect2 | grep -q /; then
      mv "$linkers/ld" "$linkers/real-ld"
      run link_hits
      run link_hits
      assert_output 0
      mv "$linkers/real-ld" "$linkers/ld"
    fi
    unset COMPILER_PATH
    # A path to the same driver is described too.
    export RUSTFLAGS="-C linker=$driver"
    run link_hits
    run link_hits
    assert_output 1
  done
}

@test "a Linux link through GCC with -fuse-ld follows collect2 and the linker it runs" {
  [[ "$(uname -s)" == Linux ]] || skip "macOS and Windows name their linker otherwise"
  local collect2 tools="$BATS_TEST_TMPDIR/gcc-tools" earlier="$BATS_TEST_TMPDIR/gcc-earlier"
  collect2="$(gcc -print-prog-name=collect2 2>/dev/null)" || skip "gcc is not installed"
  [[ "$collect2" == /* ]] || skip "gcc is not GCC"
  mkdir -p "$tools" "$earlier"
  cp -L "$collect2" "$tools/collect2"
  export COMPILER_PATH="$earlier:$tools" RUSTFLAGS="-C linker=gcc -C link-arg=-fuse-ld=bfd"
  [[ "$(gcc -print-prog-name=collect2)" == "$tools/collect2" ]] ||
    skip "this gcc does not search COMPILER_PATH"
  printf 'fn main() {}\n' >"$BATS_TEST_TMPDIR/main.rs"
  # shellcheck disable=SC2086
  rustc $RUSTFLAGS -o "$BATS_TEST_TMPDIR/main" "$BATS_TEST_TMPDIR/main.rs" ||
    skip "ld.bfd does not work here"
  without_carried_state
  cd "$PROJECT"

  run link_hits
  assert_output 0
  run link_hits
  assert_output 1
  # Another collect2 that reports nothing different.
  printf '\0' >>"$tools/collect2"
  run link_hits
  assert_output 0
  run link_hits
  assert_output 1
  # collect2 runs this one, whatever -fuse-ld says.
  cp -L "$(command -v "$(gcc -print-prog-name=ld)")" "$tools/real-ld"
  run link_hits
  run link_hits
  assert_output 0
  rm "$tools/real-ld"
  run link_hits
  assert_output 1
  # One that GCC finds before the one it used, which stays as it was.
  cp -L "$collect2" "$earlier/collect2"
  printf '\0\0' >>"$earlier/collect2"
  run link_hits
  assert_output 0
}

@test "a Linux link through Clang misses when its configuration selects another linker" {
  [[ "$(uname -s)" == Linux ]] || skip "macOS and Windows name their linker otherwise"
  command -v clang >/dev/null || skip "clang is not installed"
  # Clang reads the configuration file beside its own executable.
  local config="$BATS_TEST_TMPDIR/clang" linker="$BATS_TEST_TMPDIR/other-ld"
  mkdir -p "$config"
  cp -L "$(command -v clang)" "$config/clang"
  cp -L "$(command -v "$(cc -print-prog-name=ld)")" "$linker"
  echo "--ld-path=$linker" >"$config/clang.cfg"
  [[ "$("$config/clang" -### -lc 2>&1)" == *"\"$linker\""* ]] ||
    skip "this Clang does not run from a copy or read its configuration file"
  rm "$config/clang.cfg"
  without_carried_state
  # rustc selects no linker for a Clang driver, on any host.
  export RUSTFLAGS="-C linker=$config/clang"
  cd "$PROJECT"

  run link_hits
  assert_output 0
  run link_hits
  assert_output 1
  echo "--ld-path=$linker" >"$config/clang.cfg"
  run link_hits
  assert_output 0
  run link_hits
  assert_output 1
}

@test "a Linux link is not stored when its linker is replaced and put back meanwhile" {
  [[ "$(uname -s)" == Linux ]] || skip "macOS and Windows name their linker otherwise"
  command -v clang >/dev/null || skip "clang is not installed"
  local config="$BATS_TEST_TMPDIR/clang" linker="$BATS_TEST_TMPDIR/other-ld"
  mkdir -p "$config"
  cp -L "$(command -v clang)" "$config/clang"
  cp -L "$(command -v "$(cc -print-prog-name=ld)")" "$linker"
  echo "--ld-path=$linker" >"$config/clang.cfg"
  [[ "$("$config/clang" -### -lc 2>&1)" == *"\"$linker\""* ]] ||
    skip "this Clang does not run from a copy or read its configuration file"
  without_carried_state
  export RUSTFLAGS="-C linker=$config/clang"
  # Runs once mbx has described the linker, and leaves the same content.
  export RUSTC="$BATS_TEST_TMPDIR/swapping-rustc" SWAP="$BATS_TEST_TMPDIR/swap"
  printf '#!/bin/sh\ncase "$*" in *--test*) [ ! -e "$SWAP" ] || { cp -p "%s" "%s.new" && mv "%s.new" "%s"; } ;; esac\nexec "%s" "$@"\n' \
    "$linker" "$linker" "$linker" "$linker" "$(rustc --print sysroot)/bin/rustc" >"$RUSTC"
  chmod +x "$RUSTC"
  cd "$PROJECT"

  touch "$SWAP"
  run link_hits
  assert_output 0
  rm "$SWAP"
  run link_hits
  assert_output 0
  run link_hits
  assert_output 1
}

@test "a private build script whose linker was replaced meanwhile is run, not looked up" {
  [[ "$(uname -s)" == Linux ]] || skip "macOS and Windows name their linker otherwise"
  gcc -print-prog-name=collect2 2>/dev/null | grep -q / || skip "gcc is not installed"
  without_carried_state
  export COMPILER_PATH="$BATS_TEST_TMPDIR/linkers"
  local linker="$COMPILER_PATH/ld" project="$BATS_TEST_TMPDIR/private-script"
  mkdir -p "$COMPILER_PATH" "$project/src"
  cp -L "$(command -v "$(cc -print-prog-name=ld)")" "$linker"
  [[ "$(gcc -print-prog-name=ld)" == "$linker" ]] || skip "this gcc does not search COMPILER_PATH"
  printf '[package]\nname = "private-script"\nversion = "0.1.0"\nedition = "2021"\n' >"$project/Cargo.toml"
  touch "$project/src/lib.rs"
  export RUNS="$BATS_TEST_TMPDIR/runs"
  cat >"$project/build.rs" <<RUST
use std::io::Write;
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let mut runs = std::fs::OpenOptions::new().create(true).append(true).open("$RUNS").unwrap();
    writeln!(runs, "ran").unwrap();
}
RUST
  # rustc leaves the linker to gcc on any host. Incremental state from the
  # first build on keeps the script private to this checkout.
  export RUSTFLAGS="-C linker=gcc" MBX_EAGER_INCREMENTAL=1
  # Runs once mbx has described the linker, and leaves the same content.
  export RUSTC="$BATS_TEST_TMPDIR/swapping-rustc" SWAP="$BATS_TEST_TMPDIR/swap"
  printf '#!/bin/sh\ncase "$*" in *build_script_build*) [ ! -e "$SWAP" ] || { cp -p "%s" "%s.new" && mv "%s.new" "%s" && rm "$SWAP"; } ;; esac\nexec "%s" "$@"\n' \
    "$linker" "$linker" "$linker" "$linker" "$(rustc --print sysroot)/bin/rustc" >"$RUSTC"
  chmod +x "$RUSTC"
  cd "$project"
  build() { CARGO_TARGET_DIR="$(mktemp -d "$BATS_TEST_TMPDIR/private-XXXXXX")" run "$MBX_BIN" build --offline; }

  build
  assert_success
  build
  assert_success
  assert_equal "$(wc -l <"$RUNS")" 1
  touch "$SWAP"
  build
  assert_success
  assert_file_not_exists "$SWAP"
  assert_equal "$(wc -l <"$RUNS")" 2
}

@test "a Linux link bypasses when rustc does not say how it links" {
  [[ "$(uname -s)" == Linux ]] || skip "only Linux links depend on the answer"
  local bypasses="$BATS_TEST_TMPDIR/silent-bypasses.tsv"
  export RUSTC="$BATS_TEST_TMPDIR/silent-rustc"
  printf '#!/bin/sh\ncase "$*" in *target-spec-json*) exit 1 ;; esac\nexec "%s" "$@"\n' \
    "$(rustc --print sysroot)/bin/rustc" >"$RUSTC"
  chmod +x "$RUSTC"
  cd "$PROJECT"

  MBX_BYPASS_LOG="$bypasses" run link_hits
  assert_output 0
  run link_hits
  assert_output 0
  run grep "printed no target specification" "$bypasses"
  assert_success
}

@test "a -B directory of linkers restores a linked test binary" {
  [[ "$(uname -s)" == Linux ]] || skip "-B directories are modeled on Linux"
  local system_ld
  system_ld="$(readlink -f "$(command -v ld)")"
  [[ "$(head -c 4 "$system_ld")" == $'\x7fELF' ]] || skip "ld is a wrapper script here"

  # A copy, so that the test can change it without touching the host.
  local linkers="$BATS_TEST_TMPDIR/linkers"
  mkdir -p "$linkers"
  cp "$system_ld" "$linkers/ld.bfd"
  ln -s ld.bfd "$linkers/ld"

  local bypasses="$BATS_TEST_TMPDIR/prefix-bypasses.tsv"
  local report="$BATS_TEST_TMPDIR/prefix.json"
  build_with_linkers() {
    rm -f "$bypasses" "$report"
    run env \
      CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/prefix-$1" \
      RUSTFLAGS="-C link-arg=-B$linkers" \
      MBX_STATS_REPORT="$report" \
      MBX_BYPASS_LOG="$bypasses" \
      "$MBX_BIN" test --offline --no-run --manifest-path "$PROJECT/Cargo.toml"
    assert_success
  }

  build_with_linkers first
  build_with_linkers second
  # The library and the linked test binary.
  run grep -E '"hits"[[:space:]]*:[[:space:]]*2' "$report"
  assert_success
  run grep -E '^(unmodeled-link-argument|unportable-native-link)' "$bypasses"
  assert_failure
  run "$(test_binary "$BATS_TEST_TMPDIR/prefix-second")"
  assert_success

  # A linker replaced under the same name and version is another linker. A
  # byte after the end of an ELF file leaves it running as before.
  printf 'x' >>"$linkers/ld.bfd"
  build_with_linkers replaced
  run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$report"
  assert_success
  run grep -E '^(unmodeled-link-argument|unportable-native-link)' "$bypasses"
  assert_failure

  # The driver would take a library from the directory too, and the key would
  # not say so.
  : >"$linkers/libextra.a"
  build_with_linkers library
  run grep "libextra.a.*holding only linker executables" "$bypasses"
  assert_success
}

@test "a link is not stored when its -B linker is replaced while it compiles" {
  [[ "$(uname -s)" == Linux ]] || skip "-B directories are modeled on Linux"
  local system_ld
  system_ld="$(readlink -f "$(command -v ld)")"
  [[ "$(head -c 4 "$system_ld")" == $'\x7fELF' ]] || skip "ld is a wrapper script here"

  local linkers="$BATS_TEST_TMPDIR/linkers" swap="$BATS_TEST_TMPDIR/swap"
  mkdir -p "$linkers" "$PROJECT/swap/src"
  cp "$system_ld" "$linkers/ld"
  cp "$system_ld" "$swap"
  printf 'x' >>"$swap"

  # The macro runs after mbx has identified the linker and before rustc links.
  # It moves the other linker into place, once.
  cat >"$PROJECT/swap/Cargo.toml" <<'EOF'
[package]
name = "swap"
version = "0.1.0"
edition = "2021"

[lib]
proc-macro = true
EOF
  cat >"$PROJECT/swap/src/lib.rs" <<EOF
use proc_macro::TokenStream;

#[proc_macro]
pub fn swap(_: TokenStream) -> TokenStream {
    let _ = std::fs::rename("$swap", "$linkers/ld");
    TokenStream::new()
}
EOF
  printf '\n[dependencies]\nswap = { path = "swap" }\n' >>"$PROJECT/Cargo.toml"
  printf 'swap::swap!();\nfn main() {}\n' >"$PROJECT/src/main.rs"

  local report="$BATS_TEST_TMPDIR/swap.json"
  build_with_linkers() {
    run env \
      CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/swap-$1" \
      RUSTFLAGS="-C link-arg=-B$linkers" \
      MBX_STATS_REPORT="$report" \
      "$MBX_BIN" build --offline --bins --manifest-path "$PROJECT/Cargo.toml"
    assert_success
  }

  build_with_linkers first
  assert_file_not_exists "$swap"
  assert_output --partial "a linker in a \`-B\` directory changed"

  # With the first linker back, the key is the one the first link had. The
  # library and the macro were stored under it; the program must not have been.
  # Whether that counts as a miss or as not looked up depends on the settings.
  cp "$system_ld" "$linkers/ld"
  build_with_linkers second
  run grep -E '"hits"[[:space:]]*:[[:space:]]*2,' "$report"
  assert_success

  build_with_linkers third
  run grep -E '"hits"[[:space:]]*:[[:space:]]*3' "$report"
  assert_success
}

@test "MBX_CACHE_LINKS=0 keeps native links outside the cache" {
  local target="$BATS_TEST_TMPDIR/refused-target"
  local bypasses="$BATS_TEST_TMPDIR/bypasses.tsv"

  run env \
    CARGO_TARGET_DIR="$target" \
    MBX_CACHE_LINKS=0 \
    MBX_BYPASS_LOG="$bypasses" \
    "$MBX_BIN" test --offline --no-run --manifest-path "$PROJECT/Cargo.toml"
  assert_success

  run grep -E '^unsupported-crate-type' "$bypasses"
  assert_success
}

@test "macOS proc macros and their consumers verify across checkouts" {
  [[ "$(uname -s)" == Darwin ]] || skip "Mach-O install names are macOS-specific"
  without_carried_state
  local first="$BATS_TEST_TMPDIR/macro-a" second="$BATS_TEST_TMPDIR/macro-b"
  mkdir -p "$first/macros/src" "$first/src"
  cat >"$first/Cargo.toml" <<'TOML'
[package]
name = "macro-consumer"
version = "0.1.0"
edition = "2021"
[dependencies]
audit-macro = { path = "macros" }
[profile.dev]
debug = false
TOML
  cat >"$first/macros/Cargo.toml" <<'TOML'
[package]
name = "audit-macro"
version = "0.1.0"
edition = "2021"
[lib]
proc-macro = true
TOML
  cat >"$first/macros/src/lib.rs" <<'RUST'
extern crate proc_macro;
use proc_macro::TokenStream;
#[proc_macro]
pub fn identity(input: TokenStream) -> TokenStream { input }
RUST
  echo 'audit_macro::identity! { fn main() { println!("macro works"); } }' >"$first/src/main.rs"
  cp -R "$first" "$second"
  # pwd -P avoids macOS /var versus /private/var aliases in rustc remapping.
  first="$(cd "$first" && pwd -P)"
  second="$(cd "$second" && pwd -P)"
  cd "$first"
  run env MBX_CACHE_LINKS=1 RUSTFLAGS="--remap-path-prefix=$first=/workspace" "$MBX_BIN" build --offline
  assert_success
  cd "$second"
  local report="$BATS_TEST_TMPDIR/macro-verify.json"
  run env MBX_CACHE_LINKS=1 MBX_VERIFY=1 MBX_STATS_REPORT="$report" RUSTFLAGS="--remap-path-prefix=$second=/workspace" "$MBX_BIN" build --offline
  assert_success
  refute_output --partial 'has different contents'
  run grep -E '"verifications"[[:space:]]*:[[:space:]]*2' "$report"
  assert_success
  run grep -E '"divergences"[[:space:]]*:[[:space:]]*0' "$report"
  assert_success
  run grep -E '"misses"[[:space:]]*:[[:space:]]*0' "$report"
  assert_success
  local dylib_a dylib_b
  dylib_a="$(find -L "$first/target" -name 'libaudit_macro-*.dylib' | head -1)"
  dylib_b="$(find -L "$second/target" -name 'libaudit_macro-*.dylib' | head -1)"
  run cmp "$dylib_a" "$dylib_b"
  assert_success
  run codesign --verify "$dylib_b"
  assert_success
  run otool -D "$dylib_b"
  assert_success
  assert_output --partial "@rpath/$(basename "$dylib_b")"
  run "$second/target/debug/macro-consumer"
  assert_success
  assert_output 'macro works'
}

# Every object the debug map of the program at $1 names, beyond the toolchain's
# own, is a file that exists under the profile directory $2.
assert_debug_map_resolves() {
  local names name profile
  profile="$(cd "$2" && pwd -P)"
  names="$(dsymutil -s "$1" | sed -n "/N_OSO/s/.*'\(.*\)'.*/\1/p" | sed 's/(.*//' | grep -v /rustlib/)"
  [[ -n "$names" ]] || fail "no debug map in $1"
  while IFS= read -r name; do
    [[ "$name" == "$profile"/* && -f "$name" ]] || fail "debug map names $name, outside $profile"
  done <<<"$names"
}

@test "macOS unpacked debug info resolves after a restore" {
  [[ "$(uname -s)" == Darwin ]] || skip "Mach-O debug maps are macOS-specific"
  without_carried_state
  local first="$BATS_TEST_TMPDIR/backtrace-a" second="$BATS_TEST_TMPDIR/backtrace-b"
  mkdir -p "$first/src"
  cat >"$first/Cargo.toml" <<'TOML'
[package]
name = "backtrace"
version = "0.1.0"
edition = "2021"
[profile.dev]
debug = "line-tables-only"
split-debuginfo = "unpacked"
TOML
  printf '#[test]\nfn boom() {\n    panic!("boom");\n}\n' >"$first/src/lib.rs"
  cp -R "$first" "$second"
  local directory
  for directory in "$first" "$second"; do
    cd "$directory"
    run env RUST_BACKTRACE=1 MBX_CACHE_LINKS=1 MBX_STATS_REPORT="$directory.json" "$MBX_BIN" test --lib --offline
    assert_failure
    # A stack frame's location, which the panic message's own is not.
    assert_output --regexp $'\n +at [^ \n]*src/lib\\.rs:3'
  done
  # The test program, the only unit `--lib` builds here.
  run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$second.json"
  assert_success
  local program
  program="$(find -H "$second/target/debug" -type f -perm +111 -name 'backtrace-*' | head -1)"
  assert_debug_map_resolves "$program" "$second/target/debug"
  run codesign --verify "$program"
  assert_success
}

@test "macOS examples verify debug maps for sibling dependency directories" {
  [[ "$(uname -s)" == Darwin ]] || skip "Mach-O debug maps are macOS-specific"
  without_carried_state
  local views
  for views in true false; do
    export MBX_TARGET_VIEWS="$views"
    export MBX_CACHE_DIR="$BATS_TEST_TMPDIR/store-$views"
    local first="$BATS_TEST_TMPDIR/$views/example-a" second="$BATS_TEST_TMPDIR/$views/example-b"
    mkdir -p "$first/src" "$first/examples"
    cat >"$first/Cargo.toml" <<'TOML'
[package]
name = "example-debug-map"
version = "0.1.0"
edition = "2021"
[profile.dev]
debug = 2
split-debuginfo = "unpacked"
TOML
    echo '#[inline(never)] pub fn answer() -> u32 { 42 }' >"$first/src/lib.rs"
    echo 'fn main() { println!("{}", example_debug_map::answer()); }' >"$first/examples/answer.rs"
    cp -R "$first" "$second"
    first="$(cd "$first" && pwd -P)"
    second="$(cd "$second" && pwd -P)"
    cd "$first"
    run env MBX_CACHE_LINKS=1 RUSTFLAGS="--remap-path-prefix=$first=/workspace" "$MBX_BIN" build --examples --offline
    assert_success
    cd "$second"
    local report="$BATS_TEST_TMPDIR/example-verify.json"
    run env MBX_CACHE_LINKS=1 MBX_VERIFY=1 MBX_STATS_REPORT="$report" RUSTFLAGS="--remap-path-prefix=$second=/workspace" "$MBX_BIN" build --examples --offline
    assert_success
    refute_output --partial 'shadow verification diverged'
    run grep -E '"verifications"[[:space:]]*:[[:space:]]*2' "$report"
    assert_success
    run grep -E '"divergences"[[:space:]]*:[[:space:]]*0' "$report"
    assert_success
    run grep -E '"misses"[[:space:]]*:[[:space:]]*0' "$report"
    assert_success
    # Each program names the objects of its own checkout, all of them present.
    assert_debug_map_resolves "$first/target/debug/examples/answer" "$first/target/debug"
    assert_debug_map_resolves "$second/target/debug/examples/answer" "$second/target/debug"
    run codesign --verify "$second/target/debug/examples/answer"
    assert_success
    run "$second/target/debug/examples/answer"
    assert_success
    assert_output '42'
  done
}

@test "Linux cdylibs restore across checkouts and still load" {
  [[ "$(uname -s)" == Linux ]] || skip "only ELF shared objects are cached"
  command -v python3 >/dev/null || skip "python3 loads the library"
  without_carried_state
  local first="$BATS_TEST_TMPDIR/ffi-a" second="$BATS_TEST_TMPDIR/ffi-b"
  mkdir -p "$first/src"
  cat >"$first/Cargo.toml" <<'TOML'
[package]
name = "ffi-fixture"
version = "0.1.0"
edition = "2021"
[lib]
crate-type = ["cdylib"]
TOML
  cat >"$first/src/lib.rs" <<'RUST'
#[no_mangle]
pub extern "C" fn double(value: u32) -> u32 {
    value * 2
}
RUST
  cp -R "$first" "$second"
  # Debug info names the checkout, as it does for every other unit; the remap
  # is what lets the two checkouts' libraries be compared byte for byte.
  cd "$first"
  run env RUSTFLAGS="--remap-path-prefix=$first=/workspace" "$MBX_BIN" build --offline
  assert_success
  cd "$second"
  local report="$BATS_TEST_TMPDIR/ffi-verify.json"
  run env MBX_VERIFY=1 MBX_STATS_REPORT="$report" RUSTFLAGS="--remap-path-prefix=$second=/workspace" "$MBX_BIN" build --offline
  assert_success
  refute_output --partial 'has different contents'
  run grep -E '"verifications"[[:space:]]*:[[:space:]]*1' "$report"
  assert_success
  run grep -E '"divergences"[[:space:]]*:[[:space:]]*0' "$report"
  assert_success
  run grep -E '"misses"[[:space:]]*:[[:space:]]*0' "$report"
  assert_success
  run grep -E '"unsupported-crate-type"' "$report"
  assert_failure
  # Verification compiled the library itself. A fresh target directory makes
  # the next build restore it, which is the file the checks below read.
  local restored="$BATS_TEST_TMPDIR/ffi-restored"
  local restore="$BATS_TEST_TMPDIR/ffi-restore.json"
  run env CARGO_TARGET_DIR="$restored" MBX_STATS_REPORT="$restore" RUSTFLAGS="--remap-path-prefix=$second=/workspace" "$MBX_BIN" build --offline
  assert_success
  run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$restore"
  assert_success
  run cmp "$first/target/debug/libffi_fixture.so" "$restored/debug/libffi_fixture.so"
  assert_success
  run python3 -c 'import ctypes, sys; print(ctypes.CDLL(sys.argv[1]).double(21))' "$restored/debug/libffi_fixture.so"
  assert_success
  assert_output 42
}

@test "a Linux cdylib linked with -z nodelete is cached" {
  [[ "$(uname -s)" == Linux ]] || skip "-z keywords are modeled on Linux only"
  local project="$BATS_TEST_TMPDIR/addon"
  mkdir -p "$project/src"
  cat >"$project/Cargo.toml" <<'TOML'
[package]
name = "addon-fixture"
version = "0.1.0"
edition = "2021"
[lib]
crate-type = ["cdylib"]
TOML
  # What napi-build prints for every Node-API addon on Linux.
  echo 'fn main() { println!("cargo:rustc-cdylib-link-arg=-Wl,-z,nodelete"); }' >"$project/build.rs"
  echo '#[no_mangle] pub extern "C" fn answer() -> u32 { 42 }' >"$project/src/lib.rs"
  cd "$project"
  run env CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/addon-cold" "$MBX_BIN" build --offline
  assert_success
  local report="$BATS_TEST_TMPDIR/addon-warm.json"
  run env CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/addon-warm" MBX_STATS_REPORT="$report" "$MBX_BIN" build --offline
  assert_success
  run grep -E '"unmodeled-link-argument"' "$report"
  assert_failure
  # The build script's compile and run and the cdylib all restore. Without
  # the keyword modeled the cdylib links afresh and only the other two hit.
  run grep -E '"hits"[[:space:]]*:[[:space:]]*3,' "$report"
  assert_success
  run grep -E '"misses"[[:space:]]*:[[:space:]]*0,' "$report"
  assert_success
  local library="$BATS_TEST_TMPDIR/addon-warm/debug/libaddon_fixture.so"
  run cmp "$BATS_TEST_TMPDIR/addon-cold/debug/libaddon_fixture.so" "$library"
  assert_success
  # The flag reached the linker: the restored object carries DF_1_NODELETE.
  run readelf -d "$library"
  assert_success
  assert_output --partial NODELETE
}
