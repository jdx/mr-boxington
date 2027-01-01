#!/usr/bin/env bats

setup() {
  local rustup_home="${RUSTUP_HOME:-}"
  if command -v rustup >/dev/null 2>&1; then
    rustup_home="$(rustup show home)"
  fi
  load "test_helper/common_setup"
  _common_setup
  if [[ -n "$rustup_home" ]]; then export RUSTUP_HOME="$rustup_home"; fi
  export CARGO_HOME="$BATS_TEST_TMPDIR/cargo-home"
  export XDG_DATA_HOME="$BATS_TEST_TMPDIR/data-home"
  export MBX_CACHE_DIR="$BATS_TEST_TMPDIR/mbx-cache"
  export MBX_SHIM_DIR="$XDG_DATA_HOME/mbx/bin"
  if [[ "$(uname -s)" == Darwin ]]; then
    export MBX_RA_CONFIG="$HOME/Library/Application Support/rust-analyzer/rust-analyzer.toml"
  else
    export MBX_RA_CONFIG="$XDG_CONFIG_HOME/rust-analyzer/rust-analyzer.toml"
  fi
  export MBX_TEST_SHIM_DIR="$MBX_SHIM_DIR"
  unset MISE_CONFIG_FILE
  unset MISE_SHELL
  mkdir -p "$CARGO_HOME"
}

write_project() {
  local project="$1"
  mkdir -p "$project/src"
  cat >"$project/Cargo.toml" <<'EOF'
[package]
name = "fixture"
version = "0.1.0"
edition = "2021"
EOF
  cat >"$project/src/lib.rs" <<'EOF'
pub fn double(value: u32) -> u32 { value * 2 }
EOF
  cargo generate-lockfile --offline --manifest-path "$project/Cargo.toml"
}

@test "setup installs a Cargo shim and prints manual activation without mise scope" {
  run "$MBX_BIN" setup
  assert_success
  assert_file_executable "$MBX_SHIM_DIR/cargo"
  [ ! -L "$MBX_SHIM_DIR/cargo" ]
  assert_file_contains "$MBX_RA_CONFIG" "$MBX_SHIM_DIR/cargo"
  assert_file_contains "$MBX_RA_CONFIG" 'message-format=json'
  assert_output --partial 'reports `check/overrideCommand: unexpected field`'
  assert_output --partial "export PATH=\"$MBX_SHIM_DIR"
  assert_output --partial ':$PATH"'
  local fish_shim_dir="$BATS_TEST_TMPDIR/Application Support/mbx/bin"
  run env SHELL=/usr/bin/fish MBX_TEST_SHIM_DIR="$fish_shim_dir" "$MBX_BIN" setup
  assert_success
  assert_file_executable "$fish_shim_dir/cargo"
  assert_output --partial "set -gx PATH '$fish_shim_dir' \$PATH"
  assert_output --partial "does not edit shell startup files"
}

@test "the Unix Cargo launcher survives removal of the setup-time mbx" {
  if [[ "$(uname -s)" == MINGW* || "$(uname -s)" == MSYS* ]]; then
    skip "Unix launcher coverage"
  fi
  local old_mbx="$BATS_TEST_TMPDIR/versioned/mbx"
  local active_bin
  active_bin="$(dirname "$MBX_BIN")"
  mkdir -p "$(dirname "$old_mbx")"
  cp "$MBX_BIN" "$old_mbx"
  chmod +x "$old_mbx"
  "$old_mbx" setup >/dev/null
  rm "$old_mbx"

  run env PATH="$MBX_SHIM_DIR:$active_bin:$PATH" cargo --version
  assert_success
  assert_output --regexp '^cargo [0-9]'
}

@test "setup status refresh and uninstall cover the shim lifecycle" {
  run "$MBX_BIN" setup --status
  assert_failure
  assert_output --partial "not installed"
  run "$MBX_BIN" setup
  assert_success
  run "$MBX_BIN" setup --status
  assert_success
  assert_output --partial "installed and current"
  assert_output --partial 'the check still runs through mbx'

  run "$MBX_BIN" doctor
  assert_success
  assert_output --partial "Cargo shim is current but not active"
  run env PATH="$MBX_SHIM_DIR:$PATH" "$MBX_BIN" doctor
  assert_success
  assert_output --partial "Cargo shim is active and current"

  rm "$MBX_SHIM_DIR/cargo"
  printf 'stale shim\n' >"$MBX_SHIM_DIR/cargo"
  chmod +x "$MBX_SHIM_DIR/cargo"
  run "$MBX_BIN" setup --status
  assert_failure
  assert_output --partial "outdated"
  run "$MBX_BIN" setup
  assert_output --partial "refreshed the Cargo shim"
  refute_output --partial "prepend the Cargo shim"
  assert_success
  run "$MBX_BIN" setup --uninstall
  assert_success
  assert_file_executable "$MBX_SHIM_DIR/cargo"
  assert_output --partial "left in place for other scopes"
  run grep -F 'overrideCommand' "$MBX_RA_CONFIG"
  assert_failure
}

