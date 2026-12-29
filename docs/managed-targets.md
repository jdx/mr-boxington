---
description: Understand target placement, disk budgets, automatic collection, and cleanup commands.
---
# Managed target directories

Cargo normally writes build outputs to `<workspace>/target`. Deleting a
worktree deletes useful outputs, while abandoning a checkout leaves gigabytes
behind indefinitely.

Managed target directories are on by default. The first build creates one:

```sh
mbx build
```

mbx places the target directory in its cache directory and leaves a symlink at
`target`, so familiar paths keep working:

```text
target -> <cache_dir>/targets/v1/<checkout digest>
```

If a checkout already has a real `target/`, its first mbx build outside CI
moves it there and keeps its outputs. See
[Adoption during a build](#adoption-during-a-build).

Cargo keeps reporting artifacts through the workspace's `target` path, so
debugger launch configurations do not capture the managed target's own path,
which collection may later replace. In a Git checkout, mbx also adds the exact
link path to `.git/info/exclude` when necessary. A directory-only `target/`
pattern does not match a symlink; the local exclude keeps `git status` clean
without changing the project's `.gitignore`.

::: warning Windows
Creating the link requires Developer Mode or a privileged process on Windows.
If Windows cannot create it, mbx lets Cargo use its ordinary target directory.
:::

## When mbx leaves a target alone

mbx does not override a target directory you set with `--target-dir`,
`CARGO_TARGET_DIR`, or Cargo's `build.target-dir` configuration. For the cases
where mbx leaves an existing `target/` in place, including every CI build, see
[Adoption during a build](#adoption-during-a-build) and
[Eligibility and recovery](#eligibility-and-recovery).

mbx still removes unused build units from such a directory, once a build run
through mbx has built into it. See
[Ordinary target directories](#ordinary-target-directories).

## Checks run beside builds {#check-lanes}

Cargo locks a target directory while it compiles, so a `cargo clippy` started
next to a `cargo build` waits for the build to finish. mbx gives `check` and
`clippy` a **check lane**: a directory of their own inside the managed target.
A `clippy` and a build then run at the same time, with nothing to configure:

```sh
mbx build &
mbx clippy --workspace --all-targets -- -D warnings
```

```text
target/            (linked to the managed target)
├── debug/         build, test, run
└── check/debug/   check, clippy
```

Aliases count: `mbx c` and an alias such as `chk = "check"` get the check lane
too. Builds keep writing to `target/debug`, so binaries stay where they always
were. Both commands share one compile budget and one cache, so the second
starts with whatever the first has already stored. The check lane is part of
the managed target: mbx collects, moves, and removes it with the rest.

The first `check` or `clippy` in a checkout after upgrading compiles into the
check lane rather than reusing `target/debug`. The cache restores most of that
work. Proc macros and build scripts, which Cargo compiles for both, exist once
in each directory.

mbx does not give `check` and `clippy` a check lane when:

- `--target-dir`, `CARGO_TARGET_DIR`, or `build.target-dir` sets the target
  directory
- Cargo's build directory is set at all, with `build.build-dir`,
  `CARGO_BUILD_BUILD_DIR`, or `--config`, because that is where Cargo keeps
  the lock and a check lane cannot move it
- mbx is not placing the target, for example with `target.views = false` or
  while `target/` is still a real directory

Running in CI does not turn the check lane off. A CI checkout with no
`target/` gets a managed target and a check lane like any other, while one
that restored a real `target/` from its cache gets neither. See
[Adoption during a build](#adoption-during-a-build) for CI settings.

Set `target.lanes = false` (`MBX_TARGET_LANES=0`) to have `check` and `clippy`
write to the same profile directory as builds, such as `target/debug`. Two
builds, or a build and a test run, still share `target/debug` and wait for
each other; give them separate targets as described in
[Parallel builds](/scheduling).

## Inspect and clean up

| Command | Effect |
| --- | --- |
| `mbx cache stats` | Inspect the action store, managed targets, and learned incremental state |
| `mbx cache projects` | Show action-store and managed-target use for each recorded workspace |
| `mbx cache largest` | List the largest objects and action results in the store |
| `mbx gc --dry-run` | Preview collection under the configured budgets |
| `mbx gc` | Collect eligible targets, cached objects, and learned incremental state |
| `mbx clean` | Remove this workspace's managed target, link, and learned incremental state |
| `mbx adopt [--recursive] [PATH]...` | Adopt existing `target/` directories without deleting their contents |
| `mbx cache remove /path/to/workspace` | Remove the managed target and learned incremental state, then forget that workspace's cache claims |
| `mbx cache remove --interactive` | Choose recorded workspaces to remove from a list (needs a terminal) |

`mbx clean` and `mbx cache remove` keep the target directory, with a warning,
while a command run through mbx is using it. `mbx clean` also accepts a
workspace path, or `--under <ROOT>` to clean every workspace recorded at or
beneath an absolute path, including nested worktrees. The root can already be
deleted. It keeps shared cache objects and the workspace's cache claims, so a
later build can restore matching outputs. `mbx cache remove` forgets those
claims as well. Objects other workspaces use remain available, and collection
later reclaims the ones nothing needs.

`cargo clean` follows Cargo's own target-directory behavior and does not
remove mbx's private incremental state.

## Change target placement

Set `target.root` to place managed targets on another local disk:

```sh
mbx settings set target.root /path/to/local/build-targets
```

mbx clones or hard links restored outputs only when the managed target root is
on the same filesystem as the cache directory. On another filesystem, it copies
every restored output; `mbx doctor` reports which method the root gets. See
[Output restoration](/how-it-works#output-restoration).

After any builds using the old target have finished, the next build in a
checkout points its mbx-owned `target` link into the new managed target root:

- When the old directory can be renamed to the new location, mbx moves it and
  preserves its outputs.
- When a rename fails, including across filesystems, mbx creates the destination
  and removes the old directory. It does not copy the old outputs. Matching
  compilations can be restored from the shared cache; other work compiles again.

mbx then retires the old collection record. The target budget scales with the
destination disk unless you set it explicitly.

Each checkout moves only when it builds again. Automatic collection, `mbx gc`,
`mbx cache stats`, `mbx clean`, and `mbx cache remove` look only under the
current `target.root`. A target left under the old root, including one whose
checkout is already deleted, is never counted against a budget or collected.
Before you change the root, run `mbx gc` to collect the targets of deleted
checkouts, and run `mbx clean` for checkouts you no longer build. If you already
changed it, run both commands with `MBX_TARGET_ROOT` set to the old root.

## Adopt existing target directories {#existing-target-directories}

Use `mbx adopt` to bring existing `target/` directories under mbx management
without deleting their contents. mbx moves each directory under the managed
target root and leaves a link at its original path. From then on, Cargo keeps
using `target/`, and mbx collects the directory under the same rules as any
other managed target.

Adopt the current checkout, name specific checkouts, or search below one or
more directories:

```sh
mbx adopt                             # the current checkout
mbx adopt ~/src/project               # one checkout
mbx adopt --recursive ~/src           # checkouts anywhere below a directory
mbx adopt --recursive --dry-run ~/src # preview without moving anything
```

Use `--dry-run` to see which directories are eligible without moving them.
mbx prints the [logical size](#collection-byte-counts) of each adopted
directory and the reason it left each skipped checkout alone. A run over
several checkouts ends with a total:

```text
adopted /home/me/src/project/target (2.4 GiB logical)
adopted /home/me/src/other/target (912.0 MiB logical)
adopted 2 target directories (3.3 GiB logical)
```

Recursive searches look for directories containing both `Cargo.toml` and a
real `target/`. They do not descend into hidden directories, `target/`
directories, or symbolic links.

### Adoption during a build

A build that finds an existing real `target/` moves it under the managed target
root the same way and keeps its outputs:

```text
mbx[cache]: moved the existing target/ directory under the managed root (2.4 GiB logical)
```

This happens with or without a terminal, so builds run by coding agents and
scripts adopt too. If Cargo is still writing to the directory, or a command run
through mbx is still using it, the build continues in it and a later build
moves it. Set `target.views = false` to keep every `target/` where Cargo puts
it.

CI builds leave an existing `target/` in place, because a CI cache step that
saves `target/` would save only the link. A CI checkout with no `target/`
still gets a managed target, so if your CI caches `target/` itself, set
`MBX_TARGET_VIEWS=0` there. The [GitHub Action](/github-action#github-actions-cache)
sets it for you with its default `github` backend and `target` payload.

If the managed target root is on another filesystem, mbx cannot rename the
directory into it. An interactive build then offers to remove the old outputs
instead, with “Keep it” selected by default. Non-interactive builds never
remove a directory, and the `mbx adopt` command never deletes or copies one.

### Eligibility and recovery

`mbx adopt` leaves a checkout unchanged and prints the reason when:

- `--target-dir`, `CARGO_TARGET_DIR`, or Cargo's `build.target-dir` names the
  target directory
- it is a workspace member, whose outputs live in the workspace root's
  `target/`
- managed targets are turned off for it
- its `target/` is on a different filesystem from the managed target root,
  where a rename would require copying
- `target/` is already a symbolic link

A build skips the same cases without printing a reason, except that an
interactive build offers to remove a `target/` on another filesystem; see
[Adoption during a build](#adoption-during-a-build).

To adopt a directory skipped for being on another filesystem, set
`target.root` to a location on that filesystem. If that filesystem does not
also hold the cache directory, mbx copies every restored output into the
managed target instead of cloning or hard linking it.

Before moving a directory, mbx takes its Cargo build locks. If a build is still
writing there, `mbx adopt` leaves that directory in place and reports
`Cargo is using <path>, so it was not adopted`. A command run through mbx that
is still using the directory after Cargo has finished, such as `mbx test` or
`mbx run` started with `target.views = false`, keeps it in place the same way,
with `another command is using <path>, so it was not adopted`. `mbx adopt` goes
on to the remaining checkouts, then exits with a failure status; run it again
once the build or command finishes. Otherwise mbx renames the directory into the managed target root
before creating the link. If the link or collection record cannot be created,
mbx moves the directory back. When you accept the build-time removal option,
mbx deletes the old outputs only after their managed replacement is ready.

Adoption preserves the files already in `target/`, but it does not make every
plain Cargo artifact immediately reusable by mbx. Cargo keys builds run
through mbx differently, so the first mbx build may compile artifacts that
were produced without mbx. A target directory previously built through mbx
remains fresh after adoption.

## Start new checkouts from existing units

With Cargo 1.100 or later, the first build of a profile in a new checkout
copies the registry and Git dependency build units that another checkout's
managed target already built. Cargo treats the copies as fresh and skips those
units, so the build compiles or restores only what differs:

```text
mbx[target]: copied 302 registry build units from /home/me/src/project
```

mbx tries other managed targets, most recently used first, and copies from the
first one with units for this checkout's dependencies. Where the filesystem
records access times, it copies only the units that profile's latest build
read. The same profile below each target triple the other checkout built is
copied too, so a target chosen in Cargo configuration is covered. Copies are
reflinks where the filesystem supports them.

`check` and `clippy` in their [check lane](#check-lanes), and editor checks
under `target/rust-analyzer`, are seeded the same way from that directory in
the other checkout. The first `cargo check` in a new worktree then checks only
the workspace's own crates. mbx skips this step when:

- the profile already has a `build/` directory in this checkout
- the Cargo running this build is older than 1.100
- a build holds the Cargo lock of either profile
- no other checkout was built by Cargo 1.100 or later

Path dependencies and workspace members are never copied. Cargo trusts their
source modification times, so a copied unit could pass as fresh with another
checkout's contents.

The same build also copies `.rustc_info.json`, the record Cargo keeps of what
the compiler answered to its probes, into a target directory that has none.
Before it compiles anything, Cargo asks rustc for its version and for what its
host and target look like, and in a new target directory it starts rustc for
each question. With the record in place it reads another checkout's answers
instead. Cargo checks the record against the compiler it is about to run and
files each answer under the probe's arguments, so a record from a checkout on
another toolchain or with other flags is ignored, and Cargo asks rustc as
before. Only the answers of probes that succeeded are copied: Cargo repeats a
recorded failure without asking again, so a probe that failed in the other
checkout is asked afresh here. mbx takes the record from the checkout the
units came from when that checkout has one, and otherwise from the most
recently used managed target that does.

A build's own target directory takes the record whichever Cargo version runs
the build. A check lane or the editor's directory takes it only once that
directory exists. On a first build there, that means units were copied into
it, so a lane's first build under a Cargo older than 1.100 asks rustc as
before: mbx does not create a target directory for Cargo, because Cargo tags
only the ones it creates itself.

[Collection](#unused-build-units) removes copied units this checkout does not
use. Where the filesystem does not record access times, as under `noatime`,
mbx cannot tell which units the other checkout last read. It then copies every
unit of each dependency, and the unused copies stay until the target directory
itself is collected.

Turn copying off for one command with `MBX_TARGET_SEED=0`, or from then on with:

```sh
mbx settings set target.seed false
```

## Collection

mbx records which checkout each managed target belongs to. By default, automatic
collection is due an hour after the last completed sweep and starts after a
build. It is due sooner [when the cache grows quickly](#when-the-cache-grows-quickly)
or [the disk runs low](#when-the-disk-runs-low). It normally runs in the background after the build has returned, so walking every managed
target never holds up the build that came due. The next build reports what it
removed. If mbx cannot start the background collector, the build collects in
the foreground instead.

The automatic collection interval starts when a sweep finishes. If a sandbox
kills the background collector when its build exits, the next build can retry
immediately. A collector that panics still counts as a finished sweep, so the
next one waits the usual interval: `gc.interval`, or at most five minutes while
[the cache grows quickly](#when-the-cache-grows-quickly) or
[the disk runs low](#when-the-disk-runs-low).

Set `gc.interval` to change how often collection runs. To turn automatic
collection off, including the collection described in
[When the cache grows quickly](#when-the-cache-grows-quickly) and
[When the disk runs low](#when-the-disk-runs-low), set `gc.auto = false`
(`MBX_GC_AUTO=0`). `mbx gc` still collects when you run it.

Every command you run through mbx, such as `mbx test`, `mbx run`, or
`mbx nextest run`, holds a shared lease on its target directory from start to
exit. Collection does not remove a directory while any command holds its lease.
`mbx gc` and the next build's report list such directories as kept, for
example `kept 1 target directories in use by running commands`. The lease ends
when the mbx process exits or is killed, and the usual rules then apply.

A program that takes no lease is protected by what it uses instead. This covers
a binary you start directly from `target/`, such as `target/debug/app` in a
benchmark loop or test binaries built earlier with `--no-run`, and a child
process that keeps running after its mbx process was killed. Before removing
target directories to meet a budget or an age limit, collection checks your
own processes once. On Linux, it keeps a directory while any of them executes
a file in it, maps one (a shared library, for example), or has one open. On
macOS, only the executable a process runs is checked. Windows refuses to
remove a directory that holds a running program or an open file, and
collection counts that directory as in use. Such directories are reported with
the leased ones as `kept N target directories in use by running commands`. If
the check cannot finish within two seconds, that collection protects nothing
this way.

This protection does not apply while the disk is short of `gc.min_free_size`
(see [When the disk runs low](#when-the-disk-runs-low)). On a short disk, only
a lease or Cargo's build lock keeps a directory, so a program started by hand
can lose its target directory. On Linux and macOS it keeps running, but it
cannot be started again until the next build. Cargo run through the `target`
link without mbx is protected while Cargo holds its build lock.

Ctrl-C stops the whole process group, so it ends the command and its lease
together.

A target directory is used when a build starts and again when the mbx command
ends, even if the build fails. For `cargo run`, the command ends when the
program exits. Writes by plain Cargo through an existing `target` link count as use too.
Collection samples profile directory modification times and their immediate
`deps/`, `build/`, `.fingerprint/`, and `incremental/` directories, plus the
top-level `doc/` directory, for both age
expiry and size ranking. In-place overwrites and deeper output additions can
leave these times unchanged. Plain Cargo has no mbx lease; recent writes do
not prevent eviction when the size budget requires it.

After collecting a view whose checkout still exists, GC leaves an empty
directory at the same path. It never changes the checkout's `target` link.
If allocation of the placeholder fails, collection logs a warning and still
frees the old outputs. The next mbx build recreates the missing directory. The empty placeholder is stable across
sweeps and is not counted as a live view. Its ownership record stays until its checkout disappears; if plain Cargo
writes into it, those writes count as use like any other view. Abandoning the
checkout allows collection to remove the placeholder.

A target directory is also used when a program runs
one of the executables or loads one of the libraries at the top of a profile,
such as `target/debug/app` or `target/x86_64-unknown-linux-gnu/release/app`.
This covers a program that runs often but is rebuilt rarely, such as one a hook
runs, one on your `PATH`, or one linked from `~/.local/bin`. Collection reads
that from the file's access time, so it needs a filesystem that records access
times (`mbx doctor` warns when it does not). Under Linux's default `relatime`, a
file's access time moves at most once a day, so a program run several times a
day counts as used once a day. Executables under `deps/` and `build/` do not
count, and neither does a program hard linked to the shared cache: every
target linking it shares one access time. mbx restores a program as a file of
its own, so only a target that an older mbx release filled, on a filesystem
that cannot clone files, holds such a link.
Such a target counts as used when it is built, as before. A target that no build has used for `target.max_age` but whose programs
still run keeps all of its [build units](#unused-build-units), so a library a
program loads from `deps/` or `build/` stays too.

A target directory is removed when any of these is true:

- Its checkout is gone. This happens regardless of the limits below. A checkout
  on a drive that is unplugged or not mounted is
  [not treated as gone](#checkouts-on-another-volume).
- It has gone unused for `target.max_age`, 30 days by default. The next build
  in that checkout can restore matching cached outputs. Evicted or unsupported
  work must compile again.
- The managed targets together exceed `target.max_size`. The least recently
  used go first, including the most recent directory if needed. Active builds
  and `target.keep` protect targets; if protected state prevents meeting the
  budget, mbx warns.
- The disk is low on space. See [When the disk runs low](#when-the-disk-runs-low).

[Keep or evict specific checkouts](#keep-or-evict-specific-checkouts) changes
the order for checkouts you list.

`mbx gc` prints the `target.max_size` warning. A background sweep does not add
that warning to the next build's report. Instead it writes it to
`gc/v1/sweep.log` in the directory `mbx cache dir` prints, and each sweep starts
that log afresh.

Removing a target directory never removes cached compilations from the store.
When the store itself must shrink, compilations no live checkout uses go
first. That includes compilations of a registry dependency version that no live
checkout's `Cargo.lock` names any more: after `cargo update`, the replaced
versions stop being protected at the next sweep. Build-script runs, compilations
that also read your own sources, and C or C++ files compiled from outside the
registry keep their protection. A checkout whose `Cargo.lock` mbx cannot read
keeps everything its builds recorded. A live checkout's other
compilations go only when that is not enough to bring the store within its
budget or relieve a short cache disk, and losing one costs a recompile.

This changes only the order. Nothing is removed while the store fits its
budget, and switching back to an earlier lockfile still restores whatever has
not been evicted.

### Checkouts on another volume

A checkout's path can be missing because someone deleted the checkout or because
its drive is not mounted. When a checkout is on a different volume from the
cache, each build records that volume's ID. mbx then treats the checkout as
deleted only if the closest parent directory that still exists is on the
recorded volume. After you unplug an external drive, that parent is on another
volume, so mbx keeps the checkout's records and target directory. The age, size,
and low-disk limits still apply to them.

mbx reads volume IDs on macOS, on Windows, and on ext4, Btrfs, and ZFS on Linux
5.8 or later. For other filesystems, for older Linux kernels, and for checkouts not built since mbx started recording
the ID, it uses the cache's volume instead: a missing checkout counts as deleted
only if its closest existing parent is on the same volume as the cache.

### Unused build units

Within a retained target directory, Cargo leaves previous build units behind
whenever a lockfile update, feature change, or toolchain update moves its builds
on to new ones. Collection also removes
those units once no build has used them for `target.max_age` plus a day:

- With Cargo 1.100 or later, each unit is its own directory,
  `<profile>/build/<package>/<hash>/`, and each is removed on its own.
- Earlier Cargo versions spread units across `deps/`, `.fingerprint/`, and
  `build/`. mbx removes that layout as a whole once no build has used any of
  it, which happens after a checkout moves to Cargo 1.100.

Cargo reads the fingerprint of every unit a build uses, even when there is
nothing to compile, and mbx judges use by that read's access time. The extra
day covers Linux's default `relatime`, which refreshes an access time at most
daily. mbx skips this step when the filesystem does not record access times,
as under `noatime`, and leaves a target directory alone while a build holds
its Cargo lock.

The next build that needs a removed unit restores it from the cache or
compiles it again. Unused units go before the size budget is weighed, so they
are removed ahead of whole target directories. `target.max_age = "none"` keeps
unused units, apart from the replaced executables below and units whose
compiler is gone.

Units a newer build of the same crate replaced, units whose compiler is no
longer installed, and stale incremental state go sooner. The
[removal rules](#ordinary-target-rules) describe each of them, and they apply
here as they do to ordinary target directories.

### Replaced dependency versions {#replaced-dependency-versions}

Updating a dependency leaves the old version's units in the target directory,
along with the units of everything built against it, workspace packages
included. `Cargo.lock` shows that the checkout as it is now cannot use them, so
collection removes them without waiting for `target.max_age`, once:

- a build through mbx (`build`, `check`, `test`, `run`, `bench`, `clippy`,
  `doc`, `rustc`, or `nextest`) has succeeded with the lockfile as it is. A
  run during which `Cargo.lock` changed, including one that updated it, does
  not count, nor does an alias that adds its own target directory, manifest,
  or configuration, nor a `nextest` run that reuses an archive or binaries
  built earlier;
- that lockfile has been the one built for a day; and
- the unit itself has gone untouched for a day, plus the day of slack described
  above.

Unlike the other unit cleanup, this works where the filesystem does not record
access times, as is usual for APFS on macOS. There, only writes to a unit count
as touching it. It needs Cargo 1.100 or later.

A unit is replaced when it was built from a registry version of a package that
the lockfile now lists only at other versions, or when it was built against such
a unit. mbx leaves alone git and path packages, packages the lockfile no longer
names at all, and anything last built with a different lockfile than the current
one, such as a branch you switched to and have not built.

Going back to the old lockfile after the removal restores those units from the
cache, or compiles whatever the cache no longer holds. If another workspace with
a lockfile of its own builds into the same target directory, its versions of
shared packages can be removed this way too. To keep every unit until it ages
out:

```toml
[target]
prune_outdated_dependencies = false
```

### Replaced test binaries

Test binaries, examples, benchmarks, and programs are the largest units in a
target directory. An edit to a package's source rebuilds them in place, but a
change to its features, profile settings, or dependencies links them again
under a new hash. Switching between feature sets, bumping a dependency, or
checking out a branch with a different lockfile leaves the previous builds
behind, and they would otherwise wait the full `target.max_age` to go.

With Cargo 1.100 or later, collection keeps the most recently used build of
each executable and removes the older ones once no build has used them for a
day, plus the day of slack `relatime` needs. A checkout that switches between
two feature sets or branches during the day keeps both builds. Libraries,
build scripts, and `cargo check` output are not affected; they wait for
`target.max_age`. The same access-time and Cargo-lock conditions as above
apply.

`target.max_executable_builds` sets how many builds of each executable to keep:

```toml
[target]
max_executable_builds = 3   # keep the three most recently used builds of each
```

`"none"` keeps every build until `target.max_age` removes it.

### Object files

On macOS, rustc keeps the object files of each compilation beside the program
in `deps/`, because the program's debug information points into them
(`split-debuginfo = "unpacked"`, which Cargo uses on macOS for profiles with
debug info, such as `dev` and `test`). Each compilation of a unit
writes a complete new set and leaves the previous ones, so an incremental
build of a test crate edited all day can leave tens of thousands of them. When
a compilation through mbx succeeds, it removes that unit's object files that
are older than the compilation and that the compilation did not write, replace,
or link again. The set the program's debug information names stays. An object
file rustc still keeps in its incremental session goes on a later compilation.
An older name of an object that is still in use goes once a compilation links
that object under a new name, so a unit keeps the object files of its last few
compilations at most.
Nothing is removed after a failed compilation or under `-C save-temps`. On
Linux and Windows, rustc deletes these object files itself. On Linux, a project
that sets `split-debuginfo = "unpacked"` gets split DWARF files (`.dwo`) beside
the program instead, one set per compilation; mbx does not remove those.

### Budgets scale with the disk

All three budgets scale with the disk that holds the data. By default, targets,
learned incremental state, and the action store share the cache disk. A custom
`target.root` uses its own volume for the target budget:

| Budget | Default | Bounds |
| --- | --- | --- |
| `gc.max_size` (action store) | 5% of the disk | 5 GiB to 500 GiB |
| `target.max_size` (managed targets) | 10% of the disk | 10 GiB to 100 GiB |
| `gc.incremental_max_size` (learned incremental state) | 5% of the disk | 10 GiB to 100 GiB |

Scaled budgets are rounded down to a whole 5 GiB. When the disk cannot be
measured, mbx uses 20 GiB, 30 GiB, and 20 GiB respectively. An explicit budget
overrides these defaults, and `mbx gc --dry-run` previews the effect of a policy
without deleting anything.

### Keep or evict specific checkouts

`target.keep` lists checkouts whose targets are never collected for age or
size, and whose unused build units are left alone. A kept target is still
removed when its checkout is gone. `target.evict_first` lists checkouts whose
targets go before any other when the managed targets are over budget:

```sh
mbx settings set target.keep '~/src/app'
mbx settings set target.evict_first .claude/worktrees
```

An absolute entry, or one starting with `~`, covers the checkouts at or under
that directory. A relative entry matches wherever its components appear
together in a checkout's path, so `.claude/worktrees` covers the worktrees
coding agents create under `.claude/worktrees` in any repository.

When both lists match a checkout, the entry that names more of its path wins.
With the example above, `~/src/app` is kept and its agent worktrees under
`~/src/app/.claude/worktrees` are evicted first. A tie keeps.

Evict-first targets are collected least recently used first, ahead of the rest.
Kept targets count toward `target.max_size`, so the other checkouts' targets
make room for them.

`mbx settings set` and the environment variables take comma-separated lists:

```sh
mbx settings set target.evict_first .claude/worktrees,scratch
export MBX_TARGET_EVICT_FIRST=.claude/worktrees,scratch
```

### When the cache grows quickly

Several builds at once can write far more than the budgets allow inside one
`gc.interval`: a dozen agents building at the same time can add tens of
gigabytes of targets, incremental state, and store objects in a few minutes.
`gc.max_growth_size` bounds that. Each automatic sweep, and each `mbx gc`,
records how much free space the cache disk has when it finishes, and the same
for a custom `target.root` volume. Once those disks have lost more than
`gc.max_growth_size` since then, the next sweep waits at most five minutes
after the last one instead of `gc.interval`. As on a short disk, it does not
wait for a build to finish: a compilation that misses the cache checks when it
is done and starts collection in the background.

The default is 10% of `gc.max_size`, and at least 5 GiB. A machine that writes
less than that between sweeps is collected once per `gc.interval`, as before.

```toml
[gc]
max_growth_size = "20GiB"  # or "none" to sweep by gc.interval alone
```

This sweep collects to the usual budgets and stops there. Collecting past
them is only for [a disk that runs low](#when-the-disk-runs-low).

The measure is the disks' free space, because nothing else tracks what builds
write without walking the cache. That has three consequences:

- Anything else written to those disks counts too. A large download can bring
  a sweep forward that then finds nothing to collect, at most once per
  `gc.max_growth_size` written and once every five minutes.
- Space freed since the last collection, by you or by another program, hides
  the same amount of growth until the next sweep records the disk again.
  `gc.interval` and `gc.min_free_size` still apply.
- Restored outputs that share their bytes with the store through reflinks or
  hard links take no space, so they are not counted, although they count toward
  the logical budgets.

### When the disk runs low

The [budgets](#budgets-scale-with-the-disk) are shares of the disk's size, so
they do not shrink when something else fills the disk. `gc.min_free_size` sets
how much free space mbx tries to keep: by default 10% of the disk, from 5 GiB
to 50 GiB. A disk smaller than 20 GiB, such as a small cache volume or a tmpfs,
keeps a quarter of its size free instead, because it may never have 5 GiB to
spare: a 4 GiB volume keeps 1 GiB. A size you set yourself is used as written,
and one larger than the disk leaves that disk permanently short. The cache disk
and a custom `target.root` volume are each measured against their own size.

While a disk has less free space than that, collection runs as often as every
five minutes instead of once per `gc.interval`. It does not wait for a build to
finish: a compilation that misses the cache checks the disk when it is done
and starts collection in the background. Collection frees the shortfall from
private state and shared cache data regardless of the budgets:

1. Learned incremental state and generated source trees. Incremental units
   from deleted checkouts go first, with the least recently used units
   first within each group. Units of checkouts that builds are using lose their finished rustc
   sessions, including those used in the last hour.
2. Managed target directories, least recently used first, with
   `target.evict_first` checkouts ahead of the rest and `target.keep` checkouts
   left alone.
3. Shared cache objects on the cache disk, after collecting private state and
   managed targets stops removing anything.

Running commands' state and explicitly kept targets stay. A program started
directly from `target/` without mbx does not keep its target directory here.
The shared action
store can go below `gc.max_size` when the cache disk is short, because keeping the build machine usable takes
precedence over retaining every shared result.

One kind of shared result also stays: what a CI job is about to save. A job
that sets an [export group](/github-action#closure-bundles-for-action-transports)
exports its results in its post step, and evicting them first would discard
the build it just ran and fail the export with `action result is missing`.
So on a short disk:

- While a build holds the export-group lease, no shared cache object is
  evicted. The build names its results only when it finishes, so until then
  collection cannot tell them from the rest.
- Afterwards, the results that build recorded stay until the group is
  exported, for up to six hours, the longest a GitHub-hosted job can run.
  After that they are evicted like any other result, so a job cancelled before
  its export does not hold the disk for good.

A sweep that could not free the shortfall for either reason says so:

```text
mbx[gc]: kept 5120 shared cache objects (3.2 GiB logical) that export groups recorded in the last 6 hours and have not exported yet
```

If collection cannot check the lease, it keeps the shared objects and reports
that the lease could not be checked. It also keeps them, and says so, when a
result a group recorded is present but cannot be read, as can happen on
Windows while another build is rewriting it; the next sweep tries again.
A build that cannot acquire its lease
warns and continues, but its results are not recorded for grouped export.
On Unix, the filesystem must support locking the export-lock file with the
store users' permissions. For example, on NFS where exclusive locks need
write access, give shared-store users write access to the lock at
`build-receipts/v1/locks/export-runs.lock` beneath the store.
On Windows, mbx prepares the lock when starting a cached build or importing
objects. An existing store already out of space and missing the lock may need
a small amount of space freed before low-disk collection can safely resume.

The store's own `gc.max_size` budget is separate: a store over that budget
still evicts these results, after everything else. Builds with no export
group, which is every build outside such a CI job, are not affected.

If collection cannot free enough, mbx logs a warning and leaves the rest to
you. The next build reports what was removed and why:

```text
mbx[gc]: 3.1 GiB free on the disk holding /home/me/.cache/mbx, under the 25.0 GiB minimum; collecting private state and managed targets past their budgets, then shared cache objects if the cache disk is short
mbx[gc]: removed 4 target directories (18.2 GiB logical, 0 whose checkouts are gone and 4 whose checkouts may still exist); 6.0 GiB logical remain
mbx[gc]: evicted 12 shared cache objects and 3 action results below gc.max_size because the disk was under gc.min_free_size (2.0 GiB logical freed)
```

Restored outputs that share blocks with the store through reflinks or hard
links free less disk than their logical size. Collection therefore repeats each
step while the disk is still short, measuring the disk again before each round
rather than trusting the logical total. A step continues as long as its last
round removed something, even when that round freed no space: removing target
directories whose files the store still links frees nothing on disk, but the
next round reaches other candidates. A step ends when a round removes nothing.
The number of rounds is bounded, so unrelated files filling the disk cannot
make a sweep run forever. Set
`gc.min_free_size` to a size such as `"20GiB"`, or to `"none"` to collect by
the budgets alone.

`mbx gc --dry-run` previews a single pass. It lowers the budgets for learned
incremental state, generated source trees, and managed targets by the
shortfall, but it cannot measure what each removal would free. A real run
measures the disk again as it goes, so it can differ from the preview:

- It may remove fewer target directories when earlier steps already freed
  enough.
- It may remove more learned incremental state, generated source trees, and
  target directories when removals free less disk than their logical size.
- It may evict shared cache objects below `gc.max_size`, which the preview
  leaves out.

### Change or disable the limits {#changing-or-disabling-the-limits}

For one setting covering all managed build data, use `gc.max_total_size` alone:

```toml
[gc]
max_total_size = "50GiB"
```

This replaces disk-scaled component caps with a shared logical-byte budget;
learned incremental state and generated source trees default to a cap of 10%
of the total, at least 10 GiB but never above the total.
Explicit component caps still apply. See
[Single cache budget](/configuration#single-cache-budget) for allocation order,
protected state, and physical-space limitations. The following example instead
sets advanced overrides:

```toml
[target]
max_size = "60GiB"
max_age = "none"   # no age limit; the size budgets and low-disk collection still apply

[gc]
# optional combined budget for targets, learned incremental state, and the action store
max_total_size = "50GiB"
incremental_max_size = "20GiB"
incremental_max_age = "30d"
min_free_size = "20GiB"
```

`"none"` turns off `target.max_size`, `target.max_age`,
`target.max_executable_builds`, `gc.incremental_max_size`, `gc.incremental_max_age`, `gc.max_total_size`,
`gc.max_growth_size`, or `gc.min_free_size`. Invalid sizes and durations are errors, so a typo cannot
disable collection. `gc.max_size` does not accept `"none"`; the action store
is always bounded. To stop creating managed targets, see
[Disable managed targets](#disable-managed-targets).

### Collection is approximate

Object eviction prefers abandoned checkout data, then data that live checkouts
built before, and keeps longest the objects the most recent build of each live
checkout used. That last class comes from the build's own record of what it
compiled or restored, which lives in the cache directory. It holds after the
whole cache directory is saved and restored as an archive, but not after
`mbx cache export` and `mbx cache import`: an exported bundle does not carry
that record, so the class stays empty until the next build that compiles or
restores something. Within each class the objects builds used longest ago go
first. mbx records a use when a build restores an object, at most once a day
per object, so that order is to the day and does not depend on the
filesystem's access-time settings. A poor choice costs a recompile, not correctness.

The action-store budget covers action objects and results. Prediction data,
checkout records, and temporary downloads add overhead.

## Ordinary target directories {#ordinary-target-directories}

mbx does not place every target directory. A build keeps an ordinary one when
`--target-dir`, `CARGO_TARGET_DIR`, or Cargo's `build.target-dir` names it, when
`target.views` is off, when a CI job restored `target/` before the build, and
when an existing `target/` could not be moved to the managed target root.
Cargo removes nothing from such a directory short of `cargo clean`, so it only
grows.

mbx cleans these directories too, with two differences from managed targets.
It removes unused build units and incremental state from inside the directory
and never the directory itself, however old it is. And these directories count
toward no size budget: `target.max_size` weighs managed targets only.

### What is removed and what is not {#ordinary-target-removals}

mbx works only inside profile directories: a directory holding Cargo's
`.cargo-lock`, up to three levels below the target directory, such as
`target/debug`, `target/<triple>/release`, and
`target/rust-analyzer/<triple>/debug`. Within a profile it can remove:

- With Cargo 1.100 or later, a build unit: one `build/<package>/<hash>/`
  directory, with the unit's outputs and fingerprint.
- A crate's incremental state: one `incremental/<crate>-<hash>/` directory.
- With earlier Cargo versions, the `.fingerprint/` directory, and the entries
  of `deps/` and `build/` whose names carry the hash of a unit it listed.
- The leftovers of an earlier mbx cleanup that was interrupted, in directories
  named `.mbx-removing-*`.

Everything else stays: the programs and libraries at the top of a profile,
such as `target/debug/app`; the profile directories themselves; `doc/`,
`package/`, and Cargo's own files at the top of the target directory; and any
file in `deps/` that does not carry a listed unit's hash, such as a library you
copied there. A `build/`, `incremental/`, or `.fingerprint/` directory that is a
link is not followed. A profile inside another Cargo target directory, found
when a target directory also holds checkouts, is left to that directory's own
record.

### Which directories qualify {#ordinary-target-checks}

A directory is touched only while all of this holds, checked again at every
sweep:

- It is a real directory, not a link. A `CARGO_TARGET_DIR` that is a link is
  recorded as the directory it leads to.
- You own it. This is checked on Linux and macOS.
- It holds `CACHEDIR.TAG` or `.rustc_info.json`, files Cargo writes at the top
  of a target directory. A directory made by hand has neither.
- It is not under the managed target root. Directories there are collected as
  managed targets or not at all.
- It does not contain your home directory, the managed target root, or a
  checkout that builds into it. `CARGO_TARGET_DIR=$HOME` fails this check.
- It is on a local filesystem. Cargo takes no lock on NFS, so nothing there
  says that a build is running; a filesystem mbx cannot identify counts as not
  local.

A directory that fails a check is left alone, not removed.

### How mbx learns about a directory {#ordinary-target-records}

Only builds run through mbx tell mbx where an ordinary target directory is.
After a command such as `mbx build` or `mbx test` has built into one, mbx
writes a record of its path and of the checkouts that built into it, the 32
most recent at most. It rewrites the record at most once an hour, sooner when
a checkout the record does not name builds into the directory. A directory
that fails the checks above is not recorded.

Records are files under `plain/v1` in the managed target root, which is
`<cache_dir>/targets` unless `target.root` says otherwise. A directory mbx never
built into has no record and is never cleaned, including one that only plain
`cargo` has built into. When a sweep finds a recorded directory gone, as after
`cargo clean`, it removes the record, and the next mbx build there records it
again.

### When cleanup runs {#ordinary-target-timing}

Ordinary directories are cleaned by the same sweeps as everything else:

- The automatic sweep that starts after a build once `gc.interval` (one hour
  by default) has passed since the last one. See [Collection](#collection).
- The same sweep, as often as every five minutes, once the disk holding the
  cache directory or the managed target root has lost more than
  `gc.max_growth_size` of free space since the last collection. A disk that
  holds only an ordinary target directory is not measured. See
  [When the cache grows quickly](#when-the-cache-grows-quickly).
- A low-disk sweep, as often as every five minutes while the disk holding the
  cache directory or the managed target root has less than `gc.min_free_size`
  free. An ordinary directory is given no extra to give up: it loses only what
  the rules below select, and a running program still protects it. A disk that
  holds only an ordinary target directory does not start a low-disk sweep. See
  [When the disk runs low](#when-the-disk-runs-low).
- `mbx gc`, whenever you run it, whatever `gc.auto` says.

A sweep skips a directory that something is using, and takes up what it skipped
at the next one:

- **A command run through mbx.** Every such command, `mbx test` and `mbx run`
  included, holds a lease on the directory from start to exit. A sweep cannot
  take the lease while a command holds it. The lease is filed under the
  directory's real path, so commands that name it through different links share
  it.
- **A running program.** A binary you start by hand from the directory holds no
  lease, and can still load a library from a unit beside its own. On Linux,
  a sweep skips a directory when any of your processes runs, maps, or has open
  a file in it. On macOS, only the executable a process runs counts. On
  Windows, mbx does not look at processes; the lease and Cargo's lock guard the
  directory, and Windows may also refuse to move a unit that a running program
  holds open. Where the process list cannot be read, as in a container
  without `/proc`, programs are not detected. If looking takes more
  than two seconds, the sweep leaves every ordinary directory alone. Managed
  targets get no such protection in that case.
- **A build.** A build holds Cargo's lock on its profile while it compiles. A
  sweep skips the whole directory while a build holds the lock of any profile
  in it, and otherwise holds every profile's lock while it removes units, so a
  build that starts meanwhile waits and then finds a consistent directory.

### Removal rules {#ordinary-target-rules}

These rules also apply to the build units inside managed targets, which are
described in [Unused build units](#unused-build-units). Time limits include
one more day for access times, explained in
[Access times](#ordinary-target-access-times).

| Rule | A unit is removed when | Default |
| --- | --- | --- |
| Unused | No build has used it for `target.max_age`. | 30 days |
| Replaced | A newer build of the same crate for the same profile, features, target, and compiler exists, and no build has used the older unit for `min(target.max_age, 7 days)`. | 7 days |
| Extra executable build | It is a test binary, example, benchmark, or program that is not among the `target.max_executable_builds` most recently used builds of that executable, and no build has used it for one day. | keep 1 build |
| Compiler gone | The compiler that built it is no longer installed. | one day after a sweep first finds it missing; two days for units where access times are recorded |
| Stale incremental state | A crate's incremental state has not been written for `target.max_age`. | 30 days |

The unit-by-unit rules need Cargo 1.100 or later. With an earlier Cargo, mbx
removes the whole layout at once, once no build has used any of it for
`target.max_age`, or once every compiler that built it is gone. Libraries,
build scripts, and `cargo check` output are never an extra executable build.
A unit is replaced only by a unit that arrived after the older one's last use,
so a lockfile that holds two versions of a crate, or a checkout that alternates
between two feature sets, keeps both.

Incremental state also goes sooner when the same compiler has written more
states for crates of one name than the units that remain would compile, a newer
state has been written since, and the older ones have not been written for
`min(target.max_age, 7 days)`.

Removing a unit costs one compilation, or a restore from the cache, the next
time a build needs it.

#### Access times {#ordinary-target-access-times}

mbx judges when a unit was last used by the access time of its fingerprint,
because Cargo reads it on every build. Linux's default `relatime` refreshes an
access time at most once a day, so each age-based limit above (unused, replaced,
extra executable, and stale incremental state) is a day longer than its
setting: a unit unused for `target.max_age` is removed at 31 days by
default.

Before it removes anything, a sweep checks whether the directory's filesystem
records access times. On a filesystem mounted `noatime` it does not, and the
unused, replaced, and extra-executable rules are skipped there, since a unit's
last use would be only its build time. The rules that go by a last write
still run: stale incremental state, the earlier removal of surplus incremental
state, and compiler gone. `mbx doctor` reports access times for the managed
target root only.

#### When a compiler is gone {#ordinary-target-compilers}

A unit can only be used by the compiler that built it. When that compiler is
gone, as the previous stable is after `rustup update`, mbx removes what it
built without waiting for `target.max_age`. Getting this wrong would empty a
directory, so a compiler counts as gone only when all of this holds:

- An earlier sweep found it installed. mbx looks at the toolchains under
  both `RUSTUP_HOME` and `~/.rustup`, the compiler `RUSTC` names when it is an
  absolute path, and `rustc` on `PATH`. A compiler mbx never saw is never
  judged.
- Every path where a sweep ever found it now holds another version or no
  toolchain. A path that cannot be checked, such as a volume that is not
  mounted, leaves the compiler unjudged.
- A sweep first found it missing at least one day ago, and no sweep has found
  it since. Reinstalling a toolchain within the day removes nothing.

The first sweep that finds the compiler missing only starts the wait. Its
incremental state goes a day after that sweep, and a unit goes one more day
later where access times are recorded, for the reason above. A unit whose
compiler mbx cannot identify from its files is left to the other rules.
`mbx gc --dry-run` records nothing, so it cannot start the wait, and lists these
units only after a real sweep has found the compiler missing.

A unit used after its compiler went missing is kept. A target directory shared
with a container or another machine can still be built there by a Rust version
this machine no longer has, and mbx cannot see that machine's compilers. So a
build that uses a unit, or writes its incremental state, after the sweep first
noticed the compiler missing counts as proof that the compiler still exists
somewhere, and the unit is left to the age rules. Without access times a unit's
last use is its last write, so only a rebuild shows that the compiler is still
in use.

### Preview what a sweep would remove {#ordinary-target-preview}

`mbx gc --dry-run` runs the sweep without removing anything. Like a real
sweep, it writes one temporary file in each directory and deletes it again, to
learn whether the filesystem records access times:

```sh
mbx gc --dry-run
```

Units from ordinary directories are counted with those from managed targets, in
one line:

```text
would remove 214 unused build units from live target directories (6.3 GiB logical)
```

The preview does not name the directories. It takes no Cargo locks, so it can
list a unit a running build is using, which a real run keeps; it asks only
whether a command holds the directory's lease. `mbx gc --dry-run --json`
reports the same count as `targets.removed_units`.

### Protect an ordinary target directory or turn cleanup off {#ordinary-target-opt-out}

There is no single switch for ordinary directories. Collection settings are
read from the global configuration file and the environment, not from a
checkout's `.mbx.toml`; see [Workspace policy](/configuration#workspace-policy).
These are the three ways, from narrowest to broadest.

**Keep one directory.** List it, or a checkout that builds into it, in
`target.keep`:

```toml
[target]
keep = ["/data/shared-target", "~/src/app"]
```

```sh
mbx settings set target.keep '/data/shared-target,~/src/app'
export MBX_TARGET_KEEP='/data/shared-target,~/src/app'
```

Entries match as described in
[Keep or evict specific checkouts](#keep-or-evict-specific-checkouts): an
absolute or `~` entry covers the path and everything under it, and a relative
one matches wherever its components appear together. A sweep skips the
directory entirely, whether it runs automatically, for a low disk, or from
`mbx gc`. For one checkout, an entry in `target.evict_first` that reaches
deeper into its path than the `target.keep` entry wins, and a tie keeps. One
checkout that is kept keeps the directory. mbx still records the directory.

The entry is checked against every checkout in the directory's record,
including ones that are missing. A checkout on a volume that is not mounted is
missing too, and its entry keeps protecting the directory until the volume
returns. A checkout you deleted keeps protecting the directory for as long as the
entry is in the configuration. Remove the entry to let the directory be cleaned.
The entry has to be in place before a later build in the directory drops the
missing checkout from the record, which it does for a checkout the entry does
not name.

**Turn off the age and executable limits.** Set both to `"none"`:

```toml
[target]
max_age = "none"
max_executable_builds = "none"
```

```sh
export MBX_TARGET_MAX_AGE=none
export MBX_TARGET_MAX_EXECUTABLE_BUILDS=none
```

With both off, no sweep removes anything from an ordinary directory, and the
compiler-gone rule goes with them, since a sweep without limits does not look
at units. Stale incremental state, `.mbx-removing-*` leftovers, and the records
of directories that are gone stay as they are. This stops `mbx gc` and low-disk
sweeps as well. Setting only one leaves the rest running: `max_age = "none"`
alone still removes extra executable builds and units, and incremental state,
whose compiler is gone, but no longer removes unused or replaced units or stale
incremental state; `max_executable_builds = "none"` alone leaves the age-based
rules. These two settings are not specific to ordinary directories. With both off, managed
targets also keep their build units and are no longer removed for age. They
are still removed when their checkout is gone, when they exceed
`target.max_size`, and when the disk runs low.

**Stop automatic sweeps.** Set `gc.auto` to false:

```toml
[gc]
auto = false
```

```sh
export MBX_GC_AUTO=0
```

This stops the sweeps that start after a build, low-disk sweeps included. It
does not stop `mbx gc`, which still cleans ordinary directories under the rules
above, and it does not stop records or leases. It also stops automatic
collection of the cache and managed targets, so use it only when you want to
run `mbx gc` yourself.

## Disable managed targets

Set `MBX_TARGET_VIEWS=0` for one command, or stop creating managed targets from
then on:

```sh
mbx settings set target.views false
```

Turning managed targets off does not delete a target directory mbx already
manages. The existing `target` link continues to work, and builds that mbx
runs through it still count as use. The directory stays under the usual
[collection rules](#collection): mbx removes it when its checkout is gone, when
it goes unused for `target.max_age`, when the managed targets together exceed
`target.max_size`, or when the disk runs low.

To remove existing managed targets now, use the commands in
[Inspect and clean up](#inspect-and-clean-up).

## Collection byte counts

Collection reports **logical bytes**, based on file lengths. Learned
incremental state counts each distinct file inode once across all checkouts,
including hard-linked sessions seeded by older mbx versions. Removing a unit only counts shared
bytes as removed when their last reference in the incremental cache is gone,
and removing a rustc session from a checkout a build is using counts only the
files whose last link it removed. `mbx gc --json` reports those sessions as
`removed_sessions` from `session_units` units, and units of such checkouts
kept because they were used in the last hour as `kept_hot_units`. The
`removed_bytes` and `remaining_bytes` fields in `mbx gc --json` use this measure;
`byte_accounting: "logical"` identifies it explicitly. The lifetime `savings`
object in `mbx stats --json` also carries that marker. Lifetime savings totals
and cleanup messages use the same measure. Existing `freed_*_bytes` fields in
the saved lifetime tally retain their names for compatibility.

Managed target directories are counted the same way: a file hard linked into
several target directories, as [seeding](#start-new-checkouts-from-existing-units)
does for read-only outputs, counts once in `mbx cache stats` and against
`target.max_size`. Removing one of those directories frees the shared file
only when the last directory linking it goes, so a budget sweep weighs each
directory by what removing it would actually free. Each file is credited once
it is deleted; a directory whose deletion fails partway keeps what survived in
the remaining total.

Physical disk space released can differ. Reflinks and hard links may leave data
referenced by another file; sparse files may occupy fewer blocks than their
length. Filesystem snapshots and delayed allocation also affect reclamation.
Apart from the one figure below, these counters do not estimate physical space
released.

`mbx gc --json` also reports `targets.released_bytes`, the part of the removed
target bytes whose files had no link left anywhere else, which the disk got
back. A restored output hard linked to its shared cache object is removed from
the target but stays on disk, so it counts as removed and not as released. The
text report adds the released figure when it differs from the logical one:

```text
mbx[gc]: removed 2 target directories (4.0 GiB logical, 1 whose checkout is gone and 1 whose checkout may still exist); 1.0 GiB logical remain, 1.5 GiB released on disk
```

When a collection also removes build units from live target directories, the
figure covers both, so it gets a line of its own beside the total:

```text
mbx[gc]: 1.5 GiB of the 4.2 GiB logical removed was released on disk
```

Reflinks and clones share blocks without sharing a file, and no filesystem
interface reports that, so they count as released in full. On APFS and ReFS,
where restores clone rather than hard link, the two figures usually agree.
