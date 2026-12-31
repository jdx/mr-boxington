---
description: Find out which Rust, native-link, build-script, and C/C++ invocations mbx can safely cache.
---
# Caching limits {#limits}

When mbx cannot model a compilation exactly, it runs the compiler and does not
cache the result. That outcome is a bypass: the output is the same, but the
action gets no reuse. Run the build through `mbx explain` (for example,
`mbx explain build`) to see why actions bypassed; see
[Bypass](/cache-results#bypass).

| Work | Cache behavior |
| --- | --- |
| Rust compilations without a link | Eligible when inputs can be modeled |
| Rust libraries naming a native library (`-l`) | Eligible; a `-l static` archive is hashed into the key |
| Native executables, tests, and proc macros | Eligible on described Linux, macOS, and Windows hosts |
| Built-in self-contained WebAssembly links | Eligible for the targets listed below |
| Build-script execution | Eligible using Cargo's declared freshness inputs |
| C and C++ object compilation | Eligible through supported compiler wrappers |
| GCC/Clang preprocessing to a file | Eligible, with checkout-specific keys |
| Incremental state | Private to the checkout; never shared |
| Unknown flags, inputs, or extra outputs | Runs without shared caching |

The sections below spell out the boundaries. For an unexpected result, start
with [Troubleshooting](/troubleshooting).

## Build-script execution follows Cargo's freshness inputs

mbx caches running `build.rs`, not only compiling it. After a successful first
run, the script's `cargo:rerun-if-changed` and `cargo:rerun-if-env-changed`
directives become the [input prediction](/how-it-works#prediction-and-dep-info)
for later runs. The action key combines the build-script binary, Cargo's
implicit unit environment (target, profile, features, configuration, and
package metadata), the recursively hashed declared paths, and the declared
environment values. Directory inputs are hashed recursively. A declared path
that is missing, has a dangling symlink, or runs through a regular file forces
execution on every build, matching Cargo's freshness rules. Such a path prevents
replay even when an earlier mbx version cached a result for it. A hit restores
the complete `OUT_DIR` tree and replays the script's stdout directives and stderr
without starting the script.

The action key also records which of the absolute `rustc-link-search`
directories that the script printed outside `OUT_DIR` exist. A script can
download a library into a user cache such as `~/.cache`, which a fresh CI
container sharing only the mbx store does not have, so mbx runs the script
again there instead of replaying a run that filled it. A directory that stays
missing after the script runs does not prevent later hits. mbx checks only that
each directory exists, not what it holds. A script whose link paths point into
the target directory outside `OUT_DIR` is not cached at all.

A script can also write into its own package, such as a gitignored `dist/` that
the crate reads with `include_str!`. mbx does not restore those files. It
records which files the script wrote or removed there and puts their contents
and executable bits into the action key, so the run is replayed only where they
are already as the script would leave them. A fresh checkout without them, or one whose copies were made from
other inputs, runs the script. Generated files that are committed are in every
checkout, so those runs are still shared. mbx does not look in:

- the target directory, and any directory with a `CACHEDIR.TAG`;
- version-control metadata;
- another package nested in this one, or anything outside the package.

Two cases are missed:

- A script that finds its file up to date and leaves it alone is recognized only
  if mbx saw that same compiled script write the file before.
- A script that clears a directory and fills it again can leave old files in
  another checkout, if mbx never saw it remove a file of that name.

A script whose list of written file names exceeds 128 KiB, such as one that
installs `node_modules`, is not cached (`build-script-many-package-files`).

Set `build_script_execution = false` or `MBX_BUILD_SCRIPT_EXECUTION=0` to turn
off build-script caching while keeping Rust and C/C++ compilation caching.

The action descriptor stored beside a result, in a shared cache too, holds a
digest of each environment value, not the value. A short or guessable value can
still be recovered from its digest by trying candidates. The script's outputs
are stored as written, so a value that it prints or writes into `OUT_DIR` is in
the cache.

A checkout path that the script prints becomes the receiving checkout's own
path when the result is restored, including one printed as a Windows 8.3 short
name such as `CHECKO~1`. When a file in `OUT_DIR` names the checkout, the result
is reused only at that path. mbx does not recognize a path that shortens only
some of the checkout's directory names.

A dependency with a `links` key can hand a script paths in `DEP_*` variables,
such as the directory of its headers. Cargo runs the script again when the
dependency's own script ran, so mbx keys the result on the contents of those
paths, declared or not. This covers a variable holding one absolute path, or a
list separated as in `PATH`, that leads into a package, a Git checkout or a build
directory. A path anywhere else, such as `/usr/include`, and one into the sources
in `CARGO_HOME` count by name alone. A script given a directory that contains its
own package or `OUT_DIR` runs on every build that Cargo asks for it.

A script that emits neither kind of rerun directive uses Cargo's package-wide
default. mbx hashes the package tree into the action key, excluding the target
directory and version-control metadata. This content key is stricter than
Cargo's timestamp check while remaining portable across equivalent checkouts.

A script that declares an empty `rerun-if-changed` path, or one inside its own
`OUT_DIR` (shadow-rs does this to force a rerun), asks Cargo to run it every
time. mbx keeps that contract: the script runs on every build and is recorded
as a `build-script-always-rerun` bypass.

A package's own rustc compilations are also keyed on the contents of every
path its script declares with `cargo:rerun-if-changed`, because a proc macro can
read a declared file without recording it in dep-info. One narrow exception
exists for git metadata, such as a script that watches `.git/HEAD` and
`.git/logs/HEAD` to refresh an embedded version: a checkout's reflog differs in
every clone, which would otherwise keep two clones of one commit from sharing
the library. A compilation that can run no proc macro keys a watched git path
by its declared path, not its contents. It can run none when all of these hold:

- it takes no `--extern` at all, since any extern may re-export a proc macro;
- it has no `-L` path rustc loads crates from. Only `dependency=`, `native=` and
  `framework=` search paths are allowed, not a plain path or `all=` or `crate=`;
- it builds only `lib` or `rlib`, since a link argument can name a watched file;
- it has no `--sysroot`, whose libraries can include a proc macro.

Only a path inside a `.git` entry qualifies, both as spelled and as resolved; a
bare repository elsewhere, a path with a symlink at or below its `.git`, a
watched directory holding a symlink, and a path
that cannot be resolved keep their contents in the key.

Every other declaration is keyed as before: other watched paths by contents,
the implicit package tree of a script that declares nothing, declared
`rerun-if-env-changed` values, and the always-changing empty declaration. The
build script's own compile, and the crates that depend on the library, are not
affected by the exception. One gap remains: a library that embeds git metadata
through an assembler directive that mbx
[does not see](#rust-crates-that-assemble-a-file) reads a file no dep-info
records. If its script watches that file, it can reuse a result built from
another clone's copy.

Many scripts read the commit with `git rev-parse HEAD` without declaring git
metadata as an input. Plain Cargo still reruns them in a fresh checkout, so
mbx checks every run's output for the commit checked out around the package:
the directives and stderr the script printed and the files it wrote to
`OUT_DIR`, both their contents and their names, matching the full commit id or any abbreviation of at least seven
characters. When the output contains it, the result is keyed on the commit,
and a checkout of another commit runs the script again. A result produced
with no commit checked out is keyed on that, too. Output that does not contain
the commit is replayed across commits as before. If `HEAD` moves while a script
runs, or cannot be read, the result is not stored (`build-script-head-moved`,
`build-script-unreadable-head`). Results stored by earlier mbx versions are not
replayed inside a git checkout until a run has checked them for the commit, so
each such script runs once after upgrading.

This does not cover output that depends on the checkout without naming the
commit: a commit date or message alone, a `git describe` result made only of a
tag name, a dirty-tree flag, an abbreviation shorter than seven characters, or
the time of the build. Declare the git files such a script reads with
`cargo:rerun-if-changed`, or turn off build-script caching for the workspace.

Cached directives remap `OUT_DIR`, `CARGO_HOME`, and the package, workspace,
and target roots to the restoring environment. Output trees that contain none
of those paths can therefore cross target directories. An output file that
embeds one of them puts that path into the action key, so the result is reused
only where the path is the same: one that embeds the output directory, the
target directory, the workspace root, or a workspace package's root stays with
its checkout, while one that embeds only `CARGO_HOME` or a registry package's source directory is
shared by every checkout using that Cargo home. This includes the spelling a
script gets from `canonicalize`, which resolves the managed target symlink. A
symlink that may escape `OUT_DIR` makes the execution uncacheable.

When the workspace is in a subfolder of its repository, a script can also name
files elsewhere in the repository. A result that holds such a path, in an output
file or in what the script printed, stays with its checkout. mbx finds the
checkout by its version-control directory, such as `.git` or `.jj`. Results are
also shared only between checkouts that hold the package and the workspace at the
same paths. In copies of a repository without one, a script that embeds the path of a file outside the
workspace can be given another copy's path.

The launcher mbx leaves in a target directory is transparent when the build
later runs under plain Cargo, outside a build session.

## Native code stays with its processor

`-C target-cpu=native` in `RUSTFLAGS`, Cargo's `rustflags` settings, or a
profile compiles for the machine that runs rustc. mbx asks that compiler which
processor it found and keys the result on the processor and its features, so
machines with the same processor share results and others compile their own. If
the compiler does not say, the compilation is not cached (`host-cpu-unknown`).

A build script's result is keyed the same way when those flags, or a variable
the script declares with `cargo:rerun-if-env-changed`, select native code. This
covers `CFLAGS="-march=native"` with the `cc` crate. Two cases are not detected:

- A script that adds `-march=native` itself. Its result can be restored on
  another processor. Move the flag to `CFLAGS`, or set
  `build_script_execution = false`.
- Flags that Cargo's fingerprints record only as a hash: a profile's
  `rustflags`, and arguments to `cargo rustc`. An exported cache restores
  Cargo's scheduler state for them on any processor. Set the flags in
  `RUSTFLAGS` or a `rustflags` setting instead.

## Rust crates that assemble a file

rustc does not report a file that inline assembly reads with a directive such
as `.incbin` or `.include`, so no cache key can name it. mbx therefore does not
cache a crate whose code names `asm!`, `global_asm!`, or `naked_asm!` when a
file it is compiled from, including one read with `include_str!`, spells
`incbin` or the `.include` directive (`assembled-file`). mbx also keeps
[no incremental state](/incremental#crates-that-assemble-a-file) for it, though
the first build after an update may need `mbx clean`. Other
crates in the build are cached as usual. So is a crate without a build script
that Cargo downloaded from a registry or a Git repository, since the files it
brings do not change. If such a crate assembles a file from anywhere else, mbx
does not notice a change to that file. mbx may recognize the crate only by compiling it, as in a fresh
checkout or with a Cargo that empties a unit's output directory first. Then
`mbx explain` lists it, but the build summary counts an ordinary compilation.

To cache the crate, read the file with `include_bytes!` or `include_str!`.

- The directive is found by its text, so one written out in a comment counts. A
  field or method named `include`, as in `config.include`, does not.
- A directive put together from pieces, such as `concat!(".inc", "bin")`,
  spelled with escapes, such as `".inc\x62in"`, or brought in by a dependency's
  macro is not seen.
- Cargo does not watch the file. Declare it with `cargo:rerun-if-changed` in a
  build script, or a change to it alone compiles nothing.
- [`mbx cache export`](/cli/cache/export) includes Cargo's record of the crate,
  so a checkout that imports it can keep the exported output.

## SQLx query macros

SQLx's `query!` macros check a crate against a database, and rustc records
neither the database nor its schema. mbx therefore does not cache a crate that
depends on `sqlx` while `DATABASE_URL` is set (`live-database`), whether in the
environment, in a `.env` file, or under the name `sqlx.toml` gives it. Other
crates in the build are cached as usual.

To cache these crates, save the query data and build offline:

```sh
cargo sqlx prepare --workspace
SQLX_OFFLINE=true mbx build
```

The saved `.sqlx/query-*.json` files, which of them `SQLX_OFFLINE_DIR` selects,
and `sqlx.toml` are then part of the key. SQLx releases differ in which `.env`
file wins, so set `SQLX_OFFLINE` in the environment, as above. They also differ
in how they read a quoted value that spans lines, so mbx does not cache these
crates where a `.env` file has one. In double quotes, `\n` works instead. A crate that
renames its `sqlx` dependency and names it back with `extern crate db as sqlx`
is not recognized, and can restore a result for an older schema.

A registry or git dependency that uses `sqlx` is cached either way unless its
sources call a query macro by name or import one under another name. A
workspace crate that uses `sqlx` is also keyed on
[its package's files](#files-that-proc-macros-read), which covers a `migrations`
directory inside the package. For one elsewhere, declare it in a build script
with `cargo:rerun-if-changed`, which SQLx recommends for plain Cargo too.

An [exported cache](/github-action#closure-bundles-for-action-transports) leaves
out Cargo's scheduler state for crates that depend on `sqlx`. The next build
restores or compiles them under the rules above.

## Files that proc macros read

A proc macro can open files while it expands, such as the translations
`rust-i18n` loads or the templates `askama` compiles. Stable Rust has no way for
it to report them, so neither Cargo nor rustc knows they are inputs.

mbx recognizes a macro that can look for files in the package using it: its
compiled library names `CARGO_MANIFEST_DIR`, the variable Cargo gives that
package's directory in. A workspace or path crate that depends on one, directly
or through a library that exports it with `pub use`, is keyed on every file in
its package. Editing, adding or removing any of them in one checkout keeps the
crate from being restored from another. Crates that use only other macros, such
as the derives of `serde` and `thiserror`, keep their keys.

The key leaves out `target`, `node_modules`, version-control metadata,
directories tagged with `CACHEDIR.TAG`, and other packages nested in this one.
Because mbx cannot tell which files the macro opens, an unrelated change such as
a README edit also makes the crate compile again in another checkout. Macros
that read only `Cargo.toml`, such as `num_enum`'s, count too.

These reads are not covered:

- files outside the package. A link in the package to a directory elsewhere in
  the workspace is followed, unless that directory contains the package;
- a macro that finds its files some other way, such as by a path relative to the
  working directory;
- a later build in the same checkout. Cargo decides whether to run rustc again,
  and it does not know about the files either.

Declare the files in a build script to cover all three:

```rust
// build.rs
fn main() {
    println!("cargo:rerun-if-changed=locales");
}
```

An [exported cache](/github-action#closure-bundles-for-action-transports) leaves
out Cargo's scheduler state for these crates. The next build restores or
compiles them under the rules above.

## Proc macros that read a path from the environment

rustc does not report a variable that a proc macro reads with `std::env::var`,
so the key does not cover it. The paths that Cargo sets for this checkout are the
exception: `CARGO_MANIFEST_DIR` in a workspace or path crate, and
`CARGO_TARGET_TMPDIR` and `CARGO_BIN_EXE_<name>` in an integration test or
benchmark. mbx searches what rustc wrote for them:

- A crate that contains one of them is keyed by it, so another checkout compiles
  its own. A crate that contains none is still shared. The paths of source files
  that rustc itself writes, such as those in debug information, do not count.
- An optimized test or benchmark is always keyed by its test directory and
  program paths, because the optimizer can hide a path from the search. It is
  shared only between checkouts whose target directories have the same path.

Two cases are not noticed, and a restored crate can then hold another checkout's
path:

- The macro changes the path first, such as by taking its parent directory.
- An optimized crate holds `CARGO_MANIFEST_DIR` in a form the search misses.

Read the variable with `env!` in the crate itself where you can: rustc reports
that.

## Cached results can contain environment values

A Rust compilation's key covers each variable it reads, through `env!` or
`option_env!` for one. The action descriptor stored beside the result, in a
shared cache too, holds a digest of each value, and the stored dep-info file
holds no value at all. A restore writes this build's own values back into the
dep-info that Cargo reads.

That does not make the cache safe for secrets:

- A value the code uses is in the compiled artifact. A library's `.rlib` and
  `.rmeta` can hold a value that it reads and never uses.
- A workspace crate's result can carry its
  [incremental state](/incremental#carry-state-in-the-cache), rustc's own data,
  which also keeps a value used only while compiling. mbx stores no state that
  holds a value the crate reads which its outputs do not, so a later build that
  misses compiles that crate without it. Only variables the crate itself reads
  are checked: state can still hold a value that arrives through a dependency's
  constant. Variables Cargo sets itself, such as `CARGO_PKG_NAME` or `OUT_DIR`,
  are skipped by name, so do not keep a secret under one of those names.
- A short or guessable value can be recovered from its digest by trying
  candidates.
- Compiler arguments, such as a `-D` definition passed to the C compiler, and
  compiler messages are stored as written.
- Results stored by earlier mbx versions are not reused, but they keep their
  values until the cache drops them. Rotate any secret that reached a shared
  cache.

<span id="incremental-output-reduces-sharing"></span>

## Incremental compilations are not cached

Cargo builds dependencies non-incrementally, so they remain cacheable, and they
are the bulk of a cold build.

By default mbx forces `CARGO_INCREMENTAL=0`, except when it
[defers to another `RUSTC_WRAPPER`](/incremental#cargo-incremental-mode). Instead, it gives a workspace crate
its own learned incremental state, and any other crate after three consecutive
misses with changed sources; see
[learned incremental reuse](/incremental#learned-incremental-reuse). A local
build's first compilation of a workspace crate is published without its
state; compilations of an edited crate are never published to the shared
cache. See
[Cargo incremental mode](/incremental#cargo-incremental-mode) for the trade-off
`MBX_INCREMENTAL=1` makes.

## Miri builds are not cached

[Miri](https://github.com/rust-lang/miri) does not support compiler wrappers.
`cargo miri` replaces mbx's `RUSTC_WRAPPER` with its own and prints
``WARNING: Ignoring `RUSTC_WRAPPER` environment variable``, so mbx sees none of
its compilations and caches none of them, including dependency builds. The
build summary says so. Doctests run by `cargo miri test` can still appear in the
summary as a `rustdoc` bypass.

## Native linking is cached only where the linker can be described

Native binaries and dynamic libraries link against an external linker, startup
objects, and system libraries that rustc's
[dep-info](/how-it-works#prediction-and-dep-info) does not list.

### WebAssembly links

WebAssembly needs nothing extra. A binary, test, or `cdylib` for one of these
built-in targets uses its compiler-bundled self-contained linker, so mbx caches
it on every platform:

- `wasm32-unknown-unknown`
- `wasm32-wasip1` and `wasm32-wasip1-threads`
- `wasm32-wasip2`
- `wasm32v1-none`
- `wasm64-unknown-unknown`

mbx caches those links because all explicit artifacts are modeled inputs and
the linker, CRT objects, and bundled libc are covered by the Rust toolchain
identity. A WebAssembly link still bypasses when it uses:

- A custom target specification or an external WebAssembly toolchain
- A native library
- Any `-C linker` override
- Any `-C link-arg` or `-C link-args`, including `-fuse-ld`
- Any `-C linker-features`
- Disabled WASI CRT bundling
- A non-affirmative `link-self-contained` mode

### Host links

mbx caches host test binaries, executables, and proc macros on Linux, macOS,
and Windows by putting the rest of the link into the key:

| Host | The key also identifies |
| --- | --- |
| Linux | The resolved `cc` driver and its version, the linker it selects, and the startup objects and libc it resolves (hashed) |
| macOS | The resolved `cc` driver and its version, the linker it selects, and the SDK |
| Windows | `link.exe` or `lld-link`, the MSVC toolset and Windows SDK versions, and the selected VC and Universal CRT libraries |

Two hosts that differ in any of those produce different keys and miss. On Linux
the key also holds `LD_RUN_PATH`. On Windows a link bypasses while `LINK` or
`_LINK_` is set, because the linker adds the options in them to its command line.
[`cache_links`](/configuration#cache-links) (`MBX_CACHE_LINKS=0`) turns
native-link caching off.

A host `cdylib` is cached the same way on Linux. On macOS a `cdylib` records
its own output path as its install name, and on Windows it leaves an import
library beside the DLL, so it bypasses on both.

A workspace library with a `staticlib`, a `dylib`, or several crate types
including `staticlib`, `cdylib`, or `dylib` (such as Tauri's
`["staticlib", "cdylib", "rlib"]`) is never cached. mbx
compiles it with its own incremental state, as it does a workspace crate that
keeps changing, so an edit recompiles only what changed. Setting
[`learned_incremental`](/incremental) (`MBX_LEARNED_INCREMENTAL=0`)
to `false` turns that off, unless
[`eager_incremental`](/incremental#eager-incremental-reuse) or
[`shared_incremental`](/configuration#shared-incremental) is on: either one
keeps this state by itself. The exception is CI with `shared_incremental` on,
where nothing would carry it to the next runner.

Some hosts cannot be described. They get no linker identity, so none of their
native links are cached:

- On Linux, mbx asks the driver to place a startup object and a libc. A host
  where either one does not resolve is refused.
- On Linux, a host is also refused when rustc does not print its target
  specification, which says whether it selects a linker.
- On macOS, a host is refused when `xcrun` cannot report the SDK's version,
  its build version, or (when `SDKROOT` is unset) its path. An `SDKROOT` in
  the Nix store, such as nixpkgs' `apple-sdk` in a `mkShell`, is the one
  exception: store entries never change, so mbx identifies it by its store
  path and the version and build in the SDK's own `SDKSettings.json` and
  `SystemVersion.plist`, and requires only the version.
- On Windows, a host is refused when mbx cannot identify the MSVC toolset and
  Windows SDK versions, or cannot find both the VC and Universal CRT libraries.

The same goes for a driver that names no linker or reports no version. mbx
refuses these hosts rather than leaving the missing input out of the key: two
hosts failing the same probe would otherwise agree on a key without either
having pinned what it stood for. Those links appear in `mbx explain` like any
other bypass.

A workspace test, binary, example, or proc macro whose link bypasses for one
of these reasons, or for any reason in the next section, still compiles with
its own incremental state, as an uncached library does. Only the link stays
out of the cache; an edit recompiles only what changed. Build scripts are
left out. The same settings control this as for an uncached library:
[`learned_incremental`](/incremental) (`MBX_LEARNED_INCREMENTAL=0`) turns it
off only when `eager_incremental` and `shared_incremental` are off.

### Linker overrides and link arguments

Even on a host mbx can describe, a link bypasses when it:

- Names a native library (`-l`, which a build script emits as
  `cargo:rustc-link-lib`)
- Selects a linker mbx cannot identify
- Carries a flag that would embed this checkout's paths (`-Crpath`,
  `-Cprefer-dynamic`)
- Carries a flag that would leave a file beside the binary that mbx does not
  store (`-Csplit-debuginfo=packed`, or `unpacked` outside macOS)
- Passes an explicit `--target`, even one that spells the host triple: rustc
  without one links for the host, and that is the only linker mbx identifies

A `-C linker` override is identified rather than refused when its file name is
`cc`, `gcc`, `clang`, or `clang++` (on Windows, `link.exe`, `lld-link`, or rustc's
bundled `rust-lld`). Any other `-C linker` bypasses, including a versioned name
such as `gcc-15`. On Linux and macOS, mbx also models
`-C link-arg=-fuse-ld=<name>`: it resolves the `ld.<name>` the driver would
run, or takes an absolute path as given, and puts that linker's path and
version into the key. [Managed linkers](/linkers) route native links this way,
so those links stay cacheable.

By default, rustc on `x86_64-unknown-linux-gnu` (1.90 and later) tells `cc` to
use the LLD it bundles, which the compiler's identity covers. On other Linux
hosts, such as `aarch64-unknown-linux-gnu`, with a rustc built without that
default, as nixpkgs builds it, and with `-C linker=gcc` or `-C linker=clang`,
rustc selects no linker and the driver runs its own default. For those links mbx asks the driver
for the link command it would run, and puts the linker's path, version, and
content and the command's options into the key, so a change to a Clang
configuration file misses. These links still bypass:

- A configuration adds a linker script, a library, a library directory, or an
  option mbx does not know to every link.
- The driver runs a wrapper script as its linker. The exception is nixpkgs'
  `ld`: the key then holds the linker it runs and the variables it takes options
  from. `NIX_LDFLAGS` may hold only options that read no file, and library
  directories in the Nix store, and `NIX_CFLAGS_LINK` has to be empty.
- GCC finds a `real-ld` or `collect-ld`, for example through `COMPILER_PATH`. It
  runs that instead of the `ld` it reports.
- The build also passes `-C default-linker-libraries=yes`, or
  `-C linker-plugin-lto` without `-fuse-ld`.

On Linux, `-C linker-features=-lld` caches too. It turns off rustc's selection
of its LLD, so mbx asks `cc` for the link command in the same way. Libraries
built with the option are cached on every platform. Any other value bypasses:
`-lld` is the only one stable rustc accepts.

On Linux, mbx also models `-C link-arg=-B<absolute directory>`, which selects a
linker GCC does not know by name: GCC 15 and earlier have no `-fuse-ld=wild`,
but `-B/opt/tools/wild` makes them run `/opt/tools/wild/ld`. The directory goes into
the key as written, with the content of every linker in it. GCC and Clang also
take libraries, startup objects, and helper programs from a `-B` directory, so
the link bypasses if it holds anything but linker executables under their usual
names (`ld`, `ld.lld`, `lld`, `mold`, `wild`, and similar). A subdirectory or a
wrapper script counts as something else. A relative `-B` still bypasses.

Most other `-C link-arg` values bypass, because their text cannot say whether
they name a file the key would need to hash. A few options read no file, so
they enter the key as text:

- **Linux:** `-Wl,-z,` followed by `defs`, `lazy`, `nodelete`, `nodlopen`,
  `noexecstack`, `norelro`, `now`, `origin`, or `relro`. Each sets a flag in
  the output and reads nothing. Node-API addons built with napi-build pass
  `-z nodelete` and cache this way.
- **Linux:** `-C link-arg=-Wl,--threads=<N>`, which limits how many threads
  lld, mold, or wild use. It is part of the key, so links with different
  counts are cached separately.
- **Windows MSVC:** `-C link-arg=/STACK:<size>` (or `/STACK:<reserve>,<commit>`)
  and `/Brepro`. A `rustflags` entry such as `-C link-arg=/STACK:8000000`
  reaches every proc macro, build script, and binary in a workspace, so
  refusing it would leave all of them linking on every build. An MSVC link is
  not reproducible, so each rebuilt proc-macro DLL would hash differently and
  make every crate that uses it miss. Other options, such as `/DEF:` or
  `/LIBPATH:`, can name a file and still bypass.
- **Windows MSVC, executables linked by `link.exe`:**
  `-C link-arg=/EXPORT:<symbol>`, with the optional `=<internal name>`,
  `@<ordinal>`, `NONAME`, `DATA`, and `PRIVATE` parts. A build script that
  prints `cargo:rustc-link-arg-bin=app=/EXPORT:NvOptimusEnablement,DATA` (so
  GPU drivers pick the discrete GPU) no longer bypasses the binary. `link.exe`
  writes `app-<hash>.lib` and `app-<hash>.exp` beside the program, so mbx
  stores and restores them with it. A proc macro with an export still
  bypasses, and so does any link through another linker (`-C linker=lld-link`
  or `rust-lld`): `lld-link` writes the import library but no export file.
  Any explicit `-C linker-flavor`, including `msvc`, bypasses every native
  link, exports or not.
- **Windows MSVC, executables and DLLs:** a `-C link-arg` that is the absolute
  path of a compiled Windows resource, such as the `.res` that `winresource`
  prints as `cargo:rustc-link-arg-bin=app=<OUT_DIR>\app_res.res`, or the `.lib`
  that `embed-resource` prints. A binary whose build script embeds an icon or
  version block no longer bypasses on every build. mbx hashes the file's
  content, so a second checkout hits and a changed icon links again. Only a file
  that starts with the empty entry `rc.exe` writes first qualifies: objects and
  real archives can name more libraries through `/DEFAULTLIB:`, so they still
  bypass, as do relative paths and paths outside the mapped roots.

macOS needs one adjustment of its own. A debug-info link records absolute
object paths and their timestamps in the binary's debug map, so mbx passes
ld64 `-oso_prefix` for the build's profile directory (such as `target/debug`),
which lets those links cache and leaves the debug map naming `deps/...` in
every profile that shares the link. The same prefix covers
`-Csplit-debuginfo=unpacked`, which keeps debug information in the objects
rather than beside the binary.

Those relative names only resolve from the profile directory, so mbx stores the
objects with the link, restores them on a hit, and rewrites the program in your
target directory to name them by absolute path, signing it again ad hoc. Panic
backtraces and debuggers then find source lines from any working directory.
Build scripts and proc macros keep the relative names, because other
compilations are keyed by their bytes.

## Native libraries are inputs where nothing links

A library compilation runs no linker, so a `-l` flag on it is not a linker
argument. `-sys` crates whose build script emits `cargo:rustc-link-lib` (for
example `zstd-sys`, `ring`, `aws-lc-sys`, `libz-sys`, and `openssl-sys` when
linking statically) compile their rlib this way, and mbx caches those
compilations.

For `-l static=NAME`, rustc reads the archive and bundles it into the rlib.
mbx resolves the file the way rustc does: it takes the first `-L native`
directory, in command-line order, that holds `libNAME.a` (`NAME.lib` on Windows
MSVC and UEFI targets, or the literal name with `+verbatim`). mbx hashes that
archive into the action key exactly like an `--extern` artifact, so a rebuilt
archive with the same name gives the library a new key, on a fresh compilation
and on a predicted restore alike. If no search directory holds the archive, the
compilation bypasses as `missing-native-library`.

Only `-L native=` and `-L dependency=` search paths are modeled. A build script
that emits `cargo:rustc-link-search=PATH` with no kind (which rustc reads as
`all`), or with `all=`, `crate=`, or `framework=`, hands rustc a search path
mbx cannot describe. Cargo passes that path to the package's own compilations
and to every crate that depends on it, and each of those compilations bypasses
as `unsupported-search-path`, even when it links nothing. Write the directive
as `cargo:rustc-link-search=native=PATH` to avoid this bypass.

Explicit external `-L native` directories, including Homebrew and pixi/conda
installations, are tracked by their location and direct file contents.
Predictions rescan those directories, so changing, adding, or removing an
archive or shared library invalidates reuse even when the library is named by a
source-level `#[link]` attribute. Regular-file symlinks within the searched tree
are hashed through their referents under each searched entry name, so
retargeting or removing a symlink changes the key while each physical file is
charged only once against the native input byte budget. Subdirectories and directory symlinks under `-L native` are ignored because
neither `rustc` nor the linker searches them (if a `#[link(..., modifiers = "+verbatim")]`
attribute names a relative subdirectory path such as `subdir/libfoo.a`, pass
that subdirectory itself via `-L native=` so its files are tracked). Dangling
links, regular-file symlinks escaping or hopping outside the searched tree, thin
archives (`!<thin>\n`), and linker scripts referencing other directories still
bypass. The search root itself may be a symlink, such as a
Homebrew `opt` path. A result is not published if an entry was added to,
removed from, or renamed within a searched directory during compilation. File
count and total bytes are bounded. Installation paths remain part of the key, so
different installations do not share artifacts just because their files match.

Nine build-system metadata files written by CMake, Make, and Ninja (`.ninja_deps`,
`.ninja_log`, `CMakeCache.txt`, `DartConfiguration.tcl`, `Makefile`, `build.ninja`,
`rules.ninja`, `compile_commands.json`, and `install_manifest.txt`) are skipped
in searched directories because most of them embed the build directory path. mbx
matches them by both filename and first-line signature (or, for
`install_manifest.txt`, a first line that is the absolute path of an existing
file) so real archives with those names remain hashed. A custom linker script
that happens to share both the exact filename and matching first line is also
skipped, so edits to it do not change the key.

A workspace crate that bypasses for one of these reasons, such as a dependent of
a `-sys` crate that found a system library through pkg-config, still gets
[learned incremental reuse](/incremental#learned-incremental-reuse): its first
source edit switches it to learned incremental state. Only its result stays out
of the shared cache.

A custom target specification names its archives its own way, so a `-l static`
compilation for one bypasses as `custom-target-native-library` unless the flag
is `+verbatim`. A bare target name counts as a custom target when a
specification file for it exists under `RUST_TARGET_PATH` or in the toolchain's
`lib/rustlib` directory.

For `-l static:-bundle=NAME`, `-l dylib=NAME`, `-l framework=NAME`,
`-l link-arg=...`, and a plain `-l NAME`, rustc reads nothing and records the
name in the crate's metadata for a later link, so the flag enters the key as
text.

An archive built with debug information usually records the checkout's C
source paths. When the build script that produces it reruns in another
checkout, the archive differs and so does the library's key. When
[build-script execution](#build-script-execution-follows-cargo-s-freshness-inputs)
restores the archive from the cache instead, the bytes match and the library
hits there too. Either way the library is reused across builds at the same
path, including after the target directory is removed.

Apple's `ar` and `ranlib` also stamp the current time into an archive. The `cc`
crate sets `ZERO_AR_DATE` for the archivers it knows, but a CMake-based `-sys`
crate runs `ar` directly, so rebuilding unchanged objects still moves the
archive's digest and every crate that depends on it misses. mbx sets
`ZERO_AR_DATE=1` for the build scripts it runs, which makes those tools write
zeros instead. The [`ar_determinism`](/configuration#ar-determinism) setting
(`MBX_AR_DETERMINISM`) chooses when:

- `auto` (the default) covers every build whose Cargo `PROFILE` is not
  `release`. Cargo reports `release` for `--release` builds and for every
  profile that inherits from `release`, such as `bench`, so their archives stay
  byte-for-byte as the toolchain made them.
- `always` covers those builds too.
- `off` leaves the archive tools alone.

MSVC's `lib.exe` stamps the current time into every archive member and ignores
`ZERO_AR_DATE`, so a build script that archives C code with `cc` hands Cargo a
new archive on every run, even when each object was restored. For MSVC targets,
mbx therefore rewrites the member dates of the archives in a build script's
`OUT_DIR` to the `-1` that `lib /Brepro` writes, under the same `ar_determinism`
policy and the same rule that a `ZERO_AR_DATE` you set yourself wins. Only the
member headers are read and changed, and the file is replaced through a copy so
the cache's copy keeps its bytes. The policy is part of the build script's key.
A run whose rewrite fails is not cached, and neither is a run that does not
rewrite while an archive an earlier run rewrote is still in `OUT_DIR`. mbx
leaves a `.mbx-archive-dates` file beside `OUT_DIR` that says which it did:
`rewritten`, `kept`, or `pending`. A script that is running, or died, leaves it
`pending` with the names of archives an earlier run rewrote, so a failed run
does not make those archives look untouched. A pending record is never used for
copying. The uncached path rewrites the dates too, but publishes nothing.

When a new checkout starts from another checkout's build, a finished build
script run is copied only if that file says its archives carry the dates this
build's policy would make, checked against the archives themselves. A
`ZERO_AR_DATE` in the environment counts as set. The Cargo configuration files
that apply, and `--config` arguments, are searched as text: a mention of
`ZERO_AR_DATE`, or an `include` key, makes the policy uncertain, and no run that
has archives is copied then, since the text does not say whether it is a
setting. A build in a custom profile (neither `debug` nor `release`) copies no
run that has archives either, because its `PROFILE` cannot be told from the
directory name. Copied build-script launchers on
Windows also bring the donor's mbx, so they start mbx rather than running the
script directly.

A `ZERO_AR_DATE` you set yourself always wins. mbx sets the variable through
its build-script wrapper, so the setting has no effect on build scripts
compiled while
[build-script execution](#build-script-execution-follows-cargo-s-freshness-inputs)
is off. Under the default, a macOS release or bench build with CMake-built
native dependencies can still miss downstream of those archives;
`mbx settings set ar_determinism always` covers it. The `archives` check in
`mbx doctor` reports whether this host's archive tools stamp a timestamp. MSVC
hosts archive with `lib.exe`, which `ZERO_AR_DATE` does not affect, so the check
reports itself as not applicable there. Elsewhere it tries `ar` and `ranlib` on
`PATH`, falling back independently to `llvm-ar` and `llvm-ranlib` when the
corresponding unprefixed command is missing. A command that runs but fails is
reported rather than replaced by a fallback. This probes the host tools, not
every dependency's configured or cross-compilation archiver; it does not control
build-script tool selection.

Linked programs, tests, and proc macros that name a native library still
bypass; see [Linker overrides and link arguments](#linker-overrides-and-link-arguments).

## Restored artifacts are equivalent, not always identical

On restore, mbx rewrites dep-info and diagnostics to use the current checkout
and target paths. Cargo can then read them as if the compilation ran locally.

The compiled artifacts are reused as they were produced, and a few things can
make them differ from what a fresh compilation here would have written. rustc
records absolute source paths in metadata and debug information, so artifacts
built from two checkouts differ even when the sources are identical.

A C or C++ object compiled with debug information records the directory the
compiler ran in. For GCC and Clang, mbx passes `-fdebug-prefix-map` for that
directory, so the object records a placeholder instead and matches a fresh
compilation here. An MSVC object keeps the real directory; like any C or C++
object that still embeds a checkout path, it is reused only at that path.

A C or C++ object also records the absolute include directories it was given,
so a `-sys` crate whose build script generates headers into `OUT_DIR` would
otherwise produce a different object in every target directory. With
[`OUT_DIR` sharing](/configuration#share-out-dir) on (the default), mbx also
passes the compiler `-fdebug-prefix-map` for that directory, so the object
records the same placeholder the key does and two target directories produce
the same bytes.

An object that still embeds a path is stored under a key tied to the roots it
names. One that names only a path outside the checkout, such as a registry
source through `__FILE__`, is shared by every checkout with the same Cargo home.
One that names the checkout or its target directory is reused only there. So is
an object built with `-flto` or `/GL`, whose packed contents can hide a path.
`mbx settings set cc_store_path_specific false` (or
`MBX_CC_STORE_PATH_SPECIFIC=0`) skips storing those checkout-specific objects;
existing entries remain readable. Windows debug information can also record the
object output path.

These path differences can affect debugging and byte-for-byte comparisons.
`MBX_VERIFY=1` reports them as divergences, but a divergence alone does not
establish its cause. Inspect the named output and mismatch before attributing it
to paths, and report unexplained differences. See
[Verify restored outputs](/troubleshooting#verify-mode) for a controlled
comparison and
[Debug a binary restored from another checkout](/cookbook/local-development#debug-a-binary-restored-from-another-checkout)
for a build using local source paths.

## C and C++ caching covers the host compilations mbx drives {#c-and-c-caching-covers-the-host-compiles-mbx-drives}

mbx caches C and C++ compilations from three places:

- Build scripts that compile for the host through the `cc` crate
- Build scripts that run CMake through the `cmake` crate
- Commands run under [`mbx exec`](/standalone-builds), which puts shims for the
  plain driver names on `PATH` for that command alone

When a `cmake` crate configure names one of mbx's compiler shims as its C or
C++ compiler, mbx's CMake wrapper gives CMake the real compiler and adds a
compiler launcher. CMake's C and C++ compilations are then cached for the same
compilers as the `cc` crate's.

A compilation outside these three places is not reached. mbx also leaves
alone a cross-compilation the build did not name a compiler for. In a Cargo
build, mbx installs its shims as `HOST_CC` and `HOST_CXX`, which the `cc`
crate reads only when host and target match. `mbx exec` shims only `cc`,
`c++`, `gcc`, `g++`, `clang`, and `clang++` on Unix, plus `cl.exe` on Windows,
so a versioned compiler such as `gcc-13` stays with the build that chose it.
A CMake configure run directly by `mbx exec` is the exception: its compiler
launchers cache whichever C and C++ compiler CMake uses.

A cross-compilation is cached when the build names its own compiler through
`CC_<target>`, `CXX_<target>`, `TARGET_CC`, or `TARGET_CXX`: mbx wraps what was
named. A cross-compiling build that names nothing is left alone, because which
compiler a target implies lives in the `cc` crate's own tables, and a wrong
guess would build the object with the wrong compiler. A value that is a
command, such as `ccache gcc`, is left alone for the same reason.

### MSVC outside a developer prompt

A Cargo build looks for a C or C++ compiler on `PATH`. On Windows `cl.exe` is
on `PATH` only inside a Visual Studio developer prompt, but the `cc` crate
finds MSVC by itself, so a build from an ordinary PowerShell or cmd window
still compiles native code. When no compiler is on `PATH` and the Rust compiler
the build selected has an MSVC host, mbx looks up the host `cl.exe` the way the
`cc` crate does and caches its compilations like those from a developer prompt.

The host comes from the compiler Cargo will run: `RUSTC`, `build.rustc` from
Cargo's configuration or an inline `--config` value, a `+toolchain` argument,
or `RUSTUP_TOOLCHAIN`. mbx asks that compiler and never the default `rustc`.
When Cargo's configuration names a compiler mbx cannot read (a `--config` file
or an `include`), or when mbx is deferring to another `RUSTC_WRAPPER`, nothing
is looked up. A `windows-gnu` toolchain is never given `cl.exe`. Windows ARM64
MSVC hosts (`aarch64-pc-windows-msvc`, `arm64ec-pc-windows-msvc`) also skip
automatic `cl.exe` discovery because crates with ARM64 `.S` assembly such as
`aws-lc-sys` cannot be built with `cl.exe` and rely on `HOST_CC` remaining
unset to auto-select `clang-cl` (set `CC_aarch64_pc_windows_msvc=clang-cl.exe`
to cache those builds through a targeted shim).

The shim gives the compiler it found the `INCLUDE`, `LIB`, `LIBPATH` and `PATH`
entries the `cc` crate would, plus the `VCINSTALLDIR`, `WindowsSdkDir` and
`UniversalCRTSdkDir` roots a developer prompt sets, and only when it runs that
compiler. Build scripts see the environment they were started with. mbx's CMake
wrapper receives the same entries unless its `INCLUDE` already lists a
toolset's or the Windows SDK's headers (in which case only missing roots are
supplied), or the CMake invocation selects only other compilers.
[`mbx exec`](/standalone-builds) still looks only on `PATH`.

### Supported compiler calls

mbx caches single-source object compilations through GCC-, Clang-, and
MSVC-style drivers. Preprocessed assembly (`.S` or `-x assembler-with-cpp`) is
supported: its includes participate in dependency discovery, and the assembler
is part of the GCC toolchain identity. Known assembler options that add no
inputs, such as `-Wa,--noexecstack`, are also supported.

GCC/Clang preprocessing with `-E ... -o file` is cached too. The file is
restored byte-for-byte, preserving line markers and `__FILE__` values. These
entries put literal argument paths, the working directory, and mapped roots in
their keys, so they cannot be shared across different checkout paths. Header
discovery and include-directory invalidation still apply.

With `-E` and `-MD`/`-MMD`, an explicit `-MF` is required. Without it, GCC gives
`-o` a different meaning and mbx bypasses the invocation.

On Windows, `cl.exe` ignores `/pathmap` unless it is also run with
`/experimental:deterministic`, so when mbx maps a build script's `OUT_DIR` it
passes both, plus `/wd5048` so a `/WX` build that uses `__DATE__` still
compiles (that compilation is not cached). A `/we5048`, `/w15048` or
`/wd5048` of your own is kept as you wrote it, so `/we5048` still fails a
compile that expands a timestamp macro. The mapped `OUT_DIR` is spelled
with backslashes only, because `cl.exe` does not match a forward slash. The
include directories in the key are folded by case, since `/sourceDependencies`
reports headers in lower case while `/I` keeps the caller's spelling; two
spellings count as one directory only when the filesystem resolves them to the
same place. That is decided when the object is published, so a cache shared
with a checkout whose filesystem treats the two spellings as different
directories (a case-sensitive directory on Windows) can see a header in the
second one that the publishing checkout could not have had.

### Calls that bypass the cache

mbx leaves these C and C++ calls uncached:

- Links, multi-source calls, preprocessing to stdout, and dependency output
  to stdout (`-MF -`)
- Assembly without preprocessing (`.s`), Objective-C, precompiled headers,
  coverage instrumentation, compiler plugins, and response files
- Unmodeled sub-tool options, including `-Wp,`, `-Wl,`, `-Xclang`, and
  unsupported `-Wa,` options
- Assembler-time `.include`, `.sinclude`, and `.incbin` inputs, in assembly
  sources and in the inline assembly of C and C++, because the compiler does
  not report the file they read. mbx looks for the directive in the text of the
  source, its headers, and `-D` definitions, so a mention in a comment counts
  too. A name put together from pieces, such as `"." "incbin"`, is not seen
- Clang configuration files that add a plugin, `-Xclang`, coverage, split debug
  output, a precompiled header, or a native CPU. Other options there are cached,
  and an edit to the file recompiles. mbx does not see a change to a file that
  an option it does not know names, or a compiler wrapper that adds other
  options while the wrapper itself stays the same
- MSVC compiler PDBs, modules, and other unsupported extra outputs
- Sources or headers that expand `__DATE__`, `__TIME__`, or `__TIMESTAMP__`,
  because the result depends on when compilation runs. A `-D` or `/D`
  definition that names one of them, or that pastes tokens (`##`), is refused
  too, since a pasted name can spell one
- Host CPU tuning such as `-march=native`, because the cache key does not
  identify the host processor
- Any other flag or input mbx cannot model

Setting `CC`, `CXX`, `HOST_CC`, or `HOST_CXX` leaves the selected host compiler
outside mbx's compiler shims. A target compiler named through `CC_<target>`,
`CXX_<target>`, `TARGET_CC`, or `TARGET_CXX` is still wrapped unless its value
is a command; see
[C and C++ caching covers the host compilations mbx drives](#c-and-c-caching-covers-the-host-compiles-mbx-drives).
`MBX_CC=0` disables C and C++ caching entirely.

## Shadowing is modeled by name, not by content

Each directory outside the system roots that a C or C++ compilation searches
for headers adds a manifest of its file names to the key. A header that newly
shadows one the compilation read therefore changes the key, even when every
file it read is unchanged. That covers directories given on the command line
and those listed in `CPATH`, `C_INCLUDE_PATH`, `CPLUS_INCLUDE_PATH`, and
`OBJC_INCLUDE_PATH`, which also enter the key in the order listed and as they
are spelled. A directory one of those variables reaches through `..` is not
modeled, and the compilation bypasses. For MSVC it also covers the directories
in `INCLUDE` and `EXTERNAL_INCLUDE` outside the toolset and the Windows SDK.
For Clang it also covers the directories a configuration file names with `-I`,
`-isystem`, `-iquote`, `-idirafter`, `-cxx-isystem`, `-isystem-after`,
`--include-directory`, or `--include-directory-after`. It does not cover those
named there with another option, such as `-F` or `-iwithsysroot`. If a covered
one starts with `=`, which stands for the sysroot, or cannot be listed, the
compilation is not cached.

GCC and Clang look for an include directory that starts with `=`, such as
`-I=/include`, beneath the sysroot. Clang does the same for `CPATH`. mbx does
not work out which sysroot that is, so it compiles such a file every time. Give
the directory's full path to have the result cached.

The manifest lists the names that could answer an `#include`: headers, sources
(`#include "generated.c"` is unusual but legal), names without an extension,
and precompiled headers, which GCC prefers over the header they were built from
without anything on the command line saying so. It does not list a header with
another extension, so a new one that shadows another is not noticed. Names
inside a symlinked subdirectory are listed too, unless it leads into a system
root. If such a link leads to a tree with more than 16,384 entries of any kind,
or cannot be followed, the compilation bypasses.

Objects, dependency files, and archives are left out, because they cannot
answer an `#include`. A build writes those into the directory a generated
header lives in, and counting them would make the key depend on how many
sibling compilations had finished.

mbx takes manifests once before the compiler runs and again before publishing.
If a search directory changed in between, the compilation bypasses: a header
that appeared while the compiler ran is one it never saw, and the key would
otherwise claim a state that did not produce this object.

System roots are exempt from manifests. Enumerating an SDK on every compilation
costs more than the risk, and anything read from one is digested like any other
input.

<span id="out-dir-sharing-remaps-generated-source-paths"></span>
<span id="out-dir-sharing-copies-generated-sources-under-the-cache"></span>

## Share compilations that read `OUT_DIR` {#out-dir-sharing}

By default, mbx can reuse Rust compilations across checkouts when their
build-script output matches. This includes crates that load generated code:

```rust
include!(concat!(env!("OUT_DIR"), "/generated.rs"));
```

Cargo normally places `OUT_DIR` under each checkout's target directory. That
path becomes a cache-key input when a crate reads it, causing a miss in a new
checkout even if `generated.rs` is identical. mbx copies the output to
`out-dirs/v1/<digest>` under the cache directory and gives rustc that shared
path as `OUT_DIR`. The digest covers the directory layout, file names,
contents, and executable bits. Matching output trees therefore use the same
path and can reuse the compilation when its other inputs also match.

Before reusing a copy, mbx checks its complete file list, entry types, sizes,
executable bits, and content hashes against an identity recorded at publication.
Missing, extra, truncated, and changed files disable sharing for that compilation:
rustc reads Cargo's original output instead. The damaged copy is left untouched
until normal collection can remove it without disturbing active compilers.
Copies created by older mbx versions are fully checked against the build script's
output on first use. Matching trees receive an identity record without changing
their contents or paths, preserving sharing after an upgrade.

On Unix, a copy is read-only, and its permissions let in nobody whom those of
the build script's output keep out. If a generated file is private to you, other accounts
that share your cache directory cannot read the copy, so their builds use their
own `OUT_DIR` for that crate. The same applies to a file that only your group
can read when the cache directory belongs to a different group, or on Linux when
new files there inherit an access control list (ACL). On Linux, a generated file
that has an ACL itself is copied for you alone. mbx does not check macOS ACLs: a
user whom your cache directory's inheritable ACL lets in can read the copies.

The literal `OUT_DIR` value remains part of the key. Code that stores the path
or derives a value from it sees the same value in both checkouts.

### Incremental state and generated files {#out-dir-incremental}

A program or test that reads `OUT_DIR` keeps its [incremental
state](/incremental) when its build script writes something else, such as a
version file that changes with every commit. Only code that depends on what
changed is compiled again. Its panic messages and debug information name
generated files as `${out_dirs}/<digest>/generated.rs`.

These start from scratch whenever any file in `OUT_DIR` changes, and name
generated files as `${out_dir}/generated.rs`:

- **Libraries.** Their metadata names the generated files, so with the digest in
  those names every dependent would miss as well.
- **Programs that may include a file in assembly.** rustc does not track a file
  that assembly reads with `.incbin`, and could reuse an object made from the
  old one. mbx therefore looks for inline assembly (`asm!`, `global_asm!`,
  `naked_asm!`) in the files the program is compiled from. An `asm!` does not
  count when its templates are plain string literals that hold no `.`, so no
  directive, with no escapes other than `\n`, `\t`, `\"` and `\\`, and it has no
  `sym` operand, in a file of 1 MiB or less. A path to it, in the call or in
  its `use`, has to start with `core::arch` or `std::arch`, and a bare `asm!`
  needs such a `use` naming it in the same file:

  ```rust
  std::arch::asm!("call {0}", in(reg) address, options(noreturn));
  ```
  Assembly can also come from a dependency's macro, so mbx looks there, and in
  the environment, for the name of the build script's directory under `target`,
  as in `cargo:rustc-env=BLOB=<OUT_DIR>/blob`. Finding either is enough, even
  where no file is included.
  An assembler macro that a dependency defines with `global_asm!`, and that the
  program then calls by name in its own `asm!`, is not seen. Neither is a
  dependency's own macro named `asm` that a bare `asm!` resolves to in a file
  that also imports the real one somewhere else, such as in another module.
- **Optimized and LTO builds** for which mbx [adds no incremental
  state](/incremental#learned-incremental-reuse).

### When sharing is unavailable

- **Generated output differs.** A build script that embeds a checkout path in
  its output produces a different tree and cache key for each checkout.
- **The source scan misses the reference.** mbx scans Rust files beneath the
  compiler's input file directory. References found only in external sources,
  skipped directories, or beyond the scan limit may leave rustc using Cargo's
  original `OUT_DIR`.
- **The output cannot be copied.** Trees containing symlinks or unsupported
  entries are left in place. Copy errors also fall back to Cargo's `OUT_DIR`.
- **Cache locations differ.** Reuse across machines requires the same absolute
  cache directory path, as well as matching output and other compilation inputs.

### Compatibility and cleanup

For eligible compilations, `env!("OUT_DIR")` names the cached copy. Its files
and directories are marked read-only. When a procedural macro reports a
write-permission error (or Tauri's equivalent missing-`OUT_DIR` error), mbx
retries with Cargo's writable directory without storing that compilation in
the cache. If it still fails, mbx shows the original diagnostic. Disable
sharing for code that needs to write generated output but reports a different
error. Build scripts still write to the directory Cargo gives them before mbx
makes the copy.

`mbx cache stats` reports these copies as **generated source trees**. Automatic
collection and `mbx gc` remove copies according to `target.max_age`, based on
when mbx last used them for a compilation or cache lookup. The copies share
`gc.incremental_max_size` with learned incremental state. Generated trees are
collected least recently used first, to the smaller of their current bytes
(generated file and identity-record lengths; the copies hold no hard links) or 10% of that shared budget. Incremental units then get the budget left after
the surviving generated trees, so busy incremental state cannot starve them.
The remaining copies count toward `gc.max_total_size`. A compilation
holds a lease on the copy it reads until rustc exits, and collection leaves a
leased copy in place. A build Cargo considers fresh does not refresh the use
timestamp. mbx recreates an evicted copy when a later compilation needs it, so
an embedded `OUT_DIR` path should not be treated as permanent runtime storage.

To preserve Cargo's original `OUT_DIR` and literal generated source paths:

```sh
MBX_SHARE_OUT_DIR=0 mbx build
```

Or set `share_out_dir = false` in the workspace's `.mbx.toml`. Rust
compilations that read `OUT_DIR` then remain checkout-specific.

The setting also controls generated source path remapping in debug information:
`--remap-path-prefix` for Rust and `-fdebug-prefix-map` for C/C++. C and C++
compilations use the original build-script output directory; only rustc
receives the shared copy.

## A rebuilt workspace crate records its checkout

Cargo runs rustc with the crate's own directory as the working directory, and
rustc stores that directory in the artifact. Two checkouts of the same commit
therefore produce different bytes for the same workspace crate whenever it is
compiled rather than restored, and every crate that depends on it misses too,
because one of its inputs differs.

Most builds never see this: a workspace crate that can be restored is restored,
byte for byte. The problem appears when a crate's key includes its checkout
path, so every checkout must compile it. One crate low in the graph that reads
`CARGO_MANIFEST_DIR`, or reads `OUT_DIR` without sharing, can cause much of a
large workspace to rebuild.

Set `MBX_SHARE_WORKSPACE_ROOT=1` (or `share_workspace_root = true`) to map the
workspace root to a placeholder, so the two checkouts produce the same bytes.
The crate that read the path is still keyed to its checkout, but its dependents
now get the same keys in every checkout and can hit the cache. The cost is that
source paths under the workspace are recorded as the placeholder in debug
information, `file!()`, and panic locations, which is why the setting is off
by default.

The same map applies to C and C++ that build scripts compile (for example
through the `cc` crate). With `cl.exe`, mbx adds `/pathmap:<root>=${workspace}`,
which also rewrites `__FILE__`, so a failed `assert` prints `${workspace}\...`
instead of the real path; this keeps the object, and the lambda names `cl.exe`
derives from source paths, identical in every checkout. With GCC and Clang, mbx
adds `-fdebug-prefix-map`, which does not touch `__FILE__`: debug information
is shared, but an object that expands `__FILE__` stays tied to its checkout.

The root map also covers a build script's `OUT_DIR` when it lies under the
workspace, even with [`share_out_dir`](/configuration#share-out-dir) off: debug
information then names `${workspace}/...` for generated sources instead of their
literal path. Such an object stays tied to the checkout's target directory.

For `cl.exe` the root map needs `/experimental:deterministic`, which mbx adds
(and `/wd5048`, unless you set a policy for C5048 yourself). A compile that
expands `__DATE__`, `__TIME__` or `__TIMESTAMP__` while you pass `/we5048`
therefore fails to compile with `share_workspace_root` on, as it would with any
deterministic build, rather than merely going uncached.

Builds with `-C instrument-coverage` (for example `cargo llvm-cov`) are the
exception. The coverage mapping records absolute source paths that `llvm-cov`
reads back, so a restored artifact would report another checkout's files. Each
checkout therefore compiles its own workspace crates for a coverage build.
With `share_workspace_root` on, the paths are remapped to a placeholder and the
crates share again.

<span id="collection-is-approximate"></span>
For eviction order and what the action-store budget covers, see
[Collection is approximate](/managed-targets#collection-is-approximate).