@test "setup status explains the rust-analyzer warning for a legacy override" {
  run "$MBX_BIN" setup
  assert_success
  cat >"$MBX_RA_CONFIG" <<EOF
[check]
overrideCommand = ["$MBX_SHIM_DIR/cargo", "check", "--workspace", "--all-targets", "--message-format=json"]
EOF
  run "$MBX_BIN" setup --status
  assert_failure
  assert_output --partial "share Cargo's target directory"
  assert_output --partial 'the check still runs through mbx'
}

@test "yes setup follows postinstall, global, and local mise scopes" {
  local fake_bin="$BATS_TEST_TMPDIR/fake-mise-bin"
  local mise_log="$BATS_TEST_TMPDIR/mise.log"
  local project_config="$BATS_TEST_TMPDIR/project/mise.toml"
  mkdir -p "$fake_bin" "$(dirname "$project_config")"
  touch "$project_config"
cat >"$fake_bin/mise" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"$MBX_TEST_MISE_LOG"
if [ "$1" = "--version" ]; then
  printf '%s\n' '2026.8.16 linux-x64 (2026-08-31)'
fi
if [ "$1 $2 $3" = "config ls --json" ]; then
  printf '%s\n' "${MBX_TEST_MISE_CONFIGS:-[]}"
fi
EOF
  chmod +x "$fake_bin/mise"

  local project_ra_config="$(dirname "$project_config")/rust-analyzer.toml"
  cat >"$project_ra_config" <<EOF
[check]
overrideCommand = ["$MBX_SHIM_DIR/cargo", "check", "--workspace", "--all-targets", "--target-dir", "target/rust-analyzer", "--message-format=json"]
EOF

  run env PATH="$fake_bin:$PATH" MBX_TEST_MISE_LOG="$mise_log" \
    MBX_TEST_SHIM_DIR="$MBX_SHIM_DIR" MISE_CONFIG_FILE="$project_config" \
    "$MBX_BIN" setup --yes
  assert_success
  assert_output --partial 'verify new shells with `command -v cargo`'
  assert_output --partial "mise's command-wrappers directory"
  assert_output --partial "non-interactive shells that do not activate mise need $MBX_SHIM_DIR prepended to PATH"
  assert_file_contains "$project_config" 'command = "mbx"'
  assert_file_contains "$project_config" 'command = "mbx"'
  assert_file_contains "$project_config" 'MBX_CARGO_SHIM_MODE = "1"'
  assert_file_contains "$mise_log" "reshim"
  assert_file_contains "$MBX_RA_CONFIG" "$MBX_SHIM_DIR/cargo"
  assert_output --partial "removed the inactive rust-analyzer check command"
  [ ! -e "$project_ra_config" ]

  run env -u MISE_CONFIG_FILE PATH="$fake_bin:$PATH" MISE_SHELL=zsh \
    MISE_GLOBAL_CONFIG_FILE="$BATS_TEST_TMPDIR/global.toml" \
    MBX_TEST_MISE_CONFIGS="[{\"path\":\"$BATS_TEST_TMPDIR/global.toml\",\"tools\":[\"mr-boxington\"]}]" \
    MBX_TEST_MISE_LOG="$mise_log" MBX_TEST_SHIM_DIR="$MBX_SHIM_DIR" \
    "$MBX_BIN" setup --yes
  assert_success
  assert_file_contains "$BATS_TEST_TMPDIR/global.toml" 'command = "mbx"'
  assert_file_contains "$BATS_TEST_TMPDIR/global.toml" 'MBX_CARGO_SHIM_MODE = "1"'
  assert_file_contains "$MBX_RA_CONFIG" "$MBX_SHIM_DIR/cargo"

  local global_project="$BATS_TEST_TMPDIR/global-project"
  mkdir -p "$global_project"
  printf '[workspace]\n' >"$global_project/Cargo.toml"
  cat >"$global_project/rust-analyzer.toml" <<EOF
[check]
overrideCommand = ["$MBX_SHIM_DIR/cargo", "check", "--workspace", "--all-targets", "--target-dir", "target/rust-analyzer", "--message-format=json"]
EOF
  run env PATH="$fake_bin:$PATH" MISE_SHELL=zsh \
    MISE_CONFIG_FILE="$BATS_TEST_TMPDIR/global.toml" \
    MISE_GLOBAL_CONFIG_FILE="$BATS_TEST_TMPDIR/global.toml" \
    MBX_TEST_MISE_LOG="$mise_log" MBX_TEST_SHIM_DIR="$MBX_SHIM_DIR" \
    bash -c "cd '$global_project' && '$MBX_BIN' setup --yes"
  assert_success
  [ ! -e "$global_project/rust-analyzer.toml" ]

  run env -u MISE_CONFIG_FILE PATH="$fake_bin:$PATH" MISE_SHELL=zsh \
    MBX_TEST_MISE_CONFIGS="[{\"path\":\"$project_config\",\"tools\":[\"mr-boxington\"]}]" \
    MBX_TEST_MISE_LOG="$mise_log" MBX_TEST_SHIM_DIR="$MBX_SHIM_DIR" \
    "$MBX_BIN" setup --yes
  assert_success
  assert_file_contains "$project_config" 'command = "mbx"'

  cd "$(dirname "$project_config")"
  run env -u MISE_CONFIG_FILE PATH="$fake_bin:$PATH" MISE_SHELL=zsh \
    MBX_TEST_MISE_CONFIGS='[]' MBX_TEST_MISE_LOG="$mise_log" \
    MBX_TEST_SHIM_DIR="$MBX_SHIM_DIR" "$MBX_BIN" setup --yes
  assert_success
  assert_file_contains "$project_config" 'command = "mbx"'

  : >"$mise_log"
  run env -u MISE_CONFIG_FILE -u MISE_SHELL PATH="$fake_bin:$PATH" \
    MBX_TEST_MISE_LOG="$mise_log" MBX_TEST_SHIM_DIR="$MBX_SHIM_DIR" \
    "$MBX_BIN" setup --yes
  assert_success
  run grep -F "reshim" "$mise_log"
  assert_failure

  run env PATH="$fake_bin:$PATH" MBX_TEST_MISE_LOG="$mise_log" \
    MBX_TEST_SHIM_DIR="$MBX_SHIM_DIR" "$MBX_BIN" setup --local
  assert_success
  assert_file_contains "$project_config" 'command = "mbx"'

  run env PATH="$fake_bin:$PATH" MBX_TEST_MISE_LOG="$mise_log" \
    MBX_TEST_SHIM_DIR="$MBX_SHIM_DIR" "$MBX_BIN" setup --local --uninstall
  assert_success
  assert_output --partial "the rust-analyzer check command in"
  assert_file_contains "$MBX_RA_CONFIG" "$MBX_SHIM_DIR/cargo"

  run env PATH="$fake_bin:$PATH" MISE_SHELL=zsh \
    MISE_CONFIG_FILE="$BATS_TEST_TMPDIR/global.toml" \
    MISE_GLOBAL_CONFIG_FILE="$BATS_TEST_TMPDIR/global.toml" \
    MBX_TEST_MISE_CONFIGS="[{\"path\":\"$BATS_TEST_TMPDIR/global.toml\",\"tools\":[\"mr-boxington\"]}]" \
    MBX_TEST_MISE_LOG="$mise_log" MBX_TEST_SHIM_DIR="$MBX_SHIM_DIR" \
    "$MBX_BIN" setup --uninstall
  assert_success
  run grep -F 'MBX_CARGO_SHIM_MODE' "$BATS_TEST_TMPDIR/global.toml"
  assert_failure
  run grep -F 'overrideCommand' "$MBX_RA_CONFIG"
  assert_failure
}

