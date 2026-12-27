---
description: Follow a Cargo build through compiler shims, portable action keys, output restoration, and shared scheduling.
---
# How it works

mbx works at the compiler boundary. Cargo decides which tools need to run;
mbx decides whether each eligible invocation can be restored from cached work.
An **action** is one modeled invocation and its inputs. The **store** is
content-addressed: it holds outputs under digests of their content.

Run `mbx build` directly, or use ordinary `cargo build` after
[enabling automatic wrapping](/setup).
Both follow the same build lifecycle.

## From command to result

1. mbx resolves the workspace and target roots through Cargo metadata.
2. It starts an in-process cache agent and creates shims for the build. The
   cache agent and shims of one mbx command make up its **build session**.
3. Cargo runs normally with the rustc shim set as `RUSTC_WRAPPER`, and build
   scripts inherit `HOST_CC` and `HOST_CXX` pointing at the C and C++ shims.
4. Each shim analyzes its compiler invocation and derives a content-addressed
   action key.
5. A hit restores the action's outputs; a miss runs the real compiler and
   publishes the result. The shim forwards the compiler's diagnostics and
   artifact notifications to Cargo as rustc prints them, so Cargo starts a
   crate's dependents against its metadata while code generation and
   publication continue, the same as without mbx. To diagnose the shim, set
   `forward_compiler_notifications = false`
   (`MBX_FORWARD_COMPILER_NOTIFICATIONS=0`) to hold that output until the
   result is stored.
6. The cache agent exits with the build, draining any remote uploads it still
   owes. There is no persistent daemon.

