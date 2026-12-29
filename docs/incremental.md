---
description: Understand how mbx combines shared compiler caching with private incremental state for local edits.
---
# Incremental builds

On your machine, mbx keeps private incremental state for the crates of your
workspace from the first time it compiles them, so an edit recompiles only what
changed. Unchanged work remains eligible for the shared cache. Leave the
defaults in place for a normal edit/build loop.

| Mode | What is reused | Scope |
| --- | --- | --- |
| Shared cache | Complete matching compiler outputs | Across equivalent builds and checkouts |
| Learned incremental reuse | Intermediate work from a crate's first compile and from earlier source edits | Private to one checkout |
| Eager incremental reuse | Private intermediate work saved on the first compilation | One checkout, locally or in CI |
| Shared incremental state | Eager reuse whose state cached results carry to the next build; on by default in CI | One checkout path, across runners |
| State from unedited compiles | Learned reuse whose first edit in a new checkout starts from the state of the result it restored; [opt-in](#first-edits-in-a-new-checkout) | Any checkout path |
| Cargo incremental mode | Cargo-managed incremental state | Private to Cargo's target directory |

## Learned incremental reuse

A local build compiles each workspace crate with private incremental state the
first time it compiles the crate in a checkout, and stores that result in the
shared cache like any other; see
[State from the first build](#state-from-the-first-build). An edited crate has
new source content, so its old shared result cannot match. mbx compiles it from
the state it already has, or creates that state if the checkout restored the
crate from the cache and so has none, and either way the result never enters
the shared cache;
[the build summary](#incremental-counts-in-the-build-summary) counts the
compilation as `incremental`. A crate outside the workspace, such as a path
dependency in another directory, keeps no state until three consecutive misses
with changed sources.

mbx does not add incremental state to compiles that use LTO, or to compiles
optimized at any opt-level above 0 (1, 2, 3, `s`, or `z`). Above opt-level 0,
rustc runs local ThinLTO across a crate's codegen units, and before 1.100 it
rewrote files of the previous, finished incremental session in place. A build
interrupted partway could leave state whose rlibs do not link. In a Cargo
profile, `lto = "off"` or `codegen-units = 1` turns local ThinLTO off, so those
compiles stay eligible at any opt-level. `lto = false`, Cargo's default, does
not turn it off.

rustc 1.100 and later builds each session from scratch and no longer rewrites
the previous one. There mbx also adds state at opt-level 1, the level of a
typical development profile, whatever the profile says about local ThinLTO.
Opt-levels 2, 3, `s` and `z` keep the limit on every compiler, so release
builds keep sharing their results instead of keeping private state.

The trigger is a source change, or a changed value of an environment variable
the crate reads with `env!` or `option_env!`, such as one its build script sets
with `cargo:rustc-env`. An unchanged crate in a fresh target or a new checkout
still compiles and publishes when it misses the cache, with state as on its
first build. Later source
edits to a known active workspace crate look up the cache first and fall back
to its private state on a miss. Returning to content the cache already holds,
as after a revert, a rebase onto a cached branch, or a branch switch, restores
the crate and its dependents instead of recompiling them. The exception is a revert that removes a module the edits added: the cache remembers the crate's most recent input list, which names a file the reverted checkout lacks, so the crate still compiles. A changed environment
value is looked up the same way, so a value the cache already holds, such as a
commit hash another checkout published, restores instead of compiling.

Dependents of a crate using private incremental state also keep private state,
because their inputs contain an artifact other checkouts cannot share. They can
publish again after the edited crate compiles once more without a source change.

Each checkout keeps its own incremental state.

### State from the first build

Without that state, the first edit to a crate compiles it from scratch while
writing the state, and each crate that depends on it does the same. Writing it
during the first build moves that work there: the workspace crates take a
little longer to compile the first time, about 5% of a cold build on the two
projects measured, and the first edit then costs what later edits do.

- The state stays in the checkout. Only the crate's outputs are stored, and no
  state is packed, uploaded, or fetched; that is what
  [`shared_incremental`](#carry-state-in-the-cache) does in CI.
- State is kept for every workspace crate a checkout compiles, not only the
  ones you edit, so it takes more disk; see
  [Storage and collection](#storage-and-collection). A checkout that restores
  a crate from the cache compiles nothing and keeps no state for it, so its
  first edit to that crate compiles from scratch once, as rustc cannot use
  state written at another path.
  [`shared_incremental_any_path`](#first-edits-in-a-new-checkout)
  changes that. A workspace crate that misses in such a
  checkout compiles with state, which takes a little longer than without.
- The stored result has the key of a result compiled with state, the one CI
  uses under `shared_incremental`. A local build restores what CI stored for a
  workspace crate, without its state, and the reverse. It does not restore a
  result stored without state, such as one an mbx before this change stored,
  so workspace crates compile once more after updating.
- [`MBX_VERIFY=1`](/troubleshooting#verify-mode) compiles without state and
  compares with results stored without state, so it does not check these
  results. Populate the cache with `MBX_SHARED_INCREMENTAL=0` for an audit.
- rustc gives the object files inside an rlib compiled with state names that
  differ from one compile to the next. A binary, test, or other unit that
  links such an rlib is keyed on its bytes, so it hits when the rlib was
  restored from the cache and misses when the rlib was compiled again. When a
  compile finds a result already stored for its key, mbx replaces its outputs
  with the stored ones, so the units above it still hit.

Set `shared_incremental = false`, or `MBX_SHARED_INCREMENTAL=0`, to store
nothing that was compiled with state. A workspace crate then compiles without
state until its first edit, as before.

### First edits in a new checkout

If you often work in new clones or worktrees, the first edit in each compiles
the edited crate, and every workspace crate above it, from scratch. For a large
crate, turn on:

```sh
mbx settings set shared_incremental_any_path true
```

or set `shared_incremental_any_path = true` in `.mbx.toml`, or
`MBX_SHARED_INCREMENTAL_ANY_PATH=1`. Leave `shared_incremental` unset. Then:

- a workspace crate compiled unedited is stored with its incremental state.
- a checkout that restores the crate does not download that state. Its first
  edit to the crate, or to one below it, fetches the state of the result it
  restored and compiles from it.
- edits stay private, as they do without the setting. They pack and store
  nothing.

It costs more on the builds that are not a first edit:

- An unedited compile also packs and stores its state, about 1 GB for one
  crate of 1.35 million lines, again for each commit that recompiles
  it. Cached results and their state are collected together. With a writable
  remote cache, the state is uploaded too.
- On stable and beta, crates above a workspace crate start later, on edits too;
  see the limits [below](#state-that-fits-any-checkout-path).

A small crate can take longer to fetch and unpack its state than to compile, so
measure a first edit before you keep the setting. If the restored result has no
state, for example because it was collected, the edit compiles from scratch as
before. The setting does nothing here with `shared_incremental = false`,
`eager_incremental = true`, or `learned_incremental = false`, and the
[limits on carried state](#carry-state-in-the-cache) apply.

### Where state lives

mbx keeps the state and its records under `incremental/` in the cache
directory, separately for each checkout. `cargo clean` does not remove this
state. `mbx clean` and `mbx cache remove` remove it for the selected workspace.
[Collection](/managed-targets#collection) collects individual compilation units
across all checkouts. Each profile, target kind,
feature set, or dependency identity can have its own unit. A unit's last use
is the newest of its last-use stamp, its newest rustc session directory, and,
when it has no sessions, the unit directory's modification time. The stamp is
a `<unit>.use` file beside the unit, whose modification time is refreshed at
most once a minute when a build restores the unit from the cache, so a unit
served by the cache on every build does not look idle. While its state is over
the backstop described below, the stamp records the budget it was rejected
under, and cache hits stop refreshing it until a compilation accepts the state
again or the budget changes. Building another unit in the same checkout
does not refresh old units.

A checkout a build is using keeps every unit directory. Collection removes
only the unit's finished rustc sessions there, each under an exclusive lock on
the session's own lock file, taken without waiting, the way rustc's own
session cleanup does. A compiler starting from a session holds that lock, and the session stays. Sessions still being written,
crate directories, churn records, stamps are
left alone. A compiler that starts while its unit's newest session is being
removed finds no session and compiles that unit from scratch once. Under the
size budget, units of such a checkout used within the last hour are kept,
unless they have expired, their state exceeds half the budget, or the disk is
short of `gc.min_free_size`. In checkouts no build is using, held rustc
session locks protect a whole unit, and recent use does not: with many
checkouts and a small budget, state from the last hour can be collected as
soon as a checkout's build ends. `mbx analyze` and the session history say
[why a unit started empty](/analyze#private-incremental-state).
New sessions, lock files receive a 60-second
grace period; stale staging directories can be collected like other units.
A preview (`mbx gc --dry-run`) takes no rustc lock, so it can count a session a
real run keeps.

### Storage and collection

`gc.incremental_max_size` bounds private state across all checkouts. It
defaults to 5% of the cache disk, between 10 GiB and 100 GiB.
`gc.incremental_max_age` defaults to 30 days. Collection removes expired units
first. If the cache is still over budget, mbx evicts units from deleted
checkouts before those from other checkouts, least recently used first within
each group. A missing path on an unavailable drive counts as live. Under
budget, deleting a checkout alone does not discard its units, so recreating
it at the same path can reuse them.
Shared hard-linked files count once across the whole sweep and in
`mbx cache stats`. A collection credits a file's bytes as freed only when it
removes the file's last link, whether it removes a whole unit or a session:
rustc links the files a new session reuses from the one before it, and a
compile can link a file after the sweep listed it. Counts reflect each
sweep's snapshot, so links created during a sweep are counted at the next one. Live checkouts retain their bookkeeping even when all their units are removed;
a deleted checkout loses its directory and bookkeeping after its last unit
is collected.
To change either limit:

```sh
mbx settings set gc.incremental_max_size 30GiB   # or none
mbx settings set gc.incremental_max_age 14d      # or none
```

When set, `gc.max_total_size` is one combined budget for the action store,
[managed target directories](/managed-targets), learned incremental state, and
generated source trees. The aggregate incremental cap defaults to 10% of that
total, at least 10 GiB but never above the total. Explicit incremental limits
still apply. See [Single cache budget](/configuration#single-cache-budget).

The former `learned_incremental_max_size` setting is removed; existing config
files containing it warn and continue. As an internal backstop, a learned unit
whose existing state exceeds half the resolved aggregate incremental budget,
counting each hard-linked file once as collection does, takes the shared compilation path for that compile without private state. Existing oversized state remains for GC;
with no aggregate budget, this backstop is disabled.

## Eager incremental reuse

Eager incremental reuse keeps private incremental state for workspace crates
from their first compilation, before any source edit. The `eager_incremental`
setting defaults to `false` and works locally and in CI. Turn it on for builds
where you expect more source edits and have disk space to retain intermediate
compiler work, such as on developer machines and persistent CI runners.

Enable it for one build:

```sh
MBX_EAGER_INCREMENTAL=1 mbx build --locked
```

Enable it globally on your machine:

```sh
mbx settings set eager_incremental true
```

Or commit the setting in `.mbx.toml`:

```toml
eager_incremental = true
```

Set `MBX_EAGER_INCREMENTAL=0` to override a checked-in setting and return to
the default policy.

mbx manages the private state itself, so eager incremental reuse works with
`CARGO_INCREMENTAL=0`, and a later build can reuse the state even after Cargo's
target directory is removed. Dependencies outside the workspace continue to use
the shared cache. Artifacts linking private workspace outputs also stay
private, except under the `shared_incremental` setting described below.

Measure the initial cost and later edits on your workload before you enable it:

- The first build can be slower, and the state can occupy several GiB.
- Workspace crates use private state whenever mbx can prepare it, even when an
  unchanged compilation could otherwise restore complete shared outputs. Extra
  disk space makes retention practical but does not guarantee a faster build.
  With the [`shared_incremental` setting](#carry-state-in-the-cache), they
  look up the cache first instead.
- Fresh CI runners with no retained state pay the initial cost without the
  next-build benefit, unless they
  [carry state in the cache](#carry-state-in-the-cache), which CI does by
  default.

The state uses the same [storage limits and cleanup](#storage-and-collection) as
learned incremental reuse. For useful reuse, keep the same checkout and target
paths, toolchain, and build flags. Eager incremental reuse follows the same
optimization and LTO limits as learned incremental reuse. It also interacts
with other features:

- mbx keeps private state out of remote caches and cache exports, except
  under the [`shared_incremental` setting](#carry-state-in-the-cache), which
  stores it with the results it produced.
- Without the `shared_incremental` setting, the outputs of these compiles are
  never stored, and artifacts linking them stay private too. With it, they are
  stored and published like other results, under keys of their own.
- Verification disables incremental compilation for the units it selects, but
  units that consume private artifacts still stay out of the shared cache.
- If mbx cannot prepare private state, a unit with no private inputs can fall
  back to ordinary shared caching.
- Unsupported compiler invocations and existing unknown compiler wrappers keep
  their usual bypass behavior.

### Carry state in the cache

A fresh CI runner has no private state, so eager incremental reuse would pay
its initial cost on every run. With the `shared_incremental` setting, a
workspace crate's cached result carries the incremental state it was compiled
with, and the next build that misses starts from that state wherever it runs.
The setting is on by default in CI (`CI` or `GITHUB_ACTIONS` set to `1`,
`true`, or `yes`) and off elsewhere. `true` turns it on anywhere, and `false`
turns it off anywhere:

```sh
MBX_SHARED_INCREMENTAL=0 mbx build --locked   # opt a CI job out
MBX_SHARED_INCREMENTAL=1 mbx build --locked   # opt a local build in
```

A `.mbx.toml` can set it, and `MBX_SHARED_INCREMENTAL` overrides the file.
`MBX_VERIFY=1` turns it off for the build being verified, whatever the
setting says. Verification compiles a unit without incremental state and
compares that with what the cache holds for the same compile, so it does not
check a result that was stored with state: rustc's incremental output is not
byte-for-byte what a compile without state produces. No other step is needed: the state travels through the local
cache, a [remote cache](/remote-cache), and
[`mbx cache export`](/github-action#closure-bundles-for-action-transports)
bundles the way results do.

When the setting is on, a build:

- turns on eager incremental reuse for workspace crates, in CI too.
- looks up each workspace crate in the cache first. A crate the cache holds
  restores its outputs; its state is not downloaded, because nothing compiles.
- starts a crate that misses from its own private state when this runner has
  some. Otherwise it fetches the state that crate's previous result carried,
  from the local cache or the remote, unpacks it into the crate's private
  state directory, and compiles from it.
- packs the finished state of each crate it compiles and stores it with the
  result, unless the state shows an
  [environment value](/limits#cached-results-can-contain-environment-values)
  that the outputs do not. The result's outputs are not private, so the crates
  that depend on it are looked up and stored too.

A CI job whose [remote cache](/remote-cache#read-and-write-policy) is
read-only, such as a pull request job, fetches state but packs none, since it
could not publish it. Its results are stored without state, and a later
compile in the same job starts from the job's own private state. A job that
carries its local store to later jobs by another route, such as
`mbx cache export`, carries no packed state from those compiles.

A result stored this way has a key of its own: a build with the setting set
to `false` never restores it, and a build with the setting on never restores a
result stored without it. A local build that leaves the setting unset uses the
same key for its workspace crates, so it restores these results, without
their state; see [State from the first build](#state-from-the-first-build).
The result's output tree holds a small record,
`.mbx-incremental-state/state.json`, which names the packed state by digest;
restoring the result never writes that record into the target directory. The
packed state is a separate object in the store and on the remote, so a store
or remote that lacks it still serves the result's outputs. It is uploaded on
its own, after the result. `mbx cache export` and `mbx cache import` carry it
with the result when the store holds it, and
[collection](/managed-targets#collection) keeps it as long as its result.

Carrying state never fails a build. A crate whose previous result carried no
state, or whose packed state neither store holds, compiles from scratch
without a message. A packed object that is damaged, an unpack that fails, or a
fetch error makes the build warn and compile that crate from scratch. A packed
state that cannot be stored makes the build warn once, and the result is
stored without it. A packed state that fails to upload is reported like any
other failed upload, and the result is still published.

Restored state helps only where rustc would have reused it locally:

- The checkout must be at the same path, unless
  [`shared_incremental_any_path`](#state-that-fits-any-checkout-path) is on. State packed in another checkout path
  is not used: a crate with no state of its own compiles without any, the
  build warns once, and the result it stores records the new path and no
  state. The next build that compiles the crate at the new path stores state
  with its result, and the build after that starts from it. So after a
  checkout moves, two builds of a crate on fresh runners go without carried
  state. Jobs that share one cache from two checkout paths and take turns
  never carry state for the crates they both compile, and each warns. rustc
  ties incremental state to the
  working directory it was compiled in and discards state from another one,
  and `--remap-path-prefix` does not change that. GitHub-hosted runners check
  out a repository at the same path on every run.
- A `Cargo.lock` change that moves a dependency to another version gives every
  crate that depends on it, directly or through other dependencies, a new
  `-C metadata`, which is part of the crate's identity to rustc. State saved
  for those crates before the change is not used, so they compile from scratch
  once.
- A change that moves code to another line in one workspace crate can cost
  the crates that call it most of their state. rustc's state records source
  positions, including those of the generic and `async` functions a crate
  calls in its dependencies. One line added above such a function is enough:
  rustc uses the state but redoes much of the work for the code that calls
  it, and for an `async` function also when only a private `async` function
  it awaits has moved. In a small test, moving a function that is neither
  generic nor `async` cost its callers nothing. Code added at the end of a
  file moves nothing, and neither does a new module when its `mod` line goes
  below the code already in that file. So a change inside one crate
  recompiles that crate incrementally, while a change that shifts lines in a
  crate many others call can cost those others nearly a compile from scratch.
  In one measurement with rustc 1.100.1, one comment line added at the top of
  a file in a utility crate made a 400,000-line `async` crate that calls it
  take 67 s to recompile with state, against 79 s without state and about
  11 s when the same file only gained a function at its end. Plain Cargo on
  one machine has the same limit; rustc tracks it in
  [rust-lang/rust#47389](https://github.com/rust-lang/rust/issues/47389).
- The toolchain, target, profile, features, and build flags must match. A crate
  built differently is a different unit, with its own previous result.
- Only compiles that keep state carry any: those the
  [optimization and LTO limits](#learned-incremental-reuse) leave eligible.
  mbx keeps no state for a compile that asks for LTO in any form other than
  `lto = "off"`, including linker-plugin LTO (`-C linker-plugin-lto`). It also
  keeps none for an optimized compile that would run local ThinLTO, which is
  any opt-level above 0 unless `lto = "off"` or `codegen-units = 1` is set. The
  exception is opt-level 1 on rustc 1.100 and later.
- A crate that [assembles a file](#crates-that-assemble-a-file) keeps no state,
  so it carries none.
- State from an mbx that names its state differently is not used, and the
  crate compiles from scratch once.
- rustc loads incremental state without verifying it. Allow
  [remote writes](/remote-cache) only from builds you trust, as for any other
  result.

An older mbx sharing the same store does not know the packed state belongs to
a result. Its collection removes such objects first, and its
`mbx cache import` leaves them out. Later builds then compile those crates
from scratch once.

#### State that fits any checkout path

Where each build gets a checkout of its own, such as a new clone per task or
runners with different work directories, carried state is never used, because
rustc discards state compiled in another directory. To let a checkout at
another path start from it, add:

```toml
# .mbx.toml
shared_incremental = true
shared_incremental_any_path = true
```

or set `MBX_SHARED_INCREMENTAL_ANY_PATH=1`. It is off by default. CI already
turns `shared_incremental` on.

On a developer machine you can leave out `shared_incremental`, so that only
unedited compiles carry their state; see
[First edits in a new checkout](#first-edits-in-a-new-checkout).

A crate that carries state then compiles with rustc's
`-Zremap-cwd-prefix=.`, which records `.` in place of the working directory.
State compiled that way fits any path, so the first edit in a new clone starts
from the state its previous result carried. The new clone needs the same
store or [remote cache](/remote-cache) as the build that stored it.

rustc also discards state when its output directory changes, so these compiles
are given `--out-dir` relative to the directory rustc runs in, which for
workspace members is normally the workspace root.

- **The target directory should be inside the workspace.** One outside it keeps
  an absolute path, so state fits only a checkout that uses the same one. So
  does `split-debuginfo=unpacked` away from Apple platforms, where the debug
  info finds its files by that path.
- **On Linux, keep the target directory and the mbx cache on one filesystem.**
  A program with debug info records where each dependency was loaded from, so
  mbx hard-links them to one path for every checkout while it compiles. Where
  it cannot link them, the program is rebuilt in full in a new checkout.
  Libraries are unaffected.
- **It needs rustc 1.100 or newer.** With an older compiler the setting does
  nothing.
- **It uses `RUSTC_BOOTSTRAP` on stable and beta.** The flag is unstable, so
  mbx sets `RUSTC_BOOTSTRAP=1` for the rustc processes that take it, with
  `-Zallow-features=` so a crate cannot turn on language features. A crate that
  reads the variable with `env!` or `option_env!` is compiled again without
  the flag, every time it compiles, and so keeps state tied to its path. A
  build that sets `RUSTC_BOOTSTRAP` itself, or passes a `-Z` flag, is left
  alone.
- **Dependents of a crate compiled with `RUSTC_BOOTSTRAP` start later.**
  Cargo normally starts them as soon as the crate's metadata is written. mbx
  holds that signal until the compile ends, in case it has to compile the
  crate again.
- **Debug info records `.` as the working directory.** A debugger started
  outside the checkout needs a source path mapping to find the source.
- **Results have keys of their own.** Turning the setting on or off compiles
  the crates that carry state once, and builds with and without it do not
  restore each other's results for them.
- **Give jobs that share a cache the same setting.** mbx remembers one previous
  result for each crate, so a build of the other kind can replace it, and the
  next edit then compiles that crate without carried state.

State restored at another path is still subject to the other limits above: it
helps as far as rustc would have reused it in the directory it came from.

## State that rustc fails with

rustc trusts its incremental state. A damaged file in it, or a mistake in
rustc's own incremental support, can make rustc crash with an internal compiler
error, or produce an object that the linker cannot read. Without help, every
later build that starts from that state fails the same way until it is deleted.

When rustc crashes after starting from existing state, or cannot link or archive
a crate whose state holds a damaged object file, mbx deletes that state and
compiles the crate once more without it. The build then warns once that it
discarded state. If the second attempt fails too, mbx reports its result. When
the second attempt succeeds and mbx [carries state in the
cache](#carry-state-in-the-cache), later checkouts start from the new state. An
ordinary compile error is never compiled twice.

## Crates that assemble a file

rustc tracks the files a crate reads through `include_bytes!`, `include_str!`,
and its modules, but not those an assembler directive such as `.incbin` or
`.include` reads inside `asm!`, `global_asm!`, or `naked_asm!`. With incremental
state, rustc can reuse an object made from the old contents of such a file.

mbx therefore keeps no incremental state for a crate whose code names one of
those macros when a file it is compiled from, including one read with
`include_str!`, spells `incbin` or the `.include` directive. The crate then
compiles without state when it is edited, as it does in plain Cargo with
`CARGO_INCREMENTAL=0`. Inline assembly without such a directive keeps its state.

Such a crate [is not cached](/limits#rust-crates-that-assemble-a-file) either,
unless Cargo downloaded it and it has no build script.

Older releases kept state for these crates, and mbx removes it when it
recognizes one. Without a target directory from an earlier build, mbx can miss a
directive in a text file or outside the source directory until the crate has
compiled, so the first build after an update can still start from that state. If
you have such a crate, run [`mbx clean`](/cli/clean) in its workspace once after
updating.

mbx does not see a directive that is put together from pieces, such as
`concat!(".inc", "bin")`, spelled with escapes, such as `".inc\x62in"`, or
brought in by a dependency's macro. For a
crate like that, read the file with `include_bytes!`. In
[Cargo incremental mode](#cargo-incremental-mode) Cargo keeps the state, and
rustc's limit applies to every crate.

## Cargo incremental mode

By default, mbx sets `CARGO_INCREMENTAL=0` and uses learned incremental reuse
for changing crates. Set `MBX_INCREMENTAL=1` to let Cargo manage incremental
compilation of workspace members instead:

```sh
MBX_INCREMENTAL=1 mbx build
```

mbx then stops forcing `CARGO_INCREMENTAL=0` but does not set it, so Cargo's
profile settings decide. By default, Cargo compiles local packages
incrementally in dev profiles and not in release. A `CARGO_INCREMENTAL=0`
already in your environment still wins, and mbx warns about it.

Cargo's incremental artifacts remain checkout-specific and bypass the shared
cache, and their dependents may also miss. Use this mode only when you want
that tradeoff. It has no effect in CI or when eager incremental reuse is
enabled; see [Overrides and CI](#overrides-and-ci).

When `RUSTC_WRAPPER` or Cargo's `build.rustc-wrapper` already names another
tool, mbx defers to it and caches no Rust compilations. It then leaves
`CARGO_INCREMENTAL` alone, with or without `MBX_INCREMENTAL`: a value in your
environment applies, and otherwise Cargo's profile settings decide.

## Overrides and CI

- `MBX_LEARNED_INCREMENTAL=0` disables learned incremental reuse.
- `MBX_INCREMENTAL=1` hands incremental control to Cargo unless eager
  incremental reuse is enabled.
- `MBX_EAGER_INCREMENTAL=1` takes precedence over both policies and saves
  private workspace state from the first compilation, locally or in CI.
- `MBX_SHARED_INCREMENTAL` turns on eager incremental reuse and
  [carries its state in the cache](#carry-state-in-the-cache). Unset, it is on
  in CI and off elsewhere; `0` turns it off in CI. Outside CI, `0` also stops
  learned incremental reuse keeping
  [state from a workspace crate's first build](#state-from-the-first-build).
- `MBX_VERIFY=1` disables learned and eager incremental reuse for the build
  being verified, and turns `shared_incremental` off.
- When `CI` is `1`, `true`, or `yes` (case-insensitive), mbx always turns off
  Cargo incremental mode and learned incremental reuse. `MBX_INCREMENTAL=1`,
  `MBX_LEARNED_INCREMENTAL=1`, and the `incremental` and `learned_incremental`
  settings do not re-enable them. Eager incremental reuse is the only
  incremental mode available in CI, and only when `eager_incremental` or
  `shared_incremental`, which is on in CI by default, enables it. The
  exception is a build that
  [defers to another `RUSTC_WRAPPER`](#cargo-incremental-mode): Cargo's own
  settings decide there, so set `CARGO_INCREMENTAL=0` to keep it off.

## Incremental counts in the build summary

The build summary counts compilations that kept private incremental state as
`incremental`: mbx ran the compiler for them but did not store the results.
This count overlaps `misses` and `not looked up`, and it is separate from the
`incremental` bypass reason that
[Cargo incremental mode](#cargo-incremental-mode) produces.
[Incremental](/cache-results#incremental) in Cache results explains how to read
these counts, and the [JSON build report](/cache-results#json-build-report)
records the count as `incremental_compilations`.

Under the `shared_incremental` setting, mbx stores the results of these
compilations, and the summary counts them as misses rather than as
`incremental`. A local build's first compilation of a workspace crate is
stored and counted the same way. When a build compiled any crate with
incremental state, the CI and full summaries add a line saying where that
state came from: the state this checkout kept from an earlier build, state
fetched with a cached result, or none. It also says how many units' state was
packed. This one is from a CI job on a runner that kept its cache directory,
as a persistent volume does, after an edit to the lower of two workspace
crates:

```text
mbx[cache]: incremental state: 2 compilations started from this checkout's earlier state, 0 from fetched state (0 B fetched in 0s, 0 B unpacked in 0s), 0 started empty; 2 units packed (83.8 KiB in 93.4ms)
```

On a runner that kept nothing, the same crates start from fetched state
instead, or start empty when nothing was carried.

The [JSON build report](/cache-results#json-build-report) records the same
figures: `private_state_existing_compilations`,
`shared_state_restored_compilations`, `private_state_cold_compilations`,
`shared_state_fetched_bytes`,
`shared_state_fetch_duration_ns`, `shared_state_unpacked_bytes`,
`shared_state_unpack_duration_ns`, `shared_state_packed_units`,
`shared_state_packed_bytes`, and `shared_state_pack_duration_ns`. Each
compilation's event row says where its state came from: `fetched` when it
started from state an earlier result carried.

The [local-edit benchmark](/benchmarks#local-edit) reports both the initial
state-building cost and a later edit.