@test "setup warns for older mise clients without editing their config" {
  local fake_bin="$BATS_TEST_TMPDIR/legacy-mise-bin"
  local global_config="$BATS_TEST_TMPDIR/legacy-global.toml"
  local project="$BATS_TEST_TMPDIR/legacy-project"
  mkdir -p "$fake_bin" "$project"
  project="$(cd "$project" && pwd -P)"
  cat >"$fake_bin/mise" <<'EOF'
#!/bin/sh
if [ "$1" = "--version" ]; then
  printf '%s\n' '2026.8.15 linux-x64 (2026-08-30)'
fi
EOF
  chmod +x "$fake_bin/mise"
  printf '# global comment\n' >"$global_config"
  printf '# local comment\n[env]\n_.path = "/existing/bin"\n' >"$project/mise.toml"

  run env PATH="$fake_bin:$PATH" MISE_GLOBAL_CONFIG_FILE="$global_config" \
    "$MBX_BIN" setup --global
  assert_success
  assert_output --partial "mise 2026.8.16 or newer is required for [wrappers]"
  assert_output --partial "upgrade mise"
  assert_file_contains "$global_config" "# global comment"
  run grep -F 'MBX_CARGO_SHIM_MODE' "$global_config"
  assert_failure
  run env PATH="$fake_bin:$PATH" MISE_GLOBAL_CONFIG_FILE="$global_config" \
    "$MBX_BIN" setup --global --status
  assert_failure
  assert_output --partial "not active"

  cd "$project"
  run env PATH="$fake_bin:$PATH" "$MBX_BIN" setup --local
  assert_success
  assert_output --partial "mise 2026.8.16 or newer is required for [wrappers]"
  assert_file_contains "$project/mise.toml" "/existing/bin"
  assert_file_contains "$project/mise.toml" "# local comment"
  run grep -F 'MBX_CARGO_SHIM_MODE' "$project/mise.toml"
  assert_failure
}

