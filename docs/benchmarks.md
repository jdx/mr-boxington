---
description: Compare mbx with Cargo, kache, and rust-cache on pinned Rust projects, locally and on fresh CI runners, with documented trials and limitations.
---
# Benchmarks

<script setup>
import { data as aube } from './.vitepress/aube-benchmarks.data'
import { data as ci } from './.vitepress/ci-benchmarks.data'
</script>

These benchmarks compare mbx with plain Cargo and
[kache](https://github.com/kunobi-ninja/kache) on two pinned Rust projects,
built with `cargo build --locked`. hk shows a change to one application crate;
aube shows changes propagating through a workspace. Published results come
from GitHub Actions. A tool is labeled fastest only when its lead exceeds the
observed variation between trials.

Those scenarios run inside one job. [CI caches on fresh runners](#ci-caches)
compares the cache actions a project chooses between, including
[`Swatinem/rust-cache`](https://github.com/Swatinem/rust-cache), across
separate jobs on GitHub-hosted runners, for those two projects and
[jdx/mise](https://github.com/jdx/mise).

## hk: one application crate changes

[jdx/hk](https://github.com/jdx/hk) is a mid-size Rust CLI with C dependencies.
Its next-commit build recompiles one crate while restoring its dependencies.
This is the workload featured in the landing-page showreel.

<BenchmarkResults />

## aube: changes propagate through a workspace

[jdx/aube](https://github.com/jdx/aube) is a 15-crate Rust workspace with C
dependencies. Its next commit changes two libraries and rebuilds their
dependents, exposing the work that whole-compilation caching cannot reuse.

<BenchmarkResults :results="aube" prefix="aube-" />

Below each project's charts, a line names the mbx version, Rust version, and
CI run that produced its results. Historical runs can use different mbx
releases, so compare tools within one project's run. A refresh measures both
projects with the same mbx release.

## CI caches on fresh runners {#ci-caches}

The scenarios above run inside one job on one machine. A CI cache does its
work between jobs: one job saves an archive, and a later job on another
machine restores it. These results compare the setups a project chooses
between on GitHub Actions:

| Row | Setup |
| --- | --- |
| Cargo | No cache, then `cargo build --locked` |
| rust-cache | [`Swatinem/rust-cache`](https://github.com/Swatinem/rust-cache), then `cargo build --locked` |
| kache | [`kunobi-ninja/kache-action`](https://github.com/kunobi-ninja/kache-action), then `cargo build --locked` |
| mbx | [`jdx/mr-boxington-action`](/github-action), then `mbx build --locked` |

Every action runs with its defaults. For each row, one job builds the parent
commit and saves the cache. Five jobs then build that same commit and five
build the next one, each on a fresh GitHub-hosted runner that restores the
saved cache. The time shown is the cache step, `cargo fetch`, and the build.
[Fresh runner with a saved cache](#fresh-runner) describes the method.

### hk {#ci-hk}

<BenchmarkResults :results="ci.hk" prefix="hk-" ci />

hk is a short build, and mbx and rust-cache finish within a few seconds of
each other. mbx's median is lower in both cases, by about 7 s with no change
and 5 s after the commit, but its own jobs varied by more than that, so
neither card names a winner. The two tools spend the time differently.

- hk's build script watches a file the repository does not contain, so Cargo
  runs the script again and compiles hk's own crate in every job, under every
  tool.
- rust-cache leaves workspace crates out of what it saves, so that compile
  starts from nothing and its builds take 9 to 13 s.
- mbx's cache carries the crate's incremental state, and its builds take 3 to
  5 s. Its cache entry is the largest of the three, and its cache step the
  longest: 6 to 15 s, against 5 to 10 s for rust-cache.
- kache answered all but two or three of its compiler calls from its cache in
  eight of its ten jobs. The calls it missed are build-script runs, which
  [an earlier measurement](https://github.com/jdx/mr-boxington/pull/1086)
  of the same commits traced to `libgit2-sys` and `aws-lc-sys` compiling
  their C code again, and after the commit hk's own crate. Its report puts
  those misses at 22 to 39 s of compile work and its own overhead on the hits
  at 22 to 40 s per job. In the other two jobs it answered 351 of 926, which
  [kache's low-hit jobs](#kache-low-hit-jobs) describes.

### aube {#ci-aube}

<BenchmarkResults :results="ci.aube" prefix="aube-" ci />

aube is a 15-crate workspace, and what each tool does with those crates
decides its row.

- rust-cache restores the dependencies in 8 to 14 s and Cargo then compiles
  all 15 workspace crates in every job, which takes 31 to 48 s whether or not
  anything changed.
- mbx restores the workspace crates too. With no change Cargo compiles nothing
  and the build takes under half a second, so the row is almost entirely the
  cache step: 10 to 27 s for an entry more than twice the size of
  rust-cache's. After the commit it compiles the four crates the change
  reaches, in 13 to 18 s, and its cache step takes 19 to 28 s.
- kache answered 951 of 964 compiler calls from its cache in nine of its ten
  jobs. Its report puts the calls it missed, build scripts and the `aube`
  binary crate among them, at 43 s to about a minute of compile work. The
  tenth job, after the commit, answered 567 of 964, one of
  [kache's low-hit jobs](#kache-low-hit-jobs).

### mise {#ci-mise}

<BenchmarkResults :results="ci.mise" prefix="mise-" ci />

[jdx/mise](https://github.com/jdx/mise) is a large CLI with 21 workspace
packages, and its own crate is the longest compile in the build. The next
commit changes one file in that crate.

- rust-cache restores the dependencies in 18 to 40 s, and Cargo compiles the
  21 workspace packages in every job, which takes 168 to 282 s.
- mbx restores the workspace packages and mise's incremental state. With no
  change Cargo compiles nothing, the build takes about a second, and the row
  is the 24 to 39 s cache step. After the commit Cargo compiles mise itself,
  in 20 to 33 s, after a cache step of 36 to 52 s.
- kache answered 1,665 of 1,678 compiler calls from its cache in three of its
  ten jobs. The calls it missed include mise's library and binary in every
  job, changed or not, which its report puts at about two minutes and under a
  minute of compiling. The other seven jobs answered 1,270 of 1,678, so this
  card's kache medians are [low-hit jobs](#kache-low-hit-jobs).
- mbx pays for its restores elsewhere. Its entry is 3.1 GB, against 1.3 GB
  for rust-cache and 1.6 GB for kache, and its first build, with nothing to
  restore, took 507 s against 428 s and 407 s. Those are one job each on
  different hardware, timed like every row (restore, `cargo fetch`, and
  build), and plain Cargo's ten jobs with no cache, timed the same way,
  ranged from 384 to 579 s.

### kache's low-hit jobs {#kache-low-hit-jobs}

Ten of kache's 30 jobs answered far fewer compiler calls from its cache than
the rest: two on hk, one on aube, and seven on mise. Each of them ran on a
different cloud from the job that saved kache's cache. On hk and aube that
job ran on a GitHub runner hosted on Azure, and the low-hit jobs are the
ones that landed on AWS (an Intel Xeon 6975P-C with its root disk on
`/dev/mapper/cow-root`). On mise the saving job landed on AWS, and the
low-hit jobs are the seven that ran on Azure. Every kache job that ran on the
other cloud did this, and no job on the same cloud did.

kache's report for those jobs lists C files of `aws-lc-sys`, and on hk of
`libgit2-sys`, among its misses. In the other jobs they are hits, and the
Rust compiles hit on both clouds. A probe of 24 runners on the same image
found the same C compiler binary, packages, preprocessed system headers, and
resolved compiler flags on both clouds, so which part of kache's key differs
is unknown. rust-cache and mbx jobs that changed cloud behaved as elsewhere.

The ten jobs are counted. Nine of them took longer than every job that hit
normally on the same card; the tenth, on aube's next commit, took 79.5 s
against 67.9 to 90.6 s for the other four. Each affected card says what
kache's median is without them: 35.8 s over three jobs against
49.4 s on hk with no change, 74.4 s against 77.3 s on aube's next commit, and
on mise 240.2 s over one job against 287.2 s with no change and 233.9 s over
two jobs against 294.1 s after the commit.

### Saving the cache {#ci-saving}

Saving is not part of the time shown. In the one job per tool that saved, the
save step took about 8 s for rust-cache, 5 s for kache, and 11 s for mbx on
hk; 8 s, 13 s, and 23 s on aube; and 19 s, 21 s, and 90 s on mise.

Each of these is a single job, and the runner it lands on can move it more
than the tools differ. A later run saved the same mise tree with the same mbx
save code in 51 s on another runner type, against the 90 s above. Archiving
and uploading the cache, which is most of the step, accounted for 32 s of that
difference.

## Read the results {#reading-the-cards}

Each scenario has three independent trials per tool. A trial starts with a
fresh clone and empty store, then performs the scenario's warm-up and measured
builds. The bar shows the median; the whisker spans the fastest and slowest
trial. A tool is marked fastest only when its lead exceeds both tools' trial
ranges. Otherwise, the card reports no clear winner.

The [CI cache](#ci-caches) cards follow the same rules with five jobs per tool
in place of three trials. Under each tool they also split the time into the
cache step, `cargo fetch`, and the build.

The Cargo row means different things in different scenarios, so the card tags it.
In the new-worktree and commit scenarios it is the uncached baseline: the cold
build a fresh checkout or CI runner does without a cache. In the edit scenario
it is the incremental rebuild the caches have to keep up with. The warm
scenario has no Cargo row, because with an empty `target/` Cargo would repeat
the build that warmed the store. The six-parallel-jobs scenario has no Cargo
row either, because every row there runs mbx.

## The scenarios

### Warm build

A first build warms the store, then `target/` is wiped and the same commit
builds again. This is a runner restoring its cache and building something it
has already seen.

### New worktree

A build at one commit warms the local store. Then the same commit builds in a
new Git worktree with no target directory of its own. Each tool uses its
default target placement, and the benchmark harness does not copy the first
worktree's target directory. The scenario tests reuse across checkout paths,
including dependency target seeding when the tool and Cargo support it. Cargo's
cold build provides the uncached baseline.
[Start new checkouts from existing units](/managed-targets#start-new-checkouts-from-existing-units)
describes how mbx seeds a new checkout.

Results published before this scenario was added do not include it, so a
project whose current run predates it has no worktree card. The line under
each project's charts names the run that produced its cards.

### Next commit

The store is warmed at one commit and the build runs at the next. hk's next
commit changes its application crate. For aube, the next commit changes two
library crates, so they and the workspace crates that depend on them compile
again while the rest of the graph is restored. Cargo's row is a cold build,
since with an empty `target/` that is all it can do.

### Local edit

A full build runs first. Then one line changes in hk's `src/main.rs` or in
aube's `aube-util`, which most of aube's workspace depends on, and the project
rebuilds in the same `target/` with `CARGO_INCREMENTAL=1`. mbx overrides that,
as it does by default, and uses learned incremental reuse instead. This measures
the edit/build loop, including cache bookkeeping and incremental compilation.
Two details make the comparison useful:

- The harness unsets `CI` for every tool. mbx switches
  [learned incremental reuse](/incremental#learned-incremental-reuse) off in
  CI because fresh runners have no earlier edit state to reuse.
- The first edit establishes incremental state; the second supplies the
  headline timing. Cargo's full build already wrote its incremental state,
  while the mbx measured here, 2.0.0, built an edited crate's learned
  incremental state on the first edit and reused it afterwards. The card also
  shows what that first edit cost. mbx now writes that state
  [during the full build](/incremental#state-from-the-first-build), so these
  first-edit figures are out of date until the benchmark is run again.

### Six parallel jobs

Six overlapping Rust CI jobs from an empty store: default and
all-targets/all-features variants of `cargo check`, Clippy, and test
compilation. Every row runs mbx; this scenario compares mbx with itself and
has no Cargo or kache row. The sequential row runs the jobs in turn in one
`target/` with the scheduler on. The two parallel rows give each job its own
`target/`, as separate CI steps would, and differ only in whether the
[machine-wide scheduler](/scheduling#machine-wide-compile-scheduling) is on.

Cargo bounds the compilers it starts itself and knows nothing about the Cargo
process beside it; the scheduler gives every process one pool of permits and
holds identical compilations until the first finishes. Peak compilers and
lowest free memory show whether a faster batch shared the machine or
oversubscribed it.

### Fresh runner with a saved cache {#fresh-runner}

This is the scenario behind [CI caches on fresh runners](#ci-caches). Every
job is a real job on a GitHub-hosted `ubuntu-26.04` runner, with the project
checked out at the workspace root as its own workflow would have it:

1. One job per tool builds the parent commit with nothing to restore, and the
   tool's action saves its cache when the job ends.
2. Five jobs per tool build the parent commit again, and five build the next
   commit. Each starts on a fresh runner, installs the same Rust toolchain,
   runs the tool's action, and builds.

The time shown is the action's step, `cargo fetch --locked`, and the build.
The action's step covers installing the tool, downloading the cache entry,
and unpacking it. `cargo fetch` then downloads or unpacks whatever dependency
sources that step did not bring back. Plain Cargo has no action step, so
its row is the fetch and the build. For hk and aube the commits are the pair the
[next commit](#next-commit) scenario uses. [jdx/mise](https://github.com/jdx/mise)
is measured only here, on a commit and the one that follows it.

## Fairness controls {#keeping-it-fair}

- The registry is fetched once, before any timed build, so no timed build
  includes crate downloads.
- Every trial starts from a fresh clone, an empty store, and a new `target/`.
  Nothing carries over between tools or between runs.
- Like your own build, the harness uses whichever Rust toolchain the runner
  provides. The `toolchain` field in each results file records which release
  produced the numbers. Every trial in a run uses that one compiler, so the
  tools are compared fairly against each other. A Rust upgrade between runs
  changes every cache key at once, which reads as a cache that stopped
  working. Check that field before treating a drop across runs as
  a regression.
- The harness sets `CARGO_INCREMENTAL=0`, as CI does, in every scenario except
  the edit scenario. It clears any inherited `RUSTC_WRAPPER` or
  `RUSTC_WORKSPACE_WRAPPER`, and the run fails if the Cargo baseline turns out
  to run under mbx, for example through the Cargo shim `mbx setup` installs.
- Both caches run local-only, since a remote would measure the network. The
  harness runs kache with `KACHE_LOCAL_ONLY=1`. It does not clear an mbx
  remote cache; published results are local-only because the CI runner that
  produces them configures none.
- The harness rejects a run that does not exercise the intended cache
  behavior. A run fails when:
  - a warm build restored nothing, or ran no faster than the build that
    seeded it
  - mbx wrote no build report (`MBX_STATS_REPORT`) for a new-worktree build
  - an edit rebuild compiled nothing
  - the scheduled contention batch went past its permits, or the unscheduled
    one never did

### On fresh runners {#keeping-ci-fair}

The [fresh-runner](#fresh-runner) jobs have controls of their own:

- Each action is pinned to the commit of the release its documentation points
  at, and runs with its defaults. The harness sets only what a benchmark
  needs: a name for the run's cache entries so that nothing older is restored,
  no saving from the measured jobs, permission for the mbx job that saves to
  do so outside a push to the default branch, and no pull request comment
  from kache's action.
- Every job installs the same Rust toolchain before its cache step, because
  all three caches are keyed on the compiler.
- Nothing sets `CARGO_INCREMENTAL`. Each tool applies its own default.
- The `cargo fetch` step between the cache step and the build counts in
  every row, because the caches leave it different amounts of work. Cargo and
  kache download the dependencies' sources there. rust-cache restores the
  downloaded archives, and Cargo unpacks them there: a median of 2 to 7 s,
  depending on the project. Under mbx the step's median was 0.2 to 2.7 s.
- A job that ran on a different runner image from the job that saved its
  cache is left out, for every row that restores anything. A cache is keyed
  on what its image ships, so such a job measures an image rollout, not the
  tool. The card says how many jobs were counted.
- The run fails if a cell keeps fewer than three jobs, or if a job restored
  nothing on the image that saved its cache. For rust-cache and mbx that
  means Cargo compiled nearly everything. Cargo compiles every package under
  kache either way, so a kache job is judged by kache's own report, and a job
  whose report is missing or shows no hits fails the run.
- Rows run one after another, minutes apart, on whatever hardware GitHub
  assigns. The line under each project's cards counts the CPU models and
  disks.

## Run the benchmarks yourself {#running-it-yourself}

```sh
mise run bench
```

That builds mbx, clones aube, and runs the warm, new-worktree, commit, and
edit scenarios once each. kache is included when it is on `PATH` and noted as
skipped otherwise.

The harness does not turn off an mbx remote cache, so with one configured the
mbx rows include network restores. Set `MBX_REMOTE_URL` to an empty value for
the run; it overrides `remote.url` in your
[configuration file](/configuration):

```sh
MBX_REMOTE_URL= mise run bench
```

`mise run bench:refresh` runs CI's full measurement against the mbx built from
your checkout: both projects across every scenario, three trials each, written
to `benchmarks/results.json` (hk) and `benchmarks/results-aube.json` (aube).

CI runs the same harness against the latest release instead. The
[bench-refresh workflow](https://github.com/jdx/mr-boxington/actions/workflows/bench-refresh.yml)
checks weekly and reruns when the recorded mbx version differs from the latest
release. It measures that released version and opens a pull request with the
results. On `main`, a manual run with `force` also opens or updates that PR,
even when the recorded version already matches. Set `dry_run` to measure
without proposing an update, or `source` to measure the selected source ref
instead of the latest release; `source` implies `dry_run`.

The fresh-runner comparison needs real CI jobs, so it has no local command.
The
[bench-ci-caches workflow](https://github.com/jdx/mr-boxington/actions/workflows/bench-ci-caches.yml)
measures one project per run and uploads its results file.
[`benchmarks/README.md`](https://github.com/jdx/mr-boxington/tree/main/benchmarks#ci-cache-actions)
describes how to run it and how its results are checked.

## What this does not measure

These results describe the pinned workloads. A project with a different
dependency shape, such as heavy proc macros, a large C component, or many
small leaf crates, will see different ratios. Three trials, or five jobs,
expose some variation; their ranges are not confidence intervals, and a
“fastest” label is a display heuristic, not a statistical significance test.
The benchmark is Linux-only, and [Caching limits](/limits) covers what changes
on macOS and Windows.

The fresh-runner comparison covers one build command per project on
GitHub-hosted x86-64 Linux runners, with each action's GitHub Actions cache
backend. It does not measure a job that runs tests or Clippy, a cache many
commits old, the tools' S3 or cache-server backends, self-hosted runners, or
what each cache costs to save at the end of a job.

Instruction-counted measurements of mbx's own startup path, and cold and warm
correctness runs against this workspace, live in
[`benchmarks/`](https://github.com/jdx/mr-boxington/tree/main/benchmarks).
