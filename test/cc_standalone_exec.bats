#!/usr/bin/env bats

setup() {
  load "test_helper/common_setup"
  _common_setup

  # An inherited compiler choice or policy would make the fixture prove the
  # environment rather than the shims.
  unset MBX_CC MBX_CC_STORE_PATH_SPECIFIC CC CXX HOST_CC HOST_CXX TARGET_CC TARGET_CXX
  unset MBX_REAL_CC MBX_REAL_CXX MBX_CC_SHIM_COMPILERS CI
  export MBX_CACHE_DIR="$BATS_TEST_TMPDIR/store"

  if ! cc -v >/dev/null 2>&1; then
    skip "no C compiler is available"
  fi
  if ! command -v make >/dev/null 2>&1; then
    skip "make is not available"
  fi
}

# Lay the fixture down at $1: one C file compiled by make's default rules,
# plus a link step the cache must pass through untouched.
write_project() {
  mkdir -p "$1/src" "$1/include"
  echo 'int hello_value(void);' >"$1/include/hello.h"
  cat >"$1/src/hello.c" <<'EOF'
#include "hello.h"
int hello_value(void) { return 7; }
EOF
  cat >"$1/src/main.c" <<'EOF'
#include "hello.h"
int main(void) { return hello_value() == 7 ? 0 : 1; }
EOF
  cat >"$1/Makefile" <<'EOF'
CFLAGS = -O2 -Iinclude

hello: hello.o main.o
	$(CC) -o $@ hello.o main.o

hello.o: src/hello.c include/hello.h
	$(CC) $(CFLAGS) -c -o $@ src/hello.c

main.o: src/main.c include/hello.h
	$(CC) $(CFLAGS) -c -o $@ src/main.c
EOF
  # The identity a second checkout must reproduce: worktrees share a manifest
  # through the lockfile digest when one exists.
  echo 'version = 4' >"$1/Cargo.lock"
}

@test "a make build's C objects restore into a second checkout" {
  local first="$BATS_TEST_TMPDIR/first"
  local second="$BATS_TEST_TMPDIR/second"
  local cold_report="$BATS_TEST_TMPDIR/cold.json"
  local warm_report="$BATS_TEST_TMPDIR/warm.json"
  write_project "$first"
  write_project "$second"

  (cd "$first" && MBX_STATS_REPORT="$cold_report" "$MBX_BIN" exec make hello)
  run grep -E '"hits"[[:space:]]*:[[:space:]]*0' "$cold_report"
  assert_success
  assert_file_exists "$first/hello.o"
  "$first/hello"

  # A distinct directory shares nothing but the store, so a hit here proves
  # the key survived the path change.
  (cd "$second" && MBX_STATS_REPORT="$warm_report" "$MBX_BIN" exec make hello)
  run grep -E '"hits"[[:space:]]*:[[:space:]]*2' "$warm_report"
  assert_success
  run cmp "$first/hello.o" "$second/hello.o"
  assert_success
  run cmp "$first/main.o" "$second/main.o"
  assert_success
  # The link is not cached; it must still have produced a working binary.
  "$second/hello"
}

@test "a double dash reaches the command" {
  local project="$BATS_TEST_TMPDIR/dashes"
  write_project "$project"
  cd "$project"

  # `cmake --build build -- -j8` passes -j8 to the underlying tool, so a
  # delimiter the argument parser swallowed would change what ran.
  run "$MBX_BIN" exec /bin/echo a -- b
  assert_success
  assert_line 'a -- b'

  # One that separates exec's own options from the command belongs to exec,
  # and running it as the program would fail.
  run "$MBX_BIN" exec -- /bin/echo hi
  assert_success
  assert_line 'hi'

  run "$MBX_BIN" exec --project-root "$project" -- /bin/echo ok
  assert_success
  assert_line 'ok'

  # An option exec knows, named after the command, belongs to the command.
  run "$MBX_BIN" exec /bin/echo --project-root x
  assert_success
  assert_line '--project-root x'
}

@test "a configured build directory outlives the session that configured it" {
  if ! command -v cmake >/dev/null 2>&1; then
    skip "cmake is not available"
  fi
  local project="$BATS_TEST_TMPDIR/configured"
  mkdir -p "$project"
  cat >"$project/CMakeLists.txt" <<'EOF'
cmake_minimum_required(VERSION 3.20)
project(probe C)
add_executable(probe main.c)
EOF
  echo 'int main(void) { return 0; }' >"$project/main.c"
  cd "$project"

  run "$MBX_BIN" exec cmake -S . -B build
  assert_success

  # CMake records the compiler it resolved by absolute path. A shim directory
  # belonging to the session would leave this naming one that is already gone.
  local recorded
  recorded="$(grep -E '^CMAKE_C_COMPILER:' build/CMakeCache.txt | cut -d= -f2)"
  assert_file_exists "$recorded"

  # And that recorded path still builds when nothing runs it under mbx.
  touch main.c
  run cmake --build build
  assert_success
  assert_file_exists build/probe
}

# Lay a two-language CMake project down at $1.
write_cmake_project() {
  mkdir -p "$1"
  cat >"$1/CMakeLists.txt" <<'EOF'
cmake_minimum_required(VERSION 3.20)
project(probe C CXX)
option(PROBE_OPTION "" OFF)
add_executable(probe main.c helper.cpp)
EOF
  echo 'int helper(void); int main(void) { return helper(); }' >"$1/main.c"
  echo 'extern "C" int helper(void) { return 0; }' >"$1/helper.cpp"
}

@test "a CMake build directory configured without mbx is cached once reconfigured under it" {
  command -v cmake >/dev/null 2>&1 || skip "cmake is not available"
  command -v c++ >/dev/null 2>&1 || skip "no C++ compiler is available"
  local project="$BATS_TEST_TMPDIR/cmake-existing"
  local report="$BATS_TEST_TMPDIR/cmake-existing.json"
  write_cmake_project "$project"
  cd "$project"

  cmake -S . -B build -DPROBE_OPTION=ON >/dev/null
  local compiler
  compiler="$(grep -E '^CMAKE_C_COMPILER:' build/CMakeCache.txt)"

  run "$MBX_BIN" exec cmake -S . -B build
  assert_success
  # The launchers join the cache without replacing the recorded compiler, so
  # CMake keeps the configuration it already had.
  run grep -E '^CMAKE_C_COMPILER_LAUNCHER:.*mbx-cmake-launch-c$' build/CMakeCache.txt
  assert_success
  run grep -E '^CMAKE_CXX_COMPILER_LAUNCHER:.*mbx-cmake-launch-cxx$' build/CMakeCache.txt
  assert_success
  run grep -Fx "$compiler" build/CMakeCache.txt
  assert_success
  run grep -Fx 'PROBE_OPTION:BOOL=ON' build/CMakeCache.txt
  assert_success

  "$MBX_BIN" exec cmake --build build
  cmake --build build --target clean >/dev/null
  MBX_STATS_REPORT="$report" "$MBX_BIN" exec cmake --build build
  run grep -E '"hits"[[:space:]]*:[[:space:]]*2' "$report"
  assert_success
  build/probe

  # Outside mbx the launchers stand aside.
  cmake --build build --target clean >/dev/null
  run cmake --build build
  assert_success
  build/probe
}