@test "mise postinstall activates transparent Cargo in local and global scopes" {
  local project="$BATS_TEST_TMPDIR/mise-project"
  local outside="$BATS_TEST_TMPDIR/mise-outside"
  local first="$project/first-checkout"
  local second="$project/second-checkout"
  local compiler="$BATS_TEST_TMPDIR/mise-counting-rustc"
  local rustc_log="$BATS_TEST_TMPDIR/mise-rustc.log"
  local real_rustc
  local real_cargo_dir
  if command -v rustup >/dev/null 2>&1; then
    real_rustc="$(rustup which rustc)"
    real_cargo_dir="$(dirname "$(rustup which cargo)")"
  else
    real_rustc="$(command -v rustc)"
    real_cargo_dir="$(dirname "$(command -v cargo)")"
  fi
  export MISE_DATA_DIR="$BATS_TEST_TMPDIR/mise-data"
  export MISE_CACHE_DIR="$BATS_TEST_TMPDIR/mise-cache"
  export MISE_GLOBAL_CONFIG_FILE="$BATS_TEST_TMPDIR/mise-global.toml"
  mkdir -p "$project" "$outside"
  write_project "$first"
  write_project "$second"

  cat >"$compiler" <<'EOF'
#!/bin/sh
crate_name=0
for arg in "$@"; do
  if [ "$crate_name" = 1 ]; then
    if [ "$arg" = fixture ]; then printf 'compile\n' >>"$MBX_TEST_RUSTC_LOG"; fi
    break
  fi
  if [ "$arg" = "--crate-name" ]; then crate_name=1; fi
done
exec "$MBX_TEST_REAL_RUSTC" "$@"
EOF
  chmod +x "$compiler"

  cd "$project"
  run mise use --yes --postinstall "$MBX_BIN setup --yes" mr-boxington
  assert_success
  cp "$MBX_BIN" "$(mise where mr-boxington)/mbx"
  assert_file_executable "$MBX_SHIM_DIR/cargo"
  assert_file_contains "$project/mise.toml" 'command = "mbx"'
  assert_file_contains "$project/mise.toml" 'MBX_CARGO_SHIM_MODE = "1"'

  local mbx_tool_dir
  mbx_tool_dir="$(mise where mr-boxington)"
  run env PATH="$MISE_DATA_DIR/command-wrappers/bin:$mbx_tool_dir:$real_cargo_dir:/usr/bin:/bin" \
    cargo --version
  assert_success
  assert_output --regexp '^cargo [0-9]'

  run mise exec -- sh -c 'command -v cargo'
  assert_success
  assert_output "$MISE_DATA_DIR/command-wrappers/bin/cargo"
  run mise exec -- env PATH="$MISE_DATA_DIR/command-wrappers/bin:$PATH:$real_cargo_dir" \
    "$MBX_BIN" doctor
  assert_success
  assert_output --partial "mise Cargo wrapper is active"
  run mise exec -- env PATH="$MISE_DATA_DIR/command-wrappers/bin:$PATH:$real_cargo_dir" \
    "$MBX_BIN" metadata --manifest-path "$first/Cargo.toml" --no-deps --format-version 1 --offline
  assert_success

  run mise exec -- env PATH="$MISE_DATA_DIR/command-wrappers/bin:$PATH:$real_cargo_dir" \
    CARGO_INCREMENTAL=0 \
    CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/mise-first-target" \
    MBX_TEST_REAL_RUSTC="$real_rustc" MBX_TEST_RUSTC_LOG="$rustc_log" RUSTC="$compiler" \
    sh -c 'cd "$1" && cargo build --offline' sh "$first"
  assert_success
  run mise exec -- env PATH="$MISE_DATA_DIR/command-wrappers/bin:$PATH:$real_cargo_dir" \
    CARGO_INCREMENTAL=0 \
    CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/mise-second-target" \
    MBX_TEST_REAL_RUSTC="$real_rustc" MBX_TEST_RUSTC_LOG="$rustc_log" RUSTC="$compiler" \
    sh -c 'cd "$1" && cargo build --offline' sh "$second"
  assert_success
  run grep -c '^compile$' "$rustc_log"
  assert_success
  assert_output "1"

  run env MISE_CONFIG_FILE="$project/mise.toml" "$MBX_BIN" setup --uninstall
  assert_success
  run grep -F 'MBX_CARGO_SHIM_MODE' "$project/mise.toml"
  assert_failure

  export MISE_DATA_DIR="$BATS_TEST_TMPDIR/mise-global-data"
  cd "$outside"
  run mise use --yes --global --postinstall "$MBX_BIN setup --yes" mr-boxington
  assert_success
  cp "$MBX_BIN" "$(mise where mr-boxington)/mbx"
  assert_file_contains "$MISE_GLOBAL_CONFIG_FILE" 'command = "mbx"'
  run mise exec -- sh -c 'command -v cargo'
  assert_success
  assert_output "$MISE_DATA_DIR/command-wrappers/bin/cargo"
  run mise exec -- env PATH="$MISE_DATA_DIR/command-wrappers/bin:$PATH:$real_cargo_dir" \
    "$MBX_BIN" doctor
  assert_success
  assert_output --partial "mise Cargo wrapper is active"
}

