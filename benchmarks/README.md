# Performance and correctness measurements

Use the benchmark that matches the question you are investigating. Run these
commands from the repository root after `mise install`.

| Question | Tool or task | Output |
| --- | --- | --- |
| Did mbx startup get more expensive? | `mise run perf` | Instruction counts and wall time from `tak` |
| How does mbx compare on a real project? | `mise run bench` | One trial of warm, second-worktree, commit, and edit scenarios |
| How are the website's results refreshed? | `mise run bench:refresh` | Three trials of every scenario for hk and aube |
| How does mbx compare with other CI cache actions? | [`bench-ci-caches` workflow](../.github/workflows/bench-ci-caches.yml) | Restore plus build on fresh GitHub-hosted runners |
| Are cached builds correct in this workspace? | `measure_builds.py --verify` | Versioned reports, logs, and verification results |

## Startup cost

[`tak.toml`](../tak.toml) measures a no-op process-startup control and the
hermetic `mbx --help` path. `tak` gates deterministic instruction counts and
reports wall time without treating noisy shared-runner timing as a hard gate.

```sh
mise run perf
mise run perf:record
```

Both tasks build the benchmark subject first. `perf:record` appends results to
local `refs/notes/tak` history. CI compares against shared history when a
baseline exists; an initial run seeds that history.

## C/C++ input hashing

```sh
cargo bench --locked -p mbx-cache-core --bench file_digest
```

This microbenchmark compares content-only hashing with hashing plus the
C/C++ timestamp-macro scan on 4 KiB, 64 KiB, and 4 MiB synthetic headers.
The headers include underscore-heavy identifiers but no timestamp macros.
It checks that both paths return the same digest and reports the median and
range of seven 150 ms samples. Files stay warm in the OS cache, and each
iteration includes opening and reading the file. Compare both revisions on
the same idle machine; these timings do not measure total build time.

## Assembler input scanning

`cargo bench --locked -p mbx-cache-cc --bench assembler_scan` measures the
safety scan for assembler-time include directives on preprocessed assembly.
It uses synthetic 4 KiB, 64 KiB, and 4 MiB inputs with ordinary instructions
and labels, plus a dot-heavy case. Each result reports the median and range
of seven 150 ms samples, including file opening and reading from a warm OS
cache. Run both revisions on the same idle machine; this measures scanning
cost, not whole-build time.

## Cold, warm, and verified builds

`measure_builds.py` builds this workspace with a cold target, recreates the same
target, and builds from the warmed local cache. Add `--verify` for a third
fresh-target build with `MBX_VERIFY=1`; it fails unless at least one result was
qualified with zero divergences.

```sh
mise run build
python3 benchmarks/measure_builds.py \
  --mbx target/mbx-bootstrap/mbx \
  --workspace . \
  --output target/build-measurements \
  --verify
```

The fixed target path is intentional. Compiler artifacts can embed source
paths, so changing the path would test the documented cross-checkout byte
differences as well as correctness.

The script writes versioned JSON and Markdown summaries, mbx statistics, and
build logs. Large target and cache working trees are temporary. CI uploads the
reports and a `tak history` snapshot; trusted main-branch runs publish the
performance series to `refs/notes/tak`.

## Real-world comparison