@test "a compiler a CMake build names by path is cached" {
  command -v cmake >/dev/null 2>&1 || skip "cmake is not available"
  command -v c++ >/dev/null 2>&1 || skip "no C++ compiler is available"
  local project="$BATS_TEST_TMPDIR/cmake-named"
  local report="$BATS_TEST_TMPDIR/cmake-named.json"
  write_cmake_project "$project"
  cd "$project"

  # An absolute path never reaches the compiler shims on PATH.
  "$MBX_BIN" exec cmake -S . -B build \
    "-DCMAKE_C_COMPILER=$(command -v cc)" "-DCMAKE_CXX_COMPILER=$(command -v c++)" >/dev/null
  "$MBX_BIN" exec cmake --build build
  cmake --build build --target clean >/dev/null
  MBX_STATS_REPORT="$report" "$MBX_BIN" exec cmake --build build
  run grep -E '"hits"[[:space:]]*:[[:space:]]*2' "$report"
  assert_success
  build/probe
}

@test "a CMake configure is cached with no unversioned compiler on PATH" {
  command -v cmake >/dev/null 2>&1 || skip "cmake is not available"
  command -v c++ >/dev/null 2>&1 || skip "no C++ compiler is available"
  local project="$BATS_TEST_TMPDIR/cmake-no-shims"
  local report="$BATS_TEST_TMPDIR/cmake-no-shims.json"
  local tools="$BATS_TEST_TMPDIR/tools"
  local cc_path cxx_path directory entry name
  cc_path="$(command -v cc)"
  cxx_path="$(command -v c++)"
  # Everything on PATH but the names mbx exec would shim, so it installs none.
  # CMake by its real path: a version manager's shim may not survive the move.
  mkdir -p "$tools"
  echo 'message("${CMAKE_COMMAND}")' >"$BATS_TEST_TMPDIR/where.cmake"
  ln -s "$(cmake -P "$BATS_TEST_TMPDIR/where.cmake" 2>&1)" "$tools/cmake"
  IFS=: read -ra directories <<<"$PATH"
  for directory in "${directories[@]}"; do
    for entry in "$directory"/*; do
      name="${entry##*/}"
      case "$name" in cc | c++ | gcc | g++ | clang | clang++) continue ;; esac
      if [[ -f "$entry" && -x "$entry" && ! -e "$tools/$name" ]]; then
        ln -s "$entry" "$tools/$name"
      fi
    done
  done
  write_cmake_project "$project"
  cd "$project"

  PATH="$tools" "$MBX_BIN" exec cmake -S . -B build \
    "-DCMAKE_C_COMPILER=$cc_path" "-DCMAKE_CXX_COMPILER=$cxx_path" >/dev/null
  run grep -E '^CMAKE_C_COMPILER_LAUNCHER:.*mbx-cmake-launch-c$' build/CMakeCache.txt
  assert_success
  PATH="$tools" "$MBX_BIN" exec cmake --build build
  PATH="$tools" cmake --build build --target clean >/dev/null
  PATH="$tools" MBX_STATS_REPORT="$report" "$MBX_BIN" exec cmake --build build
  run grep -E '"hits"[[:space:]]*:[[:space:]]*2' "$report"
  assert_success
  build/probe
}

@test "a CMake launcher the caller chose is kept" {
  command -v cmake >/dev/null 2>&1 || skip "cmake is not available"
  command -v c++ >/dev/null 2>&1 || skip "no C++ compiler is available"
  local project="$BATS_TEST_TMPDIR/cmake-user-launcher"
  write_cmake_project "$project"
  cd "$project"

  # On the command line.
  "$MBX_BIN" exec cmake -S . -B build -DCMAKE_C_COMPILER_LAUNCHER=env >/dev/null
  run grep -Fx 'CMAKE_C_COMPILER_LAUNCHER:UNINITIALIZED=env' build/CMakeCache.txt
  assert_success
  # The other language still gets mbx's.
  run grep -E '^CMAKE_CXX_COMPILER_LAUNCHER:.*mbx-cmake-launch-cxx$' build/CMakeCache.txt
  assert_success

  # Exported, as CMake itself would read it into a fresh cache.
  CMAKE_C_COMPILER_LAUNCHER=env "$MBX_BIN" exec cmake -S . -B exported >/dev/null
  run grep -E '^CMAKE_C_COMPILER_LAUNCHER:[A-Z]+=env$' exported/CMakeCache.txt
  assert_success

  # Already in a cache configured without mbx, and kept on reconfiguring.
  cmake -S . -B cached -DCMAKE_C_COMPILER_LAUNCHER:STRING=env >/dev/null
  "$MBX_BIN" exec cmake -S . -B cached >/dev/null
  run grep -Fx 'CMAKE_C_COMPILER_LAUNCHER:STRING=env' cached/CMakeCache.txt
  assert_success
  run "$MBX_BIN" exec cmake --build cached
  assert_success
  cached/probe
}

@test "a clang-cl alias of the clang shim runs clang in cl mode" {
  if ! command -v clang >/dev/null 2>&1; then
    skip "clang is not available"
  fi
  local project="$BATS_TEST_TMPDIR/alias"
  mkdir -p "$project/bin"
  cd "$project"

  # cargo-xwin links `clang-cl` to whichever `clang` is first on `PATH`, which
  # under `mbx exec` is the shim. `/?` is help only in cl mode.
  # shellcheck disable=SC2016 # expanded by the inner shell
  run "$MBX_BIN" exec sh -c 'ln -s "$(command -v clang)" bin/clang-cl && bin/clang-cl "/?"'
  assert_success
  assert_output --partial 'CL.EXE COMPATIBILITY OPTIONS'

  # The alias still works once the session that made it is gone.
  run bin/clang-cl "/?"
  assert_success
  assert_output --partial 'CL.EXE COMPATIBILITY OPTIONS'
}

@test "clang with linker options in its configuration file caches compiles" {
  if ! command -v clang >/dev/null 2>&1; then
    skip "clang is not available"
  fi
  local project="$BATS_TEST_TMPDIR/configured" config="$BATS_TEST_TMPDIR/config"
  local bin="$BATS_TEST_TMPDIR/bin" report="$BATS_TEST_TMPDIR/report.json"
  mkdir -p "$project" "$config" "$bin"
  printf '#!/bin/sh\nexec "%s" "--config-user-dir=%s" "$@"\n' \
    "$(command -v clang)" "$config" >"$bin/clang"
  chmod +x "$bin/clang"
  printf -- '-Wl,-z,relro\n-Xlinker --as-needed\n-DVALUE=1\n' >"$config/clang.cfg"
  if [[ "$("$bin/clang" -### -v 2>&1)" != *"Configuration file: $config/clang.cfg"* ]]; then
    skip "this clang does not read a configuration file from --config-user-dir"
  fi
  export PATH="$bin:$PATH"
  cd "$project"
  echo 'int value(void) { return VALUE; }' >value.c

  compile_hits() {
    rm -f value.o
    MBX_STATS_REPORT="$report" "$MBX_BIN" exec clang -c value.c -o value.o 2>/dev/null || return
    grep -oE '"hits"[[:space:]]*:[[:space:]]*[0-9]+' "$report" | head -n 1 | grep -oE '[0-9]+$'
  }

  run compile_hits
  assert_success
  assert_output 0
  run compile_hits
  assert_success
  assert_output 1

  printf -- '-Wl,-z,relro\n-Xlinker --as-needed\n-DVALUE=2\n' >"$config/clang.cfg"
  run compile_hits
  assert_success
  assert_output 0
  run compile_hits
  assert_success
  assert_output 1
}

