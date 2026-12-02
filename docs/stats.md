---
description: Read lifetime compiler savings, pruning totals, and estimated workspace sharing with mbx stats.
---
# Savings and statistics

`mbx stats` shows what sharing builds has saved on this machine and the date
counting began. It prints durations such as `50m 59s` or `2d 4h`.

```sh
mbx stats
mbx stats --json
```

The report combines lifetime savings with a snapshot of the store, its recorded
workspaces, and the [managed target directories](/managed-targets). The
**Store** screen in [`mbx tui`](/tui#screens) shows the same savings and sharing
figures. [`mbx cache stats`](/cli/cache/stats) is the smaller report on the
action store, managed targets, and learned incremental state currently held.

## What the numbers mean

| Figure | Meaning |
| --- | --- |
| Compiler time avoided | Estimated compiler work skipped by cache hits, accumulated across builds. |
| Cache hits | Compilations served from cache since counting began. |
| Compilations | Compilations by outcome: hits, misses, compilations that ran without a cache lookup (`not looked up`), bypasses, and, when verification sampling is on, hits rebuilt to verify them, whether or not the rebuild matched, counted from their own start date. |
| Hit sources | Rustc and other cache hits split into local and remote, counted from their own start date. |
| Compiler CPU avoided | Recorded user and system CPU time of the compilations those hits skipped, split the same way, with how many hits had a recorded value. |
| Pruned by mbx | Cumulative bytes collected from managed targets, learned incremental state, [generated source trees](/limits#out-dir-sharing), and the store, by both automatic sweeps and explicit `mbx gc` runs. The `targets / cache` split counts everything but the store as `targets`. |
| Automatically pruned | Bytes collected by automatic sweeps, counted from a separate start date. |
| Requested removals | Bytes removed by confirmed migrations or explicit workspace removals, kept separate from pruning. |
| Copying avoided | Cumulative output bytes materialized by reflink or hard link rather than copied. |
| With separate caches | Sum of the logical cache bytes each live recorded workspace can reach, counting shared content once for each workspace. |
| Duplication avoided | A conservative lower-bound estimate: the separate-cache sum minus the entire shared store, floored at zero. |

Read these figures with their limits in mind:

- **Compiler time avoided** is not elapsed wall-clock time saved, because
  compilations run in parallel.
- **Pruned by mbx**, **Automatically pruned**, and **Requested removals** are
  logical file sizes, not physical space reclaimed.
- **Copying avoided** is not the disk space saved now: files may later change
  or be deleted.
- **Duplication avoided** understates sharing. The store also holds objects no
  live workspace claims, and mbx subtracts those too.

The sharing estimate counts logical cache bytes, not physical filesystem
blocks, and leaves out target directories. It covers independent workspaces as
well as worktrees. mbx records each checkout it builds, and a recorded
workspace counts as live while its checkout is still on disk and mbx has built
it in the last 30 days. To attribute bytes to workspaces, mbx walks these
checkout records and the cache entries each workspace can reach. The TUI
repeats that walk every 30 seconds while the Store screen is open. On an
active machine, builds can change the store while mbx is reading it.

mbx keeps the lifetime totals in a savings ledger. Dates use UTC. Until the
ledger records anything, the report says `no savings recorded yet`; reading a
report does not start a new ledger. **Automatically pruned** starts counting at
the first ledger update from an mbx version that tracks automatic sweeps
separately, and shows `not tracked yet` until then. Older versions did not
distinguish automatic from explicit collection, so mbx does not guess or
backfill that history.

**Compilations** works the same way: it starts at the first build recorded by
an mbx version that counts outcomes, and shows `not tracked yet` until then.
While an older mbx shares the store, its builds are not added, so the totals
for that period are low.

## Local and remote hits

A hit is **remote** when it is the first use of a result that the build fetched
from the [remote cache](/remote-cache), whether it was prefetched or fetched
when the compilation asked for it. Every other hit is **local**, including
later uses of a fetched result and results that an earlier build or a separate
`mbx prefetch` run downloaded.

CPU time is the user and system time of the `rustc` process tree, measured when
the result was compiled and carried with it, including through the remote
cache, so a hit reports the time the machine that compiled it spent. It is
measured on Linux and macOS, not Windows, and only for `rustc` hits. Results
cached by an older mbx, results compiled on Windows, and C, C++, rustdoc, and
build-script hits add nothing to the total; `cpu_timed_hits` says how many hits
did, so an average does not have to treat the rest as free.

Like compiler wall time, CPU time is an estimate. mbx keeps both with the
prediction for a `rustc` invocation, so a hit that restores an older result of
the same invocation, as after switching branches, can report the times of a
more recent compile of it.

## JSON report

The [versioned JSON report](/stability#json-output-is-versioned) includes
`version`, `store`, `savings`, `cache`, and `sharing`. Sizes are integer
bytes, durations are nanoseconds, and times are Unix timestamps in seconds; an
unknown start time is `null`. Its field names identify estimates and
cumulative counters. JSON never contains quips.

Once outcomes are counted, `savings.compilations` holds the raw totals:
`since_unix_secs`, `hits`, `misses`, `unconsulted`, `bypasses`,
`verifications`, `incremental`, and `compiler_ns` with compiler time for
`miss`, `unconsulted`, `bypass`, and `verification`. `incremental` counts
compilations that kept [private incremental state](/incremental); each is also
counted under its outcome. As in each build's own summary, these totals
include the build-script runs mbx caches, not only compiler invocations, and a
build script's run time counts as compiler time. mbx does not compute a hit
rate, because which
outcomes belong in the denominator depends on the question. For example,
`hits / (hits + misses)` compares hits with misses, and leaves out
verifications, bypasses, and compilations that made no lookup.

`savings.hit_sources` holds running totals kept in the savings ledger, so
computing it needs no cache scan. The rest of the report still walks the store,
targets, and checkout records, so allow for that when sampling often. The
object appears once a build records a hit:

```json
{
  "since_unix_secs": 1796169600,
  "local": {
    "hits": 120,
    "compiler_ns_avoided": 300000000000,
    "compiler_cpu_ns_avoided": 720000000000,
    "cpu_timed_hits": 110
  },
  "remote": {
    "hits": 45,
    "compiler_ns_avoided": 90000000000,
    "compiler_cpu_ns_avoided": 210000000000,
    "cpu_timed_hits": 45
  }
}
```

The totals only grow, so a sampler can take the difference between two reads.
Compare `since_unix_secs` too: a changed value means the ledger started over.
Hits recorded before this object appeared are in `savings.compilations.hits`
but in neither source.

## A little personality

With the default [`savings = "quips"`](/configuration#the-savings-line), the
text report and the TUI add a line grounded in the recorded figures, such as
“321 compilations served reheated. rustc can finish its coffee.” Set
`savings = "plain"` or `savings = "off"` to omit the quip. `mbx stats` and the
Store screen still show every figure with either setting.