@test "the Cargo shim preserves Cargo's namespace and disable escape hatch" {
  # Alias arguments come from configuration; the listing is only an inventory.
  printf '[alias]\ncache = "version"\n' >"$CARGO_HOME/config.toml"
  local real_bin="$BATS_TEST_TMPDIR/real-bin"
  mkdir -p "$real_bin"
  cat >"$real_bin/cargo" <<'EOF'
#!/bin/sh
if [ -n "${MBX_TEST_CARGO_LOG:-}" ]; then
  printf '%s\n' "$*" >>"$MBX_TEST_CARGO_LOG"
fi
case " $* " in
  *' --list '*)
    # Describe cache as a non-build Cargo alias: a failed metadata probe must
    # not authorize an arbitrary external command that could compile code.
    # Match the flag anywhere, since mbx asks for the listing without color.
    printf 'Installed Commands:\n    cache    alias: version\n'
    exit 0
    ;;
esac
printf '%s\n' "$*"
EOF
  chmod +x "$real_bin/cargo"
  "$MBX_BIN" setup >/dev/null

  run env PATH="$MBX_SHIM_DIR:$real_bin:/usr/bin:/bin" cargo cache stats
  assert_success
  assert_output "cache stats"
  run env MBX_DISABLE=1 PATH="$MBX_SHIM_DIR:$real_bin:/usr/bin:/bin" cargo build --quiet
  assert_success
  assert_output "build --quiet"
  run env PATH="$MBX_SHIM_DIR:$real_bin:/usr/bin:/bin" cargo +nightly --version
  assert_success
  assert_output "+nightly --version"

  local cargo_log="$BATS_TEST_TMPDIR/cargo.log"
  run env MBX_TEST_CARGO_LOG="$cargo_log" PATH="$MBX_SHIM_DIR:$real_bin:/usr/bin:/bin" cargo clean
  assert_success
  assert_output "clean"
  run grep -c '^clean$' "$cargo_log"
  assert_success
  assert_output "1"
}