@test "a header added to a directory a Clang configuration file names is noticed" {
  if ! command -v clang >/dev/null 2>&1; then
    skip "clang is not available"
  fi
  local project="$BATS_TEST_TMPDIR/searched" config="$BATS_TEST_TMPDIR/config"
  local bin="$BATS_TEST_TMPDIR/bin" report="$BATS_TEST_TMPDIR/report.json"
  mkdir -p "$project/src" "$project/first" "$project/second" "$config" "$bin"
  printf '#!/bin/sh\nexec "%s" "--config-user-dir=%s" "$@"\n' \
    "$(command -v clang)" "$config" >"$bin/clang"
  chmod +x "$bin/clang"
  # One is relative to the directory the compiler runs in, one is outside the
  # project, and one does not exist.
  mkdir "$BATS_TEST_TMPDIR/outside"
  printf -- '-Ifirst\n-isystem %s\n-I%s\n-Imissing\n' \
    "$project/second" "$BATS_TEST_TMPDIR/outside" >"$config/clang.cfg"
  if [[ "$("$bin/clang" -### -v 2>&1)" != *"Configuration file: $config/clang.cfg"* ]]; then
    skip "this clang does not read a configuration file from --config-user-dir"
  fi
  export PATH="$bin:$PATH"
  cd "$project"
  printf '#include "value.h"\nint value(void) { return VALUE; }\n' >src/value.c
  echo '#define VALUE 1111' >second/value.h

  compile_hits() {
    rm -f value.o
    MBX_STATS_REPORT="$report" "$MBX_BIN" exec clang -c src/value.c -o value.o 2>/dev/null || return
    grep -oE '"hits"[[:space:]]*:[[:space:]]*[0-9]+' "$report" | head -n 1 | grep -oE '[0-9]+$'
  }

  run compile_hits
  assert_success
  assert_output 0
  run compile_hits
  assert_success
  assert_output 1

  # Clang takes this one from now on.
  echo '#define VALUE 2222' >first/value.h
  run compile_hits
  assert_success
  assert_output 0
  clang -c src/value.c -o direct.o
  run cmp value.o direct.o
  assert_success
  run compile_hits
  assert_success
  assert_output 1
}

@test "a sysroot directory in a Clang configuration file compiles without the cache" {
  if ! command -v clang >/dev/null 2>&1; then
    skip "clang is not available"
  fi
  local project="$BATS_TEST_TMPDIR/rooted" config="$BATS_TEST_TMPDIR/config"
  local bin="$BATS_TEST_TMPDIR/bin"
  mkdir -p "$project/src" "$project/root/first" "$project/second" "$config" "$bin"
  printf '#!/bin/sh\nexec "%s" "--config-user-dir=%s" "$@"\n' \
    "$(command -v clang)" "$config" >"$bin/clang"
  chmod +x "$bin/clang"
  printf -- '-isysroot %s\n-I=/first\n-I%s\n' \
    "$project/root" "$project/second" >"$config/clang.cfg"
  if [[ "$("$bin/clang" -### -v 2>&1)" != *"Configuration file: $config/clang.cfg"* ]]; then
    skip "this clang does not read a configuration file from --config-user-dir"
  fi
  export PATH="$bin:$PATH"
  cd "$project"
  printf '#include "value.h"\nint value(void) { return VALUE; }\n' >src/value.c
  echo '#define VALUE 1111' >second/value.h
  "$MBX_BIN" exec clang -c src/value.c -o value.o

  # Clang takes this one from now on.
  echo '#define VALUE 2222' >root/first/value.h
  rm value.o
  run "$MBX_BIN" exec clang -c src/value.c -o value.o
  assert_success
  # Not a bypass, which would not take its turn with other builds.
  assert_output --partial "0 hits, 0 misses, 1 not looked up"
  clang -c src/value.c -o direct.o
  run cmp value.o direct.o
  assert_success
}

@test "identifying clang leaves a.out alone when its configuration file links" {
  if ! command -v clang >/dev/null 2>&1; then
    skip "clang is not available"
  fi
  local project="$BATS_TEST_TMPDIR/linking" config="$BATS_TEST_TMPDIR/config"
  local bin="$BATS_TEST_TMPDIR/bin" options
  mkdir -p "$project" "$config" "$bin"
  printf '#!/bin/sh\nexec "%s" "--config-user-dir=%s" "$@"\n' \
    "$(command -v clang)" "$config" >"$bin/clang"
  chmod +x "$bin/clang"
  echo 'int main(void) { return 0; }' >"$config/main.c"
  clang -c "$config/main.c" -o "$config/main.o"
  : >"$config/clang.cfg"
  if [[ "$("$bin/clang" -### -v 2>&1)" != *"Configuration file: $config/clang.cfg"* ]]; then
    skip "this clang does not read a configuration file from --config-user-dir"
  fi
  export PATH="$bin:$PATH"
  cd "$project"
  echo 'int value(void) { return 1; }' >value.c

  # The first link fails for want of a main function, and the second succeeds.
  for options in -lm "-Wl,$config/main.o"; do
    echo "$options" >"$config/clang.cfg"
    rm -f a.out value.o
    run "$MBX_BIN" exec clang -c value.c -o value.o
    assert_success
    assert [ -f value.o ]
    assert [ ! -e a.out ]

    echo 'kept' >a.out
    echo "$options -DAGAIN" >"$config/clang.cfg"
    run "$MBX_BIN" exec clang -c value.c -o value.o
    assert_success
    assert_equal "$(cat a.out)" kept
  done
}