`real_world.py` clones a pinned commit of [jdx/aube](https://github.com/jdx/aube)
and compares plain Cargo, mbx, and kache. kache is included when it is on `PATH` and
reported as skipped otherwise. `--subject hk` runs the same scenarios on
[jdx/hk](https://github.com/jdx/hk), the single application crate workload
featured in the showreel.

```sh
mise run bench
mise run bench:refresh
```

The scenarios measure a warm store with a fresh target in the same checkout,
the first build in a second worktree, the next commit, an in-place source edit,
and six overlapping check, Clippy, and test-compilation jobs. The edit scenario
runs with `CI` unset and times the second edit, after each tool has established
its incremental state. The first edit's cost is also reported. Parallel jobs
receive separate targets so Cargo's target lock does not serialize them.

The second-worktree cell builds one commit in a clone, then builds the same
commit in its new Git worktree with the same local store and Cargo home. All
tools use their default target placement, so target seeding is eligible when
the toolchain supports it. The timed build reports mbx hits, misses, loaded
predictions, compiler work, and output materialization. No earlier target
directory is copied into the worktree by the harness. Cargo's cold build is
the uncached baseline.

Each trial starts from a fresh clone and empty store. The registry is fetched
outside timed builds, the toolchain selection is recorded, inherited wrappers
are cleared, and caches run locally. Cargo and kache invoke rustup's Cargo
binary directly when rustup is available, or the Cargo on PATH for a system
Rust installation. The control rows disable mbx, and validity checks reject
runs that did not exercise the intended behavior,
such as a warm build with no restores or a Cargo baseline that accidentally
used an mbx shim. Contention checks verify the permit limit was exercised;
wall-time ordering remains a reported result.

Refreshes measure both projects and write `results.json` for hk and
`results-aube.json` for aube. Each file retains its own versions and CI
provenance; the showreel reads the hk result.

The website shows the median and the full range of three trials. It marks a
tool fastest only when its lead exceeds either tool's range. See the
[benchmark guide](../docs/benchmarks.md) for scenario definitions and limits.

The [refresh workflow](../.github/workflows/bench-refresh.yml) checks weekly,
reruns when the recorded mbx version differs from the latest release, measures
that release, and opens a pull request with updated data. A manual `force` run
on `main` also opens or updates that PR. Manual `dry_run` and `source` runs
produce reports without proposing an update; `source` measures the selected
source ref instead of the latest release. Do not hand-edit timings to match an
expected result.

`refresh_report.py` writes that pull request's description. It compares the
refreshed mbx rows with the published ones and lists what needs a look first: a
row that slowed by more than 15% with no overlap between the two runs' trials,
a scenario that gained cache misses, and a tool that newly beat mbx in every
trial. Where a scenario has a raw cargo row, cargo's change between the same
two runs is shown beside the mbx row, so a slower runner is not read as a
slower mbx. The warm scenario has no cargo row and so no control. The
contention batch uses its unscheduled run, which is still mbx and shares any
cost mbx adds to a cold build.
When a project has nothing published, or its published file cannot be read, the
description says that nothing was compared instead of reporting no changes.

## CI cache actions

The [`bench-ci-caches` workflow](../.github/workflows/bench-ci-caches.yml)
compares plain Cargo, `Swatinem/rust-cache`, kache through
`kunobi-ninja/kache-action`, and mbx through `jdx/mr-boxington-action`. A
cache action works between jobs, so each row is a set of real jobs on
GitHub-hosted runners: one job builds the parent commit and saves the row's
cache, then five jobs build the same commit and five build the next one, each
on a fresh runner that restores that cache. Every action runs with its
defaults. `ci_caches.py plan` names the commits, which for hk and aube are the
pair `real_world.py` pins, and `ci_caches.py collect` turns the jobs' records
into `results-ci-<subject>.json`.

A row's time is its cache step, the `cargo fetch` step that follows, and its
build. `cargo fetch` downloads or unpacks whatever dependency sources the
cache step did not bring back, so it counts for every row and is reported
beside the other two. A job that ran on a different runner
image from the job that saved its cache is left out too, for every row. The
run fails when a cell keeps fewer than three jobs, or when a job restored
nothing on the image that saved its cache. A kache job is judged by
`kache stats --last-build`, since Cargo compiles every package under kache
either way: a report that is missing, unreadable, or shows no hits fails the
run.

To refresh a project's results, run the workflow from the Actions tab with
that project as `subject`, download the `results-ci-<subject>` artifact, and
commit its JSON file here. To measure a change to the harness before it is
merged, give its pull request the label `bench-ci-caches:<subject>`.

Rows run one after another, and each row's cache entries are deleted when it
is measured, so a run holds at most one row's entries in the repository's
Actions cache storage: about 0.5 GB for hk, 1.4 GB for aube and 3 GB for mise.

The entries are deleted whether or not the row's jobs succeeded, because that
storage is shared with CI. So after a failed job, use "Re-run all jobs".
"Re-run failed jobs" keeps the job that saved the cache and reruns only the
measured job, which then has nothing to restore, and the collector fails the
run for it instead of publishing a cold build as a cached row.

## Comparing two mbx action revisions

Use [cache_defaults.py](cache_defaults.py) to measure the whole job, including
post-job cache uploads. It compares plain Cargo with the two action commits in
[bench-ci-defaults.yml](../.github/workflows/bench-ci-defaults.yml). Both
actions use the same mbx release and Rust toolchain. To compare another change,
update the candidate pin and the Actions lockfile together.
Pin a branch commit only on your own branch: on `main`, use a release or a
commit on the action's `main`, because a temporary branch can be deleted.

Use Python 3.11 or newer and [GitHub CLI 2.97.0](https://github.com/cli/cli/releases/tag/v2.97.0)
or newer. The driver checks for `gh api --allow-escape-sequences` before
dispatching jobs so it can read their logs. Sign in with permission to
dispatch workflows and delete this experiment's caches. From a clean
checkout of the pushed benchmark branch, run

```sh
python3 benchmarks/cache_defaults.py entrepot --ref "$(git branch --show-current)" \
  --output /tmp/entrepot-defaults.json
```

The default is three trials. Use `--trials 1` to check the wiring. Run one
subject at a time because both action revisions use the repository's cache
allowance. The driver waits for each dispatch to finish and deletes only
entries under that trial's random cache generations on that branch. An
interrupted run can leave entries behind. The trial identifier is the last
part of the experiment name printed alongside each run URL.

Each trial uses fresh Ubuntu runners. The cold build saves a target. Two
restore-only builds test a Rust edit and a different dependency graph. A
final build at the original commit can save, so the timing includes any
incremental upload on an unchanged checkout. Each case needs a separate run
because two saving jobs in one dispatch would use the same incremental key.

Guichet and Entrepôt compile workspace tests with `--no-run`. Guichet also
seeds a newer `test-worker` target by building the release Wasm worker. The
dependency case then shows which job supplied the fallback. For hk, aube
and mise, the command is the same `build --locked` used in the published
comparison. These are Rust build measurements. Other workflow steps such
as running the tests and packaging the worker are outside the experiment.

The JSON retains each job URL, runner image, restored key, step times and
compressed cache bytes reported by the actions. Job time runs from runner
start to completion. Each reported difference subtracts the released result
from the candidate in the same trial before taking the median. Check the
individual jobs and images before treating a small difference as a regression.
These results stay separate from the website's restore-plus-build timings.