@test "disabled Cargo leaves native compiler choices unchanged" {
  local real_bin="$BATS_TEST_TMPDIR/disabled-real-bin"
  local executable_suffix=""
  if [[ "$(uname -s)" == MINGW* || "$(uname -s)" == MSYS* ]]; then
    executable_suffix=".exe"
  fi
  local cc_shim="$MBX_CACHE_DIR/shims/mbx-c$executable_suffix"
  local cxx_shim="$MBX_CACHE_DIR/shims/mbx-cxx$executable_suffix"
  mkdir -p "$real_bin" "$(dirname "$cc_shim")"
  touch "$cc_shim" "$cxx_shim"
  cat >"$real_bin/cargo$executable_suffix" <<'EOF'
#!/bin/sh
printf 'HOST_CC=%s\nHOST_CXX=%s\n' "$HOST_CC" "$HOST_CXX"
EOF
  chmod +x "$real_bin/cargo$executable_suffix"
  "$MBX_BIN" setup >/dev/null

  run env MBX_DISABLE=1 PATH="$MBX_SHIM_DIR:$real_bin:/usr/bin:/bin" cargo build

  assert_success
  assert_line "HOST_CC="
  assert_line "HOST_CXX="

  run env MBX_DISABLE=1 HOST_CC=custom-cc HOST_CXX=custom-cxx \
    PATH="$MBX_SHIM_DIR:$real_bin:/usr/bin:/bin" cargo build
  assert_success
  assert_line "HOST_CC=custom-cc"
  assert_line "HOST_CXX=custom-cxx"
}

@test "the Cargo shim reuses its workspace metadata probe" {
  local project="$BATS_TEST_TMPDIR/metadata-project"
  local real_bin="$BATS_TEST_TMPDIR/metadata-real-bin"
  local cargo_log="$BATS_TEST_TMPDIR/metadata-cargo.log"
  write_project "$project"
  mkdir -p "$real_bin"
  cat >"$real_bin/cargo" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"$MBX_TEST_CARGO_LOG"
case " $* " in
  *" metadata "*)
    printf '{"workspace_root":"%s","target_directory":"%s","packages":[]}' \
      "$MBX_TEST_PROJECT" "$MBX_TEST_PROJECT/target"
    ;;
esac
EOF
  chmod +x "$real_bin/cargo"
  "$MBX_BIN" setup >/dev/null

  run env PATH="$MBX_SHIM_DIR:$real_bin:/usr/bin:/bin" \
    MBX_TEST_CARGO_LOG="$cargo_log" MBX_TEST_PROJECT="$project" \
    cargo build --manifest-path "$project/Cargo.toml"
  assert_success
  run grep -c 'metadata --no-deps --format-version 1' "$cargo_log"
  assert_success
  assert_output "1"
}

@test "explicit mbx Cargo commands do not reenter the installed shim" {
  local project="$BATS_TEST_TMPDIR/explicit-mbx-project"
  write_project "$project"
  "$MBX_BIN" setup >/dev/null

  run env PATH="$MBX_SHIM_DIR:$PATH" \
    CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/explicit-mbx-target" \
    "$MBX_BIN" check --offline --manifest-path "$project/Cargo.toml"
  assert_success
  refute_output --partial "RUSTC_WRAPPER is already set"
}

@test "explicit mbx Cargo commands do not reenter mise's command wrapper" {
  local project="$BATS_TEST_TMPDIR/explicit-mise-wrapper-project"
  local wrapper_dir="$BATS_TEST_TMPDIR/mise-data/command-wrappers/bin"
  local wrapper_log="$BATS_TEST_TMPDIR/mise-wrapper.log"
  local real_cargo_dir
  real_cargo_dir="$(dirname "$(rustup which cargo)")"
  write_project "$project"
  mkdir -p "$wrapper_dir"
  cat >"$wrapper_dir/cargo" <<'EOF'
#!/bin/sh
printf 'reentered\n' >>"$MBX_TEST_MISE_WRAPPER_LOG"
exit 97
EOF
  chmod +x "$wrapper_dir/cargo"

  run env -u CARGO \
    PATH="$wrapper_dir:$real_cargo_dir:/usr/bin:/bin" \
    MBX_TEST_MISE_WRAPPER_LOG="$wrapper_log" \
    CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/explicit-mise-wrapper-target" \
    "$MBX_BIN" check --offline --manifest-path "$project/Cargo.toml"

  assert_success
  refute_output --partial "RUSTC_WRAPPER is already set"
  [ ! -e "$wrapper_log" ]
}