@test "a Clang configuration file added during a build is noticed in a custom directory" {
  if ! command -v clang >/dev/null 2>&1; then
    skip "clang is not available"
  fi
  local project="$BATS_TEST_TMPDIR/added" bin="$BATS_TEST_TMPDIR/bin" selected
  local report="$BATS_TEST_TMPDIR/report.json"
  export USER_CONFIG="$BATS_TEST_TMPDIR/user" SYSTEM_CONFIG="$BATS_TEST_TMPDIR/system"
  TARGET="--target=$(clang -dumpmachine)"
  export TARGET
  mkdir -p "$project" "$bin" "$USER_CONFIG" "$SYSTEM_CONFIG"
  printf -- '-Wl,-z,relro\n-DVALUE=1\n' >"$SYSTEM_CONFIG/profile.cfg"
  export PATH="$bin:$PATH"
  local real
  real="$(PATH="${PATH#"$bin:"}" command -v clang)"
  cd "$project"
  echo 'int value(void) { return VALUE; }' >value.c

  # A wrapper chooses the directories for every call, or only for a target.
  for selected in '*' '*--target=*'; do
    export MBX_CACHE_DIR="$BATS_TEST_TMPDIR/store-${#selected}"
    rm -f "$USER_CONFIG/profile.cfg"
    cat >"$bin/clang" <<EOF
#!/bin/sh
case "\$*" in
$selected) exec "$real" "--config-user-dir=$USER_CONFIG" "--config-system-dir=$SYSTEM_CONFIG" --config profile.cfg "\$@" ;;
esac
exec "$real" "\$@"
EOF
    chmod +x "$bin/clang"
    if [[ "$("$bin/clang" "$TARGET" -### -v 2>&1)" != *"Configuration file: $SYSTEM_CONFIG/profile.cfg"* ]]; then
      skip "this clang does not read a configuration file from --config-system-dir"
    fi

    # Clang prefers the user's file. One session remembers what Clang reported.
    # shellcheck disable=SC2016 # expanded by the inner shell
    MBX_STATS_REPORT="$report" run "$MBX_BIN" exec sh -ec '
      clang "$TARGET" -c value.c -o value.o
      clang "$TARGET" -c value.c -o value.o
      cp value.o one.o
      printf -- "-Wl,-z,relro\n-DVALUE=2\n" >"$USER_CONFIG/profile.cfg"
      clang "$TARGET" -c value.c -o value.o'
    assert_success
    # Only the repeated compile is a hit, and none is left uncached.
    run grep -E '"hits"[[:space:]]*:[[:space:]]*1,' "$report"
    assert_success
    run grep -E '"bypasses"[[:space:]]*:[[:space:]]*\{\}' "$report"
    assert_success
    "$bin/clang" "$TARGET" -c value.c -o expected.o
    run cmp value.o expected.o
    assert_success
    run cmp one.o value.o
    assert_failure
  done
}

@test "a relative Clang configuration directory is read from each working directory" {
  if ! command -v clang >/dev/null 2>&1; then
    skip "clang is not available"
  fi
  local root="$BATS_TEST_TMPDIR/relative" bin="$BATS_TEST_TMPDIR/bin"
  local report="$BATS_TEST_TMPDIR/report.json" real name selected
  real="$(command -v clang)"
  mkdir -p "$bin" "$root/a/config" "$root/b/config"
  for name in a b; do
    printf '#ifndef VALUE\n#define VALUE 0\n#endif\nint value(void) { return VALUE; }\n' >"$root/$name/value.c"
  done
  echo '-DVALUE=1' >"$root/a/config/clang.cfg"
  export PATH="$bin:$PATH"
  cd "$root"

  # A wrapper names the directory everywhere, or only in some directories.
  for selected in '*' '*/b'; do
    export MBX_CACHE_DIR="$BATS_TEST_TMPDIR/store-${#selected}"
    echo '-DVALUE=2' >b/config/clang.cfg
    cat >"$bin/clang" <<EOF
#!/bin/sh
case "\$(pwd)" in
$selected) exec "$real" --config-user-dir=config "\$@" ;;
esac
exec "$real" "\$@"
EOF
    chmod +x "$bin/clang"
    if [[ "$(cd b && "$bin/clang" -v 2>&1)" != *"Configuration file: $root/b/config/clang.cfg"* ]]; then
      skip "this clang does not read a configuration file from --config-user-dir"
    fi

    MBX_STATS_REPORT="$report" run "$MBX_BIN" exec sh -ec '
      (cd a && clang -c value.c -o value.o)
      (cd b && clang -c value.c -o value.o)
      (cd b && clang -c value.c -o value.o)
      echo -DVALUE=3 >b/config/clang.cfg
      (cd b && clang -c value.c -o value.o)'
    assert_success
    # Only the repeated compile is a hit, and none is left uncached.
    run grep -E '"hits"[[:space:]]*:[[:space:]]*1,' "$report"
    assert_success
    run grep -E '"bypasses"[[:space:]]*:[[:space:]]*\{\}' "$report"
    assert_success
    (cd b && "$bin/clang" -c value.c -o expected.o)
    run cmp b/value.o b/expected.o
    assert_success
  done
}

@test "a failing command's exit code passes through" {
  local project="$BATS_TEST_TMPDIR/failing"
  write_project "$project"
  echo 'this is not C' >"$project/src/hello.c"

  (cd "$project" && ! "$MBX_BIN" exec make hello)
}

@test "a compiler wrapper that searches PATH for the compiler does not find the shim" {
  # ccache's masquerade links (/usr/lib/ccache/cc) look the compiler up on PATH
  # again, skipping only themselves. With mbx's shim directory ahead of the real
  # compiler they used to land on the shim, which ran them again, until the
  # machine ran out of processes.
  local wrapper="$BATS_TEST_TMPDIR/wrapper" real="$BATS_TEST_TMPDIR/real"
  mkdir -p "$wrapper" "$real"
  cat >"$real/cc" <<'EOF'
#!/bin/sh
echo reached-real-cc
EOF
  cat >"$wrapper/cc" <<'EOF'
#!/bin/sh
self=$(dirname "$0")
# Bounded so a regression fails here rather than running away.
count=$(($(cat "$self/count" 2>/dev/null || echo 0) + 1))
echo "$count" >"$self/count"
if [ "$count" -gt 20 ]; then
  echo "wrapper was re-entered $count times" >&2
  exit 1
fi
old_ifs=$IFS
IFS=:
for dir in $PATH; do
  [ "$dir" = "$self" ] && continue
  if [ -x "$dir/cc" ]; then
    IFS=$old_ifs
    exec "$dir/cc" "$@"
  fi
done
echo "wrapper found no compiler" >&2
exit 1
EOF
  chmod +x "$real/cc" "$wrapper/cc"

  run env MBX_CC=1 PATH="$wrapper:$real:$PATH" "$MBX_BIN" exec sh -c 'cc -c nothing.c'
  assert_success
  assert_output --partial "reached-real-cc"
}

@test "MBX_CC=0 runs the command plainly" {
  local project="$BATS_TEST_TMPDIR/plain"
  write_project "$project"

  (cd "$project" && MBX_CC=0 "$MBX_BIN" exec make hello)
  assert_file_exists "$project/hello.o"
  "$project/hello"
  # Nothing was cached, so no store was ever created.
  assert_not_exists "$MBX_CACHE_DIR"
}