Because the compilations mbx manages pass through its shims, mbx can also
coordinate several Cargo builds running at once. Their compiler shims share a
permit pool and an in-flight-work registry under the cache directory, so those
builds do not multiply the machine's CPU and memory budgets or repeat an
identical cold compilation. [Machine-wide scheduling](#machine-wide-scheduling)
describes the mechanism. For ready-to-use recipes, see the
[mise task example](/scheduling#run-independent-tasks) and the
[parallel GitHub Actions example](/github-action#parallel-cargo-steps).

## Build-script C and C++

Cargo has no `CC_WRAPPER`, so the shims arrive as compiler variables
themselves, resolved to the platform compilers when the build session starts.
mbx sets them as `HOST_CC` and `HOST_CXX` rather than `CC` and `CXX`. The `cc`
crate consults the host pair only when it is not cross-compiling, and these
shims wrap the host compiler, so a `cargo build --target` keeps the
cross-compiler it would have found on its own. mbx leaves an explicit host
compiler in `CC`, `CXX`, `HOST_CC`, or `HOST_CXX` alone. Explicit target
compilers can be wrapped; see the
[C and C++ limits](/limits#c-and-c-caching-covers-the-host-compiles-mbx-drives).
`MBX_CC=0` turns this caching off.

Cargo reruns a build script when a variable it watches changes, and the `cc`
and `cmake` crates watch these. On Linux and macOS the paths mbx puts in them
are therefore the same for every mbx installation sharing a shim directory: a
small script under `<shims_dir>/stable` runs the shim of the mbx running the
build. Updating mbx, which a version manager or the GitHub Action installs at a
new path, does not rerun those build scripts. On Windows the paths still
change with each mbx binary.

The C shim requests a private dependency list and keys the compilation on the
files it names. A cold call may need to compile before that list is known; the
stored result and [prediction](#prediction-and-dep-info) can serve later builds.

If the build requests its own depfile with `-MD` or `-MMD`, mbx writes one on
both a compilation and a cache hit. Depfile formatting flags affect that file
without changing the cache key.

The key also records include-directory names that could change which header
an `#include` resolves to. Adding a header that shadows an existing one must
invalidate the result even if every previously read file is unchanged. See
[include shadowing](/limits#shadowing-is-modeled-by-name-not-by-content) for the
manifest rules.

## Portable keys

mbx maps known workspace, target, Cargo registry, toolchain, and sysroot paths
to stable placeholders before they enter a key. That is what lets equivalent
worktrees share an action even though their absolute paths differ.

The Cargo profile directory, such as `target/debug` or
`target/<triple>/release`, gets a placeholder of its own. A profile that
compiles a unit exactly as another does, like `[profile.alt] inherits = "dev"`
with nothing changed, therefore restores that unit from the other profile's
entries even though Cargo writes it to `target/alt`. A unit the profile
compiles differently keeps its own key. Build-script runs stay per profile,
because a script can read the profile's name from its `OUT_DIR` and emit
something that depends on it.

The key also covers compiler inputs and relevant environment. If mbx cannot
model something exactly, it bypasses the action.

## Prediction and dep-info

A rustc action key depends on the files that compilation actually reads. mbx
learns that set from the dep-info files Cargo and rustc wrote in an earlier
build, which list the files each compilation read. It records the set as a
**prediction** for later invocations. A cold compilation may therefore have no
key to look up yet. mbx still stores it after compiling, so it can warm the
next build.

When a checkout has dep-info of its own, mbx looks up the key made from it
first. If that misses, mbx tries the recorded prediction before compiling. A
checkout that moves to a commit which added a source file to a crate can then
restore the crate from another checkout's build, although its own dep-info does
not name the new file.

Predictions are grouped by the `Cargo.lock` digest. When a dependency update
creates a new group, mbx looks for earlier predictions in up to eight lockfile
states from Git history, then in recent local store records. Each borrowed
prediction is checked against the current inputs: unchanged crates can hit,
while changed crates compile and record new predictions.

mbx saves the borrowed record under the new lockfile for subsequent commands,
and eligible trusted CI builds publish it remotely. A shallow clone limits
which history is available. For GitHub Actions' default pull-request merge
checkout, `fetch-depth: 2` includes the base parent; a depth-one checkout relies
on local store records.

A lockfile's predictions are kept in one manifest, which holds at most 16,384
predictions and 15 MiB, so a remote cache can always serve it. The predictions
recorded or used most recently are kept, so a manifest that has to give
something up drops what the latest commands did not need. Among one command's
own predictions, the ones that save the least compiler time for the space they
take go first, and build-script predictions go last. A compilation whose
prediction was dropped compiles in its next build without a cache lookup and
records its prediction again. A C or C++ prediction lists every header the
compilation read; mbx writes those lists with their shared directory prefixes
removed, so a large C dependency takes a small fraction of the manifest.

### Shared file hashing

The cache agent also shares the work of hashing the files each compilation
reads. It keeps a ledger of every file a shim has hashed, keyed by the file's
length, modification time, and change time, so a dependency's rlib is read
once however many crates link it. The ledger is saved with the checkout's
private state when the build finishes and loaded by its next build, avoiding
repeated reads of unchanged dependencies. Reuse depends on the file-identity
checks supported by that filesystem; network filesystems receive additional
content validation. If an entry cannot be validated, mbx hashes the file again.

## Documentation actions {#rustdoc-actions}

Cargo invokes rustdoc through a separate shim. Each documentation action keys
the rustdoc version and arguments, the package source tree, explicit compiler
artifacts, and Cargo's package variables. Like the [rustc adapter](#prediction-and-dep-info),
it adds only the other variables and files that rustdoc reports reading, such as
`env!`, `option_env!`, and build-script output pulled in with `include!`. The
stored action records these values as digests. A
procedural macro that reads a variable with `std::env::var` without tracking it
does not add it to the key, so changing only that variable can restore the
earlier documentation.

In mergeable-output mode,
rustdoc separates deterministic per-crate pages from files, such as the search
index, that combine every documented crate. mbx caches the per-crate pages
with the crate's merge metadata. After restoring them, it runs rustdoc's
inexpensive finalization step, so cached dependency documentation remains
composable and the shared indexes do not depend on restore order. One run covers
every crate installed before it started, so crates that finish while it is
running share the next one instead of each running their own.

A crate that cannot be cached, such as one whose source tree contains a
symbolic link, still writes its own per-crate metadata, so it stays in the shared
indexes. Its pages are rendered straight into the output and are not stored. The exception is an invocation that picks its own merge or
output mode: rustdoc runs exactly as Cargo asked, and finalization waits for it.

## Output restoration

The cache agent verifies each local store object against its digest before
returning it to the compiler shim. The shim stages the output in a directory
beside Cargo's destination and atomically renames it into place. It uses the
first of these methods that works:

1. **Reflink.** The output is an ordinary file that shares its data blocks
   with the store object until either is written, so Cargo sees the complete
   output immediately without the shim re-reading or allocating all of its
   data after verification. Reflinks require support from the filesystem and
   generally require the store and the target directory to be on the same
   filesystem.
2. **Hard link.** Where cloning is unavailable and
   [`restore_hardlink`](/configuration#restore-hardlink) is enabled, which it
   is by default, mbx hard links the store object into place. The output is
   then the store object itself; see
   [Hard-linked outputs](#hard-linked-outputs). Only outputs nobody addresses
   by path are linked: `.rlib` and `.rmeta` files, proc macros, build scripts,
   and test and bench harnesses.
3. **Copy.** mbx copies the bytes when `restore_hardlink` is off, when it can
   neither clone nor link, when another target directory already holds the
   store object, when the output is a binary, an example, a
   `harness = false` test or bench, or a `cdylib`, `dylib`, or `staticlib`
   library, which a job may strip, patch, or sign in place, and when the
   output needs a mode the store object cannot carry (see
   [Hard-linked outputs](#hard-linked-outputs)).

None of these methods produces a placeholder or relies on a userspace
on-demand filesystem: every restored output is a complete, regular file in the
target directory before Cargo sees it. A reflinked or copied output is a file
of its own, carrying the mode its compilation recorded, and writing to it never
reaches the store.

Most Linux CI runners and many Linux developer machines use ext4, which has no
clone support at all, so on those machines linking is what keeps a warm
restore into a single target directory from writing every cached byte. Windows never hard links a restored
output: a read-only file there cannot be deleted until its attribute is
cleared, and the store object relies on staying read-only. Without ReFS
cloning, restores on Windows copy whatever `restore_hardlink` says.

The `full` [build summary](/configuration#build-summaries) (`summary = "full"`
or `MBX_SUMMARY=full`) reports the file count and logical size each method
handled. `MBX_STATS_REPORT` includes the same values as
`reflinked_output_files`, `reflinked_output_bytes`, `hardlinked_output_files`,
`hardlinked_output_bytes`, `copied_output_files`, and `copied_output_bytes`.
An output whose destination already holds the same bytes stays where it is;
mbx refreshes the modification time of a Rust output kept this way, unless the
file is also linked into another target directory, in which case it replaces
it. The
summary counts it as `already in place`, and the report as
`reused_output_files` and `reused_output_bytes`.

`mbx doctor` reports which method (reflink, hard link, or copy) restores to a
given target directory will use. On Windows, restores never hard link, so
where cloning fails the report warns that every restored byte is copied.

### Hard-linked outputs

A hard link is another name for the store object rather than a copy of it, so
it shares that object's mode and modification time with every other path
linked to it. A restore sets the modification time to now, which Cargo in
another target directory holding the same file would read as a rebuild, so mbx
links a cached file into one target directory at a time and copies it into any
other. mbx makes the object read-only before linking to it, so the
filesystem refuses a compiler that would overwrite a restored output instead
of letting it rewrite bytes every other checkout shares. mbx unlinks such an
output before it runs a real compiler, so rebuilding through mbx
is unaffected.

Running Cargo without mbx (for example with `MBX_DISABLE=1`) in a target
directory mbx filled can report `output file ... is not writeable` for a unit
Cargo decides to rebuild. To resolve it, run `mbx clean` (for a managed target
directory) or `cargo clean`, or remove the file. `restore_hardlink = false`
avoids the error by giving every restored output a file of its own. The error
occurs only where cloning is unavailable, since a reflinked output is already
independent of the store.

Because the object's mode is the mode of every path linked to it, mbx links an
output only where that mode can serve it. It copies the output instead when:

- the output is executable and the object is not, or the reverse
- the output needs read permissions the object does not already carry, since
  granting them would widen every other link
- the output's recorded mode is unreadable, which would leave the object
  itself unopenable

Restores of one object may take readership away (the owner running the build
still reads it) but never add it, and never change whether the object
may be run.

## Machine-wide scheduling

Every compiler mbx starts takes a permit from one pool shared by every build
on the machine that uses the same cache directory, so simultaneous builds do
not multiply the machine's CPU and memory budgets. Cache hits never wait, and
Cargo keeps its own dependency scheduling. If a process dies, the kernel
releases its permits, so a crashed build cannot wedge its siblings.

Concurrent builds also stop repeating each other. Separate CI jobs with fresh
targets can otherwise repeat the same dependency compilations. With mbx, a
compilation identical to one already running against the same cache directory
waits for that one to finish and tries to restore its result from the cache.

A workspace member waits under a stricter rule, because edited worktrees pass
it the same arguments. It waits only for a build whose crate has the same action
key, predicted from an earlier compile of it, so builds with different sources
compile at once. It also has to compile without incremental state: a restored
result carries none, so a crate that keeps state compiles it instead of
waiting. Learned incremental builds keep state for workspace crates by default,
so this mostly applies with
[`shared_incremental = false`](/configuration#shared-incremental), to
dependencies of the selected packages with
[`baseline_primary_only`](/configuration#baseline-primary-only), and to builds
that mbx compiles without incremental state. If the first compile leaves nothing
to restore, no waiting build queues behind another. Waiting on a workspace crate
works between builds on one machine only, not through a cache server. Vendored
dependencies that are not workspace members follow the dependency rule.
Standalone compiler wrappers cannot identify all workspace members; that needs a
build session.

Compilations with the same arguments can still read different source files,
for example in two external path dependencies with different edits. When the
finished result does not match a waiting build's files, that build compiles at
once through the permit pool, and the builds waiting behind it do not wait for
its compile.
When the first compilation fails or stores nothing, the next waiting build
compiles while the others keep waiting, so they can reuse its result.

After a build has waited 60 seconds, mbx prints a warning that names the crate
or C/C++ compilation it is waiting for. A build stops waiting after 10 minutes,
or after four times the last recorded compile time of that compilation if that
is longer. It then prints a warning and compiles on its own through the permit
pool.

The finished compilation also leaves its input list behind, so a job arriving
after it is already done can build the cache key it would otherwise lack and
hit where it would have compiled cold. Both paths rehash every input before
trusting anything, so the worst a stale record can do is fall back
to compiling.

The pool budgets CPU cores and predicted memory independently. A compiler's
thread count charges CPU; measured peak history charges memory bytes. A large,
CPU-light compile therefore leaves room for other work that fits the remaining
memory. Unmeasured single-threaded compiles start with one default memory share,
and native links start with two. The share is the memory budget divided by the
CPU budget. Link history replaces that guess; a new link uses the heaviest of
this machine's recent links. Each test binary has its own crate name, so this
window helps a cold `cargo test --no-run` whose links have no per-crate history.
A program that has never been linked is not charged less than the two-share
guess on the strength of other links. While one build links such a program,
other builds wait to link it until that link ends. Neither applies with memory
scheduling off.
A compilation the Linux OOM killer stops is recorded heavier than it measured,
so its retry runs with more room. These are scheduling estimates, not operating
system memory limits.

The pool size, memory budget, and priority are settings; see
[machine-wide compile scheduling](/scheduling#machine-wide-compile-scheduling).

## What remains local

Cargo's target state belongs to a workspace. Learned incremental state belongs
to a checkout and never enters the shared cache. A configured remote receives
eligible shared actions according to the
[write policy](/remote-cache#read-and-write-policy).
[Managed target directories](/managed-targets) and
[collection](/managed-targets#collection) control local retention.

## Correctness first

Unsupported crate types, unmodeled search paths, and compilations under
[Cargo incremental mode](/incremental#cargo-incremental-mode) bypass the shared
cache. Compilations that keep private incremental state, through
[learned](/incremental#learned-incremental-reuse) or
[eager incremental reuse](/incremental#eager-incremental-reuse), are never
published either, but the build summary counts them as `incremental`, not as
bypasses. A local build's
[first compilation of a workspace crate](/incremental#state-from-the-first-build)
is published, without its state. Under the
[`shared_incremental` setting](/incremental#carry-state-in-the-cache), on by
default in CI, mbx stores them with the state they were compiled with, under
keys that results compiled without it never share.

A proc macro's dependents are keyed by the compilation that produced it and the
crate metadata rustc embedded in its library, not by all of the library's bytes,
because two links of the same macro need not be identical. The metadata holds
the crate hash that rustc checks when it loads a dependent. That hash can depend
on where the macro was compiled, so a workspace proc macro compiled separately
in two checkouts does not share its dependents. One restored from the cache
does. mbx leaves a `.mbx-action` file beside each proc macro it builds or
restores, except one compiled with private incremental state. A library without
one, or one rebuilt since without mbx, is keyed by its bytes.

A compilation that links nothing is cached whatever its crate type:
`cargo check` and `cargo clippy` compile every binary and test target that
way. mbx caches a native link only when it can describe the linker:

- host binaries, tests, and proc macros on Linux, macOS, and Windows, and host
  `cdylib`s on Linux, with the resolved linker, startup objects, C runtime,
  and SDK in the key
- a fixed allowlist of built-in WebAssembly targets whose default linker and
  system inputs ship with rustc

Everything else (other native libraries, custom linkers, and unrecognized
toolchains) links as it always did; see
[Caching limits](/limits#native-linking-is-cached-only-where-the-linker-can-be-described).

A library compilation that names a native library is cached. It runs no
linker, so a `-l static` archive is hashed into its key like an `--extern`
artifact, and other `-l` kinds are keyed by name; see
[Caching limits](/limits#native-libraries-are-inputs-where-nothing-links).

`MBX_VERIFY=1` compiles while also consulting the cache and compares the
results. It is expensive, so use it to investigate correctness rather than for
everyday builds; see [Verify restored outputs](/troubleshooting#verify-mode).