@test "plain Cargo restores a second checkout through a full mbx session" {
  local first="$BATS_TEST_TMPDIR/first-checkout"
  local second="$BATS_TEST_TMPDIR/second-checkout"
  local compiler="$BATS_TEST_TMPDIR/counting-rustc"
  local rustc_log="$BATS_TEST_TMPDIR/rustc.log"
  local real_rustc
  real_rustc="$(command -v rustc)"
  write_project "$first"
  write_project "$second"
  mkdir -p "$first/.cargo"
  cat >"$first/.cargo/config.toml" <<'EOF'
[alias]
fixture-build = "build --offline"
EOF
  cat >"$compiler" <<'EOF'
#!/bin/sh
crate_name=0
for arg in "$@"; do
  if [ "$crate_name" = 1 ]; then
    if [ "$arg" = fixture ]; then printf 'compile\n' >>"$MBX_TEST_RUSTC_LOG"; fi
    break
  fi
  if [ "$arg" = "--crate-name" ]; then crate_name=1; fi
done
exec "$MBX_TEST_REAL_RUSTC" "$@"
EOF
  chmod +x "$compiler"
  "$MBX_BIN" setup >/dev/null

  run env PATH="$MBX_SHIM_DIR:$PATH" CARGO_INCREMENTAL=0 \
    CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/first-target" \
    MBX_TEST_REAL_RUSTC="$real_rustc" MBX_TEST_RUSTC_LOG="$rustc_log" RUSTC="$compiler" \
    sh -c 'cd "$1" && cargo fixture-build' sh "$first"
  assert_success
  run env PATH="$MBX_SHIM_DIR:$PATH" CARGO_INCREMENTAL=0 \
    CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/second-target" \
    MBX_TEST_REAL_RUSTC="$real_rustc" MBX_TEST_RUSTC_LOG="$rustc_log" RUSTC="$compiler" \
    cargo build --offline --manifest-path "$second/Cargo.toml"
  assert_success
  run grep -c '^compile$' "$rustc_log"
  assert_success
  assert_output "1"
}

@test "plain Cargo restores rustdoc output through the installed shim" {
  local first="$BATS_TEST_TMPDIR/first-doc-checkout"
  local second="$BATS_TEST_TMPDIR/second-doc-checkout"
  local cold_report="$BATS_TEST_TMPDIR/cold-doc.json"
  local warm_report="$BATS_TEST_TMPDIR/warm-doc.json"
  write_project "$first"
  write_project "$second"
  "$MBX_BIN" setup >/dev/null

  run env PATH="$MBX_SHIM_DIR:$PATH" \
    CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/first-doc-target" \
    MBX_STATS_REPORT="$cold_report" \
    cargo doc --offline --no-deps --manifest-path "$first/Cargo.toml"
  assert_success
  run grep -E '"misses"[[:space:]]*:[[:space:]]*[1-9]' "$cold_report"
  assert_success

  run env PATH="$MBX_SHIM_DIR:$PATH" \
    CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/second-doc-target" \
    MBX_STATS_REPORT="$warm_report" \
    cargo doc --offline --no-deps --manifest-path "$second/Cargo.toml"
  assert_success
  run grep -E '"hits"[[:space:]]*:[[:space:]]*[1-9]' "$warm_report"
  assert_success
  assert_file_exists "$BATS_TEST_TMPDIR/second-doc-target/doc/fixture/index.html"
}

write_documented_project() {
  local project="$1"
  write_project "$project"
  cat >"$project/src/lib.rs" <<'RS'
#[doc = env!("DOC_GREETING")]
pub fn greeting() {}
include!(concat!(env!("OUT_DIR"), "/built.rs"));
RS
  cat >"$project/build.rs" <<'RS'
fn main() {
    println!("cargo:rerun-if-env-changed=BUILD_VALUE");
    let value = std::env::var("BUILD_VALUE").unwrap();
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(
        out.join("built.rs"),
        format!("pub const BUILT: &str = {value:?};\n"),
    )
    .unwrap();
}
RS
}