@test "gdb and full debug objects restore across checkouts and invalidate on source changes" {
  local flag
  for flag in -ggdb -gfull; do
    # GCC does not support Apple's -gfull; exercise it wherever the driver does.
    echo 'int probe(void) { return 0; }' >"$BATS_TEST_TMPDIR/probe.c"
    if ! cc "$flag" -c "$BATS_TEST_TMPDIR/probe.c" -o "$BATS_TEST_TMPDIR/probe.o" 2>/dev/null; then
      continue
    fi
    local first="$BATS_TEST_TMPDIR/first-$flag"
    local second="$BATS_TEST_TMPDIR/second-$flag"
    local report="$BATS_TEST_TMPDIR/report-$flag.json"
    write_project "$first"
    write_project "$second"
    (cd "$first" && "$MBX_BIN" exec make "CFLAGS=$flag -Iinclude" hello)
    (cd "$second" && MBX_STATS_REPORT="$report" "$MBX_BIN" exec make "CFLAGS=$flag -Iinclude" hello)
    run grep -E '"hits"[[:space:]]*:[[:space:]]*2' "$report"
    assert_success
    run cmp "$first/hello.o" "$second/hello.o"
    assert_success
    "$second/hello"

    # A sampled fresh compiler run must reproduce the cached debug objects.
    rm "$second/hello.o" "$second/main.o"
    (cd "$second" && MBX_VERIFY=0 MBX_VERIFY_SAMPLE_RATE=100 MBX_STATS_REPORT="$report" "$MBX_BIN" exec make "CFLAGS=$flag -Iinclude" hello)
    run grep -E '"verifications"[[:space:]]*:[[:space:]]*2' "$report"
    assert_success
    run grep -E '"divergences"[[:space:]]*:[[:space:]]*0' "$report"
    assert_success
    "$second/hello"

    echo 'int hello_value(void) { return 9; }' >"$second/src/hello.c"
    rm "$second/hello.o" "$second/hello"
    (cd "$second" && MBX_STATS_REPORT="$report" "$MBX_BIN" exec make "CFLAGS=$flag -Iinclude" hello)
    run grep -E '"hits"[[:space:]]*:[[:space:]]*0' "$report"
    assert_success
    run "$second/hello"
    assert_failure
  done
}

@test "named preprocessor output restores exact text and tracks changed headers" {
  local project="$BATS_TEST_TMPDIR/preprocess"
  local report="$BATS_TEST_TMPDIR/preprocess.json"
  mkdir -p "$project/include"
  echo '#define VALUE 7' >"$project/include/value.h"
  cat >"$project/main.c" <<'SOURCE'
#include "value.h"
const char *source = __FILE__;
int value = VALUE;
SOURCE
  # Absolute input/header paths deliberately exercise line markers that must
  # retain their exact spelling in the cached text.
  local source="$project/main.c"
  local include="$project/include"
  (cd "$project" && cc -E "$source" -I"$include" -o reference.i)
  (cd "$project" && "$MBX_BIN" exec cc -E "$source" -I"$include" -o result.i)
  run cmp "$project/reference.i" "$project/result.i"
  assert_success
  rm "$project/result.i"
  (cd "$project" && MBX_STATS_REPORT="$report" "$MBX_BIN" exec cc -E "$source" -I"$include" -o result.i)
  run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$report"
  assert_success
  run cmp "$project/reference.i" "$project/result.i"
  assert_success

  # Changing only a header must invalidate a warm prediction.
  echo '#define VALUE 9' >"$project/include/value.h"
  (cd "$project" && cc -E "$source" -I"$include" -o reference.i)
  rm "$project/result.i"
  (cd "$project" && MBX_STATS_REPORT="$report" "$MBX_BIN" exec cc -E "$source" -I"$include" -o result.i)
  run grep -E '"hits"[[:space:]]*:[[:space:]]*0' "$report"
  assert_success
  run cmp "$project/reference.i" "$project/result.i"
  assert_success

  # A caller's explicit dependency file is regenerated on a hit. Its target
  # must match the real driver (GCC and Clang differ under -E).
  (cd "$project" && cc -E "$source" -I"$include" -o deps.i -MD -MF reference.d)
  local expected_target
  expected_target=$(sed -n '1s/:.*//p' "$project/reference.d")
  rm "$project/deps.i"
  (cd "$project" && "$MBX_BIN" exec cc -E "$source" -I"$include" -o deps.i -MD -MF deps.d)
  rm "$project/deps.i" "$project/deps.d"
  (cd "$project" && MBX_STATS_REPORT="$report" "$MBX_BIN" exec cc -E "$source" -I"$include" -o deps.i -MD -MF deps.d)
  run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$report"
  assert_success
  run grep 'value.h' "$project/deps.d"
  assert_success
  run grep -F "$expected_target:" "$project/deps.d"
  assert_success
  run cmp "$project/reference.i" "$project/deps.i"
  assert_success

  # Stdout still goes through the real compiler transparently.
  (cd "$project" && cc -E "$source" -I"$include" >stdout.reference)
  (cd "$project" && "$MBX_BIN" exec cc -E "$source" -I"$include" >stdout.actual)
  run cmp "$project/stdout.reference" "$project/stdout.actual"
  assert_success
}

@test "C++ preprocessing without line markers restores from the cache" {
  command -v c++ >/dev/null || skip "no C++ compiler is available"
  local project="$BATS_TEST_TMPDIR/preprocess-cxx"
  local report="$BATS_TEST_TMPDIR/preprocess-cxx.json"
  mkdir -p "$project/src"
  cat >"$project/src/main.cpp" <<'SOURCE'
#ifdef __cplusplus
template <typename T> T twice(T value) { return value + value; }
#else
#error expected C++ preprocessing
#endif
SOURCE
  (cd "$project" && c++ -E -P src/main.cpp -o expected.ii)
  (cd "$project" && "$MBX_BIN" exec c++ -E -P src/main.cpp -o result.ii)
  rm "$project/result.ii"
  (cd "$project" && MBX_STATS_REPORT="$report" "$MBX_BIN" exec c++ -E -P src/main.cpp -o result.ii)
  run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$report"
  assert_success
  run cmp "$project/expected.ii" "$project/result.ii"
  assert_success
}

@test "a divergent C verification preserves its cached result and writes caller dependencies" {
  local project="$BATS_TEST_TMPDIR/verify-stream"
  local compiler="$BATS_TEST_TMPDIR/compiler"
  local real_cc
  real_cc="$(command -v cc)"
  write_project "$project"
  mkdir -p "$compiler"
  cat >"$compiler/cc" <<'SCRIPT'
#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = -c ]; then
    echo "$MBX_TEST_CC_MESSAGE" >&2
    break
  fi
done
exec "$MBX_TEST_REAL_CC" "$@"
SCRIPT
  chmod +x "$compiler/cc"
  export MBX_TEST_REAL_CC="$real_cc"
  export PATH="$compiler:$PATH"
  cd "$project"
  run env MBX_TEST_CC_MESSAGE=cached "$MBX_BIN" exec make 'CFLAGS=-O2 -Iinclude -MMD -MF hello.d' hello.o
  assert_success
  rm hello.o hello.d
  run env MBX_CACHE_EXPORT_GROUP=verify-audit MBX_TEST_CC_MESSAGE=verified MBX_VERIFY=1 "$MBX_BIN" exec make 'CFLAGS=-O2 -Iinclude -MMD -MF hello.d' hello.o
  assert_success
  assert_output --partial 'shadow verification diverged'
  refute_output --partial 'result was not published'
  run "$MBX_BIN" cache export --group verify-audit "$BATS_TEST_TMPDIR/audit.tar"
  assert_success
  assert_output --partial "exported 1 actions"
  assert_file_exists "$BATS_TEST_TMPDIR/audit.tar"
  assert_file_exists hello.d
  rm hello.o hello.d
  run env MBX_TEST_CC_MESSAGE=unused "$MBX_BIN" exec make 'CFLAGS=-O2 -Iinclude -MMD -MF hello.d' hello.o
  assert_success
  assert_line 'cached'
  refute_line 'unused'
  refute_line 'verified'
  assert_file_exists hello.d
}