# document <name> <greeting> <build value> <unrelated value>
document() {
  run env PATH="$MBX_SHIM_DIR:$PATH" \
    CARGO_TARGET_DIR="$BATS_TEST_TMPDIR/$1-target" \
    MBX_STATS_REPORT="$BATS_TEST_TMPDIR/$1.json" \
    DOC_GREETING="$2" BUILD_VALUE="$3" UNRELATED_VARIABLE="$4" CMAKE="/elsewhere/$1/cmake" \
    cargo doc --offline --no-deps --manifest-path "$BATS_TEST_TMPDIR/$1/Cargo.toml"
  assert_success
  # A bypass runs rustdoc uncached, which adds no miss and changes no page.
  run grep '"rustdoc"' "$BATS_TEST_TMPDIR/$1.json"
  assert_failure 1
}

@test "rustdoc keys only what it reads" {
  # Checkouts reached through links, with physical paths that contain the linked
  # ones, as in macOS temporary directories.
  local name physical="$BATS_TEST_TMPDIR/private$BATS_TEST_TMPDIR"
  for name in first second greeting built; do
    write_documented_project "$physical/$name"
    ln -s "$physical/$name" "$BATS_TEST_TMPDIR/$name"
  done
  "$MBX_BIN" setup >/dev/null

  document first doc-greeting-one built-one unrelated-value-one
  # Unrelated variables differ between machines and jobs.
  document second doc-greeting-one built-one unrelated-value-two
  run grep -E '"misses"[[:space:]]*:[[:space:]]*0' "$BATS_TEST_TMPDIR/second.json"
  assert_success
  run grep -r -e unrelated-value-one -e unrelated-value-two -e UNRELATED_VARIABLE "$MBX_CACHE_DIR"
  assert_failure 1

  document greeting doc-greeting-two built-one unrelated-value-one
  assert_file_contains "$BATS_TEST_TMPDIR/greeting-target/doc/fixture/fn.greeting.html" doc-greeting-two

  document built doc-greeting-one built-two unrelated-value-one
  assert_file_contains "$BATS_TEST_TMPDIR/built-target/doc/fixture/constant.BUILT.html" built-two
}

@test "path installs preserve build fingerprints with shared target directories" {
  # Use Cargo’s per-crate status lines to detect unexpected rebuilds.
  export MBX_DISPLAY=plain
  unset CC CXX HOST_CC HOST_CXX RUSTC_WRAPPER CARGO_TARGET_DIR
  export MBX_CC=true
  local project="$BATS_TEST_TMPDIR/install-project"
  write_project "$project"
  cat >"$project/src/main.rs" <<'RS'
fn main() {}
RS
  cat >"$project/build.rs" <<'RS'
use std::io::Write;
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=HOST_CC");
    assert!(!std::env::var("HOST_CC").unwrap().is_empty());
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("build-runs");
    writeln!(std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap(), "run").unwrap();
}
RS
  "$MBX_BIN" setup >/dev/null
  export PATH="$MBX_SHIM_DIR:$PATH"
  export CARGO_LOG=cargo::core::compiler::fingerprint=info
  cd "$project"
  run cargo build --release --offline
  assert_success

  run cargo install --offline --locked --path . --target-dir target --root "$BATS_TEST_TMPDIR/installed"
  assert_success
  refute_output --partial 'EnvVarChanged'
  refute_output --partial 'Compiling fixture'

  # Source discovery must also work when there is no Cargo.toml in cwd.
  cd "$BATS_TEST_TMPDIR"
  run env CARGO_TARGET_DIR=install-project/target cargo install --offline --locked --path=install-project --root "$BATS_TEST_TMPDIR/installed"
  assert_success
  refute_output --partial 'Compiling fixture'
  run env CARGO_BUILD_TARGET_DIR=install-project/target cargo install --offline --locked --path install-project --root "$BATS_TEST_TMPDIR/installed"
  assert_success
  refute_output --partial 'Compiling fixture'
  run cargo install --offline --locked --path install-project --root "$BATS_TEST_TMPDIR/installed"
  assert_success
  refute_output --partial 'Compiling fixture'

  cd "$project"
  run cargo build --release --offline
  assert_success
  refute_output --partial 'Compiling fixture'
  run cat "$project/build-runs"
  assert_output 'run'
  assert_file_executable "$BATS_TEST_TMPDIR/installed/bin/fixture"
}