@test "objects retaining absolute source paths cache without leaking another checkout's FILE string" {
  local first="$BATS_TEST_TMPDIR/first"
  local second="$BATS_TEST_TMPDIR/second"
  local project report
  for project in "$first" "$second"; do
    mkdir -p "$project/out"
    echo 'version = 4' >"$project/Cargo.lock"
    cat >"$project/source.c" <<'SOURCE'
extern int puts(const char *);
int main(void) { puts(__FILE__); return 0; }
SOURCE
  done

  for project in "$first" "$second"; do
    report="$project-cold.json"
    (cd "$project" && MBX_STATS_REPORT="$report" "$MBX_BIN" exec cc -g -c "$project/source.c" -o out/source.o)
    if [[ "$project" == "$second" ]]; then
      cd "$project"
      run "$MBX_BIN" explain --last
      assert_success
      assert_output --partial 'this C object embeds absolute paths'
      refute_output --partial 'no cache misses were recorded'
    fi
    # Identical source and normalized arguments must not reuse the other path.
    run grep -E '"hits"[[:space:]]*:[[:space:]]*0' "$report"
    assert_success
    rm "$project/out/source.o"
    report="$project-warm.json"
    (cd "$project" && MBX_STATS_REPORT="$report" "$MBX_BIN" exec cc -g -c "$project/source.c" -o out/source.o)
    run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$report"
    assert_success
    cc "$project/out/source.o" -o "$project-show-path"
    run "$project-show-path"
    assert_success
    assert_output "$project/source.c"
  done

  # Returning to the first path still finds its action after the shared
  # prediction has been refreshed by the second checkout.
  rm "$first/out/source.o"
  (cd "$first" && MBX_VERIFY=1 MBX_STATS_REPORT="$first-verify.json" "$MBX_BIN" exec cc -g -c "$first/source.c" -o out/source.o)
  run grep -E '"verifications"[[:space:]]*:[[:space:]]*1' "$first-verify.json"
  assert_success
  run grep -E '"divergences"[[:space:]]*:[[:space:]]*0' "$first-verify.json"
  assert_success
}

@test "literal paths under mapped roots outside the working directory stay isolated" {
  local project="$BATS_TEST_TMPDIR/project"
  local cargo_home report
  mkdir -p "$project/out"
  echo 'version = 4' >"$project/Cargo.lock"
  # CARGO_HOME roots are modeled independently of the working directory and
  # are not necessarily included in the injected debug-prefix maps.
  for cargo_home in "$BATS_TEST_TMPDIR/home-one" "$BATS_TEST_TMPDIR/home-two"; do
    mkdir -p "$cargo_home/registry"
    cat >"$cargo_home/registry/generated.c" <<'SOURCE'
extern int puts(const char *);
int main(void) { puts(__FILE__); return 0; }
SOURCE
  done
  for cargo_home in "$BATS_TEST_TMPDIR/home-one" "$BATS_TEST_TMPDIR/home-two"; do
    rm -f "$project/out/source.o"
    report="$cargo_home-cold.json"
    (cd "$project" && CARGO_HOME="$cargo_home" MBX_STATS_REPORT="$report" "$MBX_BIN" exec cc -g -c "$cargo_home/registry/generated.c" -o out/source.o)
    run grep -E '"hits"[[:space:]]*:[[:space:]]*0' "$report"
    assert_success
    rm "$project/out/source.o"
    report="$cargo_home-warm.json"
    (cd "$project" && CARGO_HOME="$cargo_home" MBX_STATS_REPORT="$report" "$MBX_BIN" exec cc -g -c "$cargo_home/registry/generated.c" -o out/source.o)
    run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$report"
    assert_success
    cc "$project/out/source.o" -o "$BATS_TEST_TMPDIR/show-path"
    run "$BATS_TEST_TMPDIR/show-path"
    assert_success
    assert_output "$cargo_home/registry/generated.c"
  done
}

@test "a stderr-only C publication conflict records a reusable prediction" {
  local project="$BATS_TEST_TMPDIR/verify-stream"
  local compiler="$BATS_TEST_TMPDIR/compiler"
  local real_cc
  real_cc="$(command -v cc)"
  write_project "$project"
  mkdir -p "$compiler"
  cat >"$compiler/cc" <<'SCRIPT'
#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = -c ]; then
    echo "$MBX_TEST_CC_MESSAGE" >&2
    break
  fi
done
exec "$MBX_TEST_REAL_CC" "$@"
SCRIPT
  chmod +x "$compiler/cc"
  export MBX_TEST_REAL_CC="$real_cc"
  export PATH="$compiler:$PATH"
  cd "$project"
  run env MBX_TEST_CC_MESSAGE=cached "$MBX_BIN" exec make 'CFLAGS=-O2 -Iinclude -MMD -MF hello.d' hello.o
  assert_success
  rm hello.o hello.d
  # Keep the existing result and blobs but omit prediction indexes, as in a
  # store whose result was published before its prediction could be recorded.
  local previous_store="$MBX_CACHE_DIR"
  export MBX_CACHE_DIR="$BATS_TEST_TMPDIR/result-only-store"
  mkdir -p "$MBX_CACHE_DIR/actions"
  cp -R "$previous_store/actions/cas" "$previous_store/actions/action-results" "$MBX_CACHE_DIR/actions/"
  run env MBX_CACHE_EXPORT_GROUP=verify-audit MBX_TEST_CC_MESSAGE=verified "$MBX_BIN" exec make 'CFLAGS=-O2 -Iinclude -MMD -MF hello.d' hello.o
  assert_success
  assert_line 'verified'
  refute_output --partial 'shadow verification diverged'
  refute_output --partial 'result was not published'
  run "$MBX_BIN" cache export --group verify-audit "$BATS_TEST_TMPDIR/audit.tar"
  assert_success
  assert_output --partial "exported 1 actions"
  assert_file_exists "$BATS_TEST_TMPDIR/audit.tar"
  assert_file_exists hello.d
  rm hello.o hello.d
  run env MBX_TEST_CC_MESSAGE=unused "$MBX_BIN" exec make 'CFLAGS=-O2 -Iinclude -MMD -MF hello.d' hello.o
  assert_success
  assert_line 'cached'
  refute_line 'unused'
  refute_line 'verified'
  assert_file_exists hello.d
}

@test "path-specific C storage can be disabled without disabling portable objects or existing hits" {
  local project="$BATS_TEST_TMPDIR/path-policy"
  mkdir -p "$project/out"
  echo 'version = 4' >"$project/Cargo.lock"
  echo 'const char *source(void) { return __FILE__; }' >"$project/source.c"
  echo 'int value(void) { return 42; }' >"$project/portable.c"
  cd "$project"
  local report="$BATS_TEST_TMPDIR/policy.json" bypass="$BATS_TEST_TMPDIR/policy.tsv"
  # Cover config-file policy through exec, without an inherited env override.
  local config_dir="$XDG_CONFIG_HOME/mbx"
  mkdir -p "$config_dir"
  echo 'cc_store_path_specific = false' >"$config_dir/config.toml"
  local attempt
  for attempt in 1 2; do
    rm -f out/source.o
    run env MBX_STATS_REPORT="$report" MBX_BYPASS_LOG="$bypass" "$MBX_BIN" exec cc -g -c "$project/source.c" -o out/source.o
    assert_success
    assert_file_exists out/source.o
    run grep -E '"stored_bytes"[[:space:]]*:[[:space:]]*0' "$report"
    assert_success
    run grep 'cc-path-specific-storage-disabled' "$bypass"
    assert_success
  done
  run env "$MBX_BIN" exec cc -c portable.c -o out/portable.o
  assert_success
  rm out/portable.o
  run env MBX_STATS_REPORT="$report" "$MBX_BIN" exec cc -c portable.c -o out/portable.o
  assert_success
  run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$report"
  assert_success
  run env MBX_CC_STORE_PATH_SPECIFIC=1 "$MBX_BIN" exec cc -g -c "$project/source.c" -o out/source.o
  assert_success
  rm out/source.o
  run env MBX_STATS_REPORT="$report" "$MBX_BIN" exec cc -g -c "$project/source.c" -o out/source.o
  assert_success
  run grep -E '"hits"[[:space:]]*:[[:space:]]*1' "$report"
  assert_success
}

# Lay a project down at $1 whose only header is found through `CPATH`.
write_cpath_project() {
  mkdir -p "$1/src" "$1/early" "$1/late"
  echo '#define VALUE 7' >"$1/late/value.h"
  cat >"$1/src/value.c" <<'SOURCE'
#include <value.h>
int main(void) { return VALUE; }
SOURCE
  cat >"$1/Makefile" <<'MAKEFILE'
.PHONY: value
value:
	$(CC) -O2 -c -o value.o src/value.c
	$(CC) -o $@ value.o
MAKEFILE
  echo 'version = 4' >"$1/Cargo.lock"
}

@test "a compile that finds its headers through CPATH is cached and follows them" {
  # Apple's /usr/bin/git and /usr/bin/python3 set CPATH for everything they
  # start, so a build run from a git hook used to compile every C file again.
  local first="$BATS_TEST_TMPDIR/first"
  local second="$BATS_TEST_TMPDIR/second"
  local report="$BATS_TEST_TMPDIR/report.json"
  write_cpath_project "$first"
  write_cpath_project "$second"
  # An absolute entry is shared when it begins with the checkout as mbx names
  # it. macOS reaches its temporary directory through /var, an alias of
  # /private/var, and an entry spelled through an alias is keyed as written.
  first="$(cd "$first" && pwd -P)"
  second="$(cd "$second" && pwd -P)"

  # Build the checkout at $1 with CPATH naming its directories $2 then $3,
  # and expect $4 cache hits and the program to exit with $5.
  build() {
    (cd "$1" && CPATH="$1/$2:$1/$3" MBX_STATS_REPORT="$report" "$MBX_BIN" exec make value)
    run grep -E "\"hits\"[[:space:]]*:[[:space:]]*$4" "$report"
    assert_success
    run "$1/value"
    assert_equal "$status" "$5"
  }

  build "$first" early late 0 7
  # Each checkout names its own directories, and they share the object.
  build "$second" early late 1 7

  # A header that appears earlier in the search path is the one the compiler
  # now reads, though every file the last compile read is unchanged.
  echo '#define VALUE 9' >"$second/early/value.h"
  build "$second" early late 0 9
  build "$second" early late 1 9

  # The order of the directories decides which header is found.
  build "$second" late early 0 7
  build "$second" late early 1 7
}

@test "a header's __FILE__ follows how CPATH spells its directory" {
  # One directory spelled two ways is two different strings in the object, so
  # a result compiled under one spelling must not be restored for the other.
  local first="$BATS_TEST_TMPDIR/first"
  local second="$BATS_TEST_TMPDIR/second"
  local report="$BATS_TEST_TMPDIR/report.json"
  local project
  for project in "$first" "$second"; do
    write_cpath_project "$project"
    echo 'static const char *const where = __FILE__;' >"$project/late/value.h"
    cat >"$project/src/value.c" <<'SOURCE'
#include <value.h>
#include <stdio.h>
int main(void) { puts(where); return 0; }
SOURCE
  done

  # Build the checkout at $1 with CPATH=$2, and expect $3 cache hits and the
  # program to print $4.
  spelled() {
    (cd "$1" && CPATH="$2" MBX_STATS_REPORT="$report" "$MBX_BIN" exec make value)
    run grep -E "\"hits\"[[:space:]]*:[[:space:]]*$3" "$report"
    assert_success
    run "$1/value"
    assert_output "$4"
  }

  spelled "$first" late 0 late/value.h
  # A relative spelling means the same in every checkout.
  spelled "$second" late 1 late/value.h
  spelled "$second" ./late 0 ./late/value.h
  spelled "$second" ./late 1 ./late/value.h
  # An absolute one names the checkout, and the object keeps it.
  spelled "$second" "$second/late" 0 "$second/late/value.h"
  spelled "$second" "$second/late" 1 "$second/late/value.h"
  spelled "$first" "$first/late" 0 "$first/late/value.h"
  spelled "$first" late 1 late/value.h
  # So does one that reaches the checkout through a symlink: the object keeps
  # the symlink's name, which no other checkout's object has.
  ln -s "$first" "$BATS_TEST_TMPDIR/link"
  spelled "$first" "$BATS_TEST_TMPDIR/link/late" 0 "$BATS_TEST_TMPDIR/link/late/value.h"
  spelled "$first" "$BATS_TEST_TMPDIR/link/late" 1 "$BATS_TEST_TMPDIR/link/late/value.h"
}

@test "a CPATH directory reached through .. is compiled every time" {
  # `alias/../early` is `vendor/early` to the compiler and `early` to anything
  # that removes the `..` itself, so neither can stand for it in a key.
  local project="$BATS_TEST_TMPDIR/parent"
  local report="$BATS_TEST_TMPDIR/report.json"
  local bypass="$BATS_TEST_TMPDIR/bypass.log"
  write_cpath_project "$project"
  mkdir -p "$project/vendor/sub"
  ln -s vendor/sub "$project/alias"
  cd "$project"

  # Build, and expect the program to exit with $1.
  build() {
    CPATH="alias/../early:late" MBX_STATS_REPORT="$report" MBX_BYPASS_LOG="$bypass" "$MBX_BIN" exec make value
    run grep -E '"hits"[[:space:]]*:[[:space:]]*0' "$report"
    assert_success
    run ./value
    assert_equal "$status" "$1"
  }

  build 7
  run grep 'cc-unsupported-environment' "$bypass"
  assert_success
  build 7

  mkdir vendor/early
  echo '#define VALUE 9' >vendor/early/value.h
  build 9
}

@test "a file embedded by inline assembly is followed when only it changes" {
  if [ "$(uname)" = Darwin ]; then
    skip "the fixture names an ELF section"
  fi
  local project="$BATS_TEST_TMPDIR/incbin"
  mkdir -p "$project"
  cd "$project"
  echo 'version = 4' >Cargo.lock
  cat >embed.h <<'SOURCE'
__asm__(".section .rodata\n.globl blob_data\nblob_data:\n"
        ".incbin \"blob.txt\"\n.byte 0\n.text\n");
SOURCE
  cat >embed.c <<'SOURCE'
#include "embed.h"
int unrelated(void) { return 1; }
SOURCE
  local content
  for content in OLD OLD NEW; do
    printf '%s' "$content" >blob.txt
    rm -f embed.o
    run env MBX_STATS_REPORT="$BATS_TEST_TMPDIR/embed.json" "$MBX_BIN" exec cc -c embed.c -o embed.o
    assert_success
    run grep -E '"hits"[[:space:]]*:[[:space:]]*0' "$BATS_TEST_TMPDIR/embed.json"
    assert_success
    run grep -c "$content" embed.o
    assert_success
  done
}

@test "a header read from a pipe is not opened again after the compile" {
  command -v timeout >/dev/null || skip "needs timeout to notice a hang"
  local project="$BATS_TEST_TMPDIR/pipe"
  mkdir -p "$project"
  cd "$project"
  echo 'version = 4' >Cargo.lock
  mkfifo pipe.h
  printf '#include "pipe.h"\nint b;\n' >pipe.c
  echo 'int a;' >pipe.h 3>&- &
  local writer=$!
  run timeout 60 "$MBX_BIN" exec cc -c pipe.c -o pipe.o
  # If nothing opened the pipe, the writer still waits, and Bats for it.
  kill "$writer" 2>/dev/null || true
  assert_success
  assert [ -f pipe.o ]
}

# Compile src/value.c with the options that follow in $3 and later, link it,
# and expect $1 cache hits and the program to exit with $2.
compile_value() {
  local hits="$1" status_wanted="$2"
  local report="$BATS_TEST_TMPDIR/report.json"
  shift 2
  rm -f value.o value
  MBX_STATS_REPORT="$report" MBX_BYPASS_LOG="$BATS_TEST_TMPDIR/bypass.log" \
    "$MBX_BIN" exec cc "$@" -c src/value.c -o value.o
  run grep -E "\"hits\"[[:space:]]*:[[:space:]]*$hits" "$report"
  assert_success
  cc value.o -o value
  run ./value
  assert_equal "$status" "$status_wanted"
}

# A project at $1 whose source includes $2.
write_value_project() {
  mkdir -p "$1/src"
  cd "$1"
  echo 'version = 4' >Cargo.lock
  printf '#include "%s"\nint main(void) { return VALUE; }\n' "$2" >src/value.c
}

@test "a header added to a sysroot-relative include directory is noticed" {
  # `=/early` is $PWD/root/early to the compiler, not a directory named `=`.
  write_value_project "$BATS_TEST_TMPDIR/sysroot" value.h
  mkdir -p root/early late
  echo '#define VALUE 7' >late/value.h

  local flag wanted
  for flag in -I -iquote; do
    rm -f root/early/value.h "$BATS_TEST_TMPDIR/bypass.log"
    compile_value 0 7 -isysroot "$PWD/root" "$flag" =/early -idirafter late
    run grep 'cc-sysroot-relative-directory' "$BATS_TEST_TMPDIR/bypass.log"
    assert_success
    # Compiled in the session's turn, not run around it.
    run grep -E '"unconsulted"[[:space:]]*:[[:space:]]*1' "$BATS_TEST_TMPDIR/report.json"
    assert_success
    # Not stored, so the same compile runs the compiler again.
    compile_value 0 7 -isysroot "$PWD/root" "$flag" =/early -idirafter late

    echo '#define VALUE 9' >root/early/value.h
    # Clang before 19 takes the directory literally after -iquote.
    cc -isysroot "$PWD/root" "$flag" =/early -idirafter late -c src/value.c -o plain.o
    cc plain.o -o plain
    run ./plain
    wanted="$status"
    [ "$flag" != -I ] || assert_equal "$wanted" 9
    compile_value 0 "$wanted" -isysroot "$PWD/root" "$flag" =/early -idirafter late
  done
}

@test "a header added inside a symlinked include subdirectory is noticed" {
  write_value_project "$BATS_TEST_TMPDIR/linked" sub/value.h
  mkdir -p first late/sub elsewhere
  ln -s ../elsewhere first/sub
  # A directory that contains itself does not keep the compile from ending.
  ln -s . first/loop
  echo '#define VALUE 7' >late/sub/value.h

  compile_value 0 7 -Ifirst -Ilate
  compile_value 1 7 -Ifirst -Ilate

  echo '#define VALUE 9' >elsewhere/value.h
  compile_value 0 9 -Ifirst -Ilate
  compile_value 1 9 -Ifirst -Ilate
}

@test "a compile whose include directories cannot be scanned claims no fleet promise" {
  command -v python3 >/dev/null || skip "needs python3 for a cache server"
  write_value_project "$BATS_TEST_TMPDIR/promise" value.h
  mkdir include
  echo '#define VALUE 7' >include/value.h
  # Offers promises, holds nothing, and logs each promise asked for.
  cat >server.py <<'PY'
import http.server, json, os

class Handler(http.server.BaseHTTPRequestHandler):
    def answer(self, status, body=b"", kind="application/json"):
        self.send_response(status)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def handle_any(self):
        self.rfile.read(int(self.headers.get("content-length") or 0))
        if self.path.endswith("/v1/capabilities"):
            body = {"protocol": {"major": 1}, "features": {"action_promises": True}}
            self.answer(200, json.dumps(body).encode())
        elif self.command == "POST" and "/v1/action-promises/" in self.path:
            with open("claims", "a") as log:
                log.write(self.path + "\n")
            # Another process generates a header while the answer is awaited.
            with open("include/generated.h", "w"):
                pass
            self.answer(
                200,
                b'{"state":"claimed","claim":"lease"}',
                "application/vnd.mbx.cache-action-promise.v1+json",
            )
        else:
            self.answer(404)

    do_GET = do_HEAD = do_POST = do_PUT = handle_any

    def log_message(self, *arguments):
        pass

server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open("port.new", "w") as port:
    port.write(str(server.server_address[1]))
os.rename("port.new", "port")
server.serve_forever()
PY
  python3 server.py 3>&- &
  local server=$!
  local attempt
  for attempt in {1..100}; do
    [ -f port ] && break
    sleep 0.1
  done
  export MBX_REMOTE_URL="http://127.0.0.1:$(<port)" MBX_REMOTE_MODE=read-write
  export MBX_REMOTE_NAMESPACE=test MBX_REMOTE_TRUST_WRITES=true

  # A link that leads to itself cannot be followed.
  ln -s ring include/ring
  BATS_RUN_ERREXIT=1 run compile_value 0 7 -Iinclude
  local refused="$status" refused_claims=0
  [ ! -f claims ] || refused_claims="$(wc -l <claims)"
  rm include/ring
  BATS_RUN_ERREXIT=1 run compile_value 0 7 -Iinclude
  local scanned="$status"
  kill "$server"

  assert_equal "$refused" 0
  assert_equal "$refused_claims" 0
  assert_equal "$scanned" 0
  assert_file_exist claims
  # Stored all the same, because the compiler saw that header too.
  unset MBX_REMOTE_URL
  compile_value 1 7 -Iinclude
}
