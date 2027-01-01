#!/usr/bin/env python3
"""Plan and summarize the CI cache comparison.

`real_world.py` runs every scenario inside one job, which suits a tool whose
cache is a directory on the machine. A CI cache action is a different thing:
one job saves an archive and a later job, on another machine, restores it. So
this comparison is a workflow, `.github/workflows/bench-ci-caches.yml`, and
this script is its two ends:

    plan     name the subject's commits and the jobs to run
    collect  turn the records those jobs upload into one results file

Each row is a tool set up the way its own documentation says, with its
defaults: plain Cargo with no cache, Swatinem/rust-cache, kache through
kunobi-ninja/kache-action, and mbx through jdx/mr-boxington-action.
"""

from __future__ import annotations

import argparse
import json
import re
import statistics
import sys
from collections import Counter
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import real_world  # noqa: E402

# The rows, in the order the workflow runs them.
ROWS = ("cargo", "rust-cache", "kache", "mbx")

# The measured cases. Each restores what one job at the parent commit saved.
CASES = ("no-change", "commit")

# The case name of the job that saves a row's cache.
SEED = "seed"

# The workflow that runs every row, which pins each cache action by commit.
JOB_WORKFLOW = (
    Path(__file__).resolve().parent.parent
    / ".github"
    / "workflows"
    / "bench-ci-caches-job.yml"
)

# The cache actions whose versions are published with the results.
ACTIONS = ("mr-boxington-action", "rust-cache", "kache-action")

# One compiler for every job of a run. Runner images roll out over days and
# ship different toolchains, and every cache here is keyed on the compiler.
TOOLCHAIN = "1.100.1"

# Fewer trials than this in a cell is not a result.
MINIMUM_TRIALS = 3

# A caching row whose build compiled at least this share of what plain Cargo
# compiled restored nothing worth the name.
MISSED_RESTORE_SHARE = 0.9

# A kache job that answered less than this share of the calls its row's best
# job answered is counted like any other, and the card says what the median
# is without it, so a reader sees both.
KACHE_LOW_HIT_SHARE = 0.9


def _repository(url: str) -> str:
    match = re.fullmatch(r"https://github\.com/([^/]+/[^/]+?)(?:\.git)?", url)
    if match is None:
        raise ValueError(f"not a GitHub repository: {url}")
    return match.group(1)


def _pinned(name: str) -> dict[str, str]:
    subject = real_world.SUBJECTS[name]
    return {
        "description": str(subject["description"]),
        "repository": _repository(str(subject["url"])),
        "parent": str(subject["parent"]),
        "child": str(subject["child"]),
    }


# hk and aube are the pairs `real_world.py` pins, so both halves of the
# benchmarks page describe the same push. mise is here only: its own crate is
# most of its build, which is the shape the other two lack.
SUBJECTS: dict[str, dict[str, str]] = {
    "hk": _pinned("hk"),
    "aube": _pinned("aube"),
    "mise": {
        "description": "jdx/mise, a large CLI whose own crate is most of its build",
        "repository": "jdx/mise",
        "parent": "809489d68c0f7a0c2eca0dd55d3757f6072b072b",
        "child": "603ddb87b8d49e82e0284da29f2daadc251fd9dd",
    },
    "guichet": {
        "description": "jdx/guichet, a workspace with separate test and worker builds",
        "repository": "jdx/guichet",
        "parent": "13d498266d766fb120f82b774ed240ff289992ba",
        # Includes the deletion of cliff.toml beside the unchanged lockfile.
        "child": "c16af348807fa00d05760440b4fb9d29cc7d2e84",
    },
    "entrepot": {
        "description": "jdx/entrepot, a remote build worker and client",
        "repository": "jdx/entrepot",
        "parent": "b9170d795a149233a8803635cf783aa1c28b7bec",
        "child": "6eb43a7acc21819fcdebc5a7281ea31d31fa1471",
    },
}


def plan(subject: str, trials: int) -> dict[str, str]:
    """The workflow outputs for one run."""
    if subject not in SUBJECTS:
        raise ValueError(
            f"unknown subject {subject!r}; choose one of {', '.join(sorted(SUBJECTS))}"
        )
    if not MINIMUM_TRIALS <= trials <= 9:
        raise ValueError(f"trials must be between {MINIMUM_TRIALS} and 9, not {trials}")
    pinned = SUBJECTS[subject]
    return {
        "subject": subject,
        "repository": pinned["repository"],
        "parent": pinned["parent"],
        "child": pinned["child"],
        "toolchain": TOOLCHAIN,
        "rows": json.dumps(list(ROWS)),
        "trials": json.dumps(list(range(1, trials + 1))),
    }


def load(directory: Path) -> tuple[list[dict], dict[str, int]]:
    """The job records under `directory`, and each row's saved cache size."""
    records = []
    caches: dict[str, int] = {}
    for path in sorted(directory.rglob("*.json")):
        document = json.loads(path.read_text())
        if document.get("kind") == "cache":
            caches[document["row"]] = sum(
                int(entry["size_in_bytes"]) for entry in document["entries"]
            )
        elif document.get("kind") == "job":
            records.append(document)
    return records, caches


def action_versions(workflow: str) -> tuple[dict[str, str | None], list[str]]:
    """The release of each cache action, from the comment beside its pin.

    Read from the workflow so that bumping a pin needs no edit here. A full
    release loses its `v`; a moving tag such as `v1` is kept as written. A
    commented-out step is not a pin. An action without exactly one version
    across its pins gets None, and a failure saying why.
    """
    # An empty string stands for a pin whose comment names no version.
    found: dict[str, set[str]] = {action: set() for action in ACTIONS}
    for action, version in re.findall(
        r"^[ \t]*(?:-[ \t]+)?uses:[ \t]+\S+/([\w-]+)@\S+(?:[ \t]+#[ \t]*(v?\d\S*))?",
        workflow,
        re.MULTILINE,
    ):
        # GitHub ignores case in an action's name.
        if action.lower() in found:
            found[action.lower()].add(re.sub(r"^v(?=\d+\.)", "", version))

    actions: dict[str, str | None] = {}
    failures = []
    for action, versions in found.items():
        if len(versions) == 1 and "" not in versions:
            actions[action] = versions.pop()
            continue
        actions[action] = None
        named = [version or "a pin without a version" for version in sorted(versions)]
        failures.append(
            f"expected one pinned version of {action}, "
            f"found {', '.join(named) or 'no pin'}"
        )
    return actions, failures


def total_ns(record: dict) -> int:
    """What the row is charged for: its cache step, `cargo fetch` and build.

    The three caches bring back different amounts of the dependencies'
    sources, and `cargo fetch` does whatever is left, so it counts for every
    row.
    """
    return (
        int(record["restore_ns"]) + int(record["fetch_ns"]) + int(record["build_ns"])
    )


def _median(values: list[int]) -> int:
    return round(statistics.median(values))


def _seconds(ns: int) -> str:
    return f"{ns / 1e9:.1f}s"


def _megabytes(size: int) -> str:
    return f"{size / 1e6:,.0f} MB"


def _name(row: str) -> str:
    return "Cargo" if row == "cargo" else row


def _plural(count: int, noun: str) -> str:
    return f"{count} {noun}" if count == 1 else f"{count} {noun}s"


def _first(values: list[str]) -> str | None:
    return values[0] if values else None


def kache_counts(report: str | None) -> tuple[int, int] | None:
    """Cache hits and cacheable compiles from `kache stats --last-build`.

    Its report has a line such as
    `Hit rate  99.8%  924 of 926 crates from cache, 2 compiled, 9 not cached`.
    """
    match = re.search(r"([\d,]+) of ([\d,]+) crates from cache", report or "")
    if match is None:
        return None
    hits, total = (int(group.replace(",", "")) for group in match.groups())
    return hits, total


def summarize(
    subject: str,
    records: list[dict],
    caches: dict[str, int],
    *,
    trials: int,
    workflow_run: str | None = None,
    commit: str | None = None,
) -> dict:
    """One results file in the shape the benchmarks page reads."""
    pinned = SUBJECTS[subject]
    failures: list[str] = []
    records = [r for r in records if r["subject"] == subject]

    seeds = {r["row"]: r for r in records if r["case"] == SEED}
    for row in ROWS:
        if row != "cargo" and row not in seeds:
            failures.append(f"{row}: the job that saves the cache left no record")

    cold = [
        int(r["compiled_units"])
        for r in records
        if r["row"] == "cargo" and r["case"] != SEED
    ]
    cold_units = _median(cold) if cold else 0
    if cold and cold_units == 0:
        failures.append("cargo: an uncached build compiled nothing")

    scenarios = []
    for case in CASES:
        cells = []
        notes = []
        for row in ROWS:
            measured = sorted(
                (r for r in records if r["row"] == row and r["case"] == case),
                key=lambda r: int(r["trial"]),
            )
            if len(measured) != trials:
                failures.append(
                    f"{case}/{row}: {len(measured)} of {trials} jobs left a record"
                )
            # A cache is keyed on what its runner image ships, so a job on
            # another image than the one that saved the cache measures a
            # rollout, not the tool. The rule is the same for every row that
            # restores anything.
            seed = seeds.get(row)
            kept = [
                r for r in measured if seed is None or r["image"] == seed["image"]
            ]
            excluded = len(measured) - len(kept)
            if excluded:
                notes.append(
                    f"{_name(row)}: {len(kept)} of {len(measured)} jobs counted. "
                    f"{_plural(excluded, 'job')} ran on a different runner image from "
                    "the job that saved the cache, a rule applied to every row."
                )
            if len(kept) < MINIMUM_TRIALS:
                failures.append(
                    f"{case}/{row}: {len(kept)} usable jobs, fewer than {MINIMUM_TRIALS}"
                )
            if not kept:
                continue
            # Cargo compiles every package under kache whether or not kache
            # answers, so only kache's own report says whether its cache was
            # restored. A job without a readable report cannot be told from
            # a cold build and is not published.
            for r in kept:
                if row == "kache":
                    counts = kache_counts(r.get("tool_report"))
                    if counts is None:
                        failures.append(
                            f"{case}/{row}: trial {r['trial']} left no kache "
                            "report to read its cache hits from"
                        )
                        continue
                    missed = counts[0] == 0
                elif row != "cargo" and cold_units:
                    missed = (
                        int(r["compiled_units"]) >= MISSED_RESTORE_SHARE * cold_units
                    )
                else:
                    missed = False
                if missed:
                    failures.append(
                        f"{case}/{row}: trial {r['trial']} restored nothing on "
                        "the image that saved its cache"
                    )
            cell = {
                "tool": row,
                "wall_duration_ns": _median([total_ns(r) for r in kept]),
                "trials": len(kept),
                "wall_durations_ns": [total_ns(r) for r in kept],
                "restore_duration_ns": _median([int(r["restore_ns"]) for r in kept]),
                "build_duration_ns": _median([int(r["build_ns"]) for r in kept]),
                "fetch_duration_ns": _median([int(r["fetch_ns"]) for r in kept]),
                "compiled_units": _median([int(r["compiled_units"]) for r in kept]),
                "excluded_trials": excluded,
            }
            if row in caches:
                cell["cache_bytes"] = caches[row]
            counts = [kache_counts(r.get("tool_report")) for r in kept]
            if row == "kache" and all(c is not None for c in counts):
                cell["stats"] = {
                    "hits": _median([c[0] for c in counts]),
                    "lookups": _median([c[1] for c in counts]),
                }
                best = max(c[0] for c in counts)
                low = [c[0] < KACHE_LOW_HIT_SHARE * best for c in counts]
                rest = [total_ns(r) for r, is_low in zip(kept, low) if not is_low]
                if any(low) and rest:
                    fewest = min(c for c, is_low in zip(counts, low) if is_low)
                    notes.append(
                        f"kache: {sum(low)} of {_plural(len(kept), 'job')} answered far "
                        f"fewer compiler calls from its cache ({fewest[0]:,} of "
                        f"{fewest[1]:,}) than the rest. They are counted. Without "
                        f"them the median is {_seconds(_median(rest))} over "
                        f"{_plural(len(rest), 'job')}."
                    )
            cells.append(cell)

        # What each build still had to do, in the tool's own terms: Cargo
        # names every package it compiles, and kache, which sits under Cargo
        # as the compiler, reports how many calls it answered.
        work = []
        for cell in cells:
            if cell["tool"] in ("rust-cache", "mbx"):
                work.append(
                    f"Cargo compiled {_plural(cell['compiled_units'], 'package')} "
                    f"under {cell['tool']}"
                )
            elif "stats" in cell:
                work.append(
                    f"kache answered {cell['stats']['hits']:,} of "
                    f"{cell['stats']['lookups']:,} compiler calls from its cache"
                )
        if work:
            notes.append("In the median job, " + "; ".join(work) + ".")

        if case == CASES[0]:
            sized = [row for row in ROWS if row in caches]
            if sized:
                notes.append(
                    "Saved cache entries: "
                    + ", ".join(f"{_name(r)} {_megabytes(caches[r])}" for r in sized)
                    + "."
                )
            if seeds:
                notes.append(
                    "First build, with nothing to restore (one job each): "
                    + ", ".join(
                        f"{_name(r)} {_seconds(total_ns(seeds[r]))}"
                        for r in ROWS
                        if r in seeds
                    )
                    + "."
                )
        scenarios.append(
            {
                "scenario": f"ci-{case}",
                "description": (
                    "a fresh runner restores the parent commit's cache and builds "
                    + ("the same commit" if case == "no-change" else "the next commit")
                ),
                "kind": "ci",
                "baseline": "uncached baseline",
                "results": cells,
                "notes": notes,
                "skipped": [],
            }
        )

    measured = [r for r in records if r["case"] != SEED]
    rustc = Counter(r["versions"]["rustc"] for r in records)
    if len(rustc) > 1:
        failures.append(f"jobs ran {len(rustc)} different compilers: {sorted(rustc)}")

    def version(row: str, key: str) -> str | None:
        return _first(
            sorted({r["versions"][key] for r in records if r["row"] == row and r["versions"].get(key)})
        )

    sizes = Counter(
        (int(r["cpus"]), round(int(r["memory_kb"]) / 1024 / 1024)) for r in measured
    )
    disks = Counter(re.sub(r"p?\d+$", "", r["root_device"]) for r in measured)
    models = Counter(r["cpu"] for r in measured)
    notes = []
    if measured:
        notes.append(
            f"Of the {len(measured)} measured jobs, "
            + ", ".join(
                f"{count} ran with {cpus} CPUs and {memory} GB"
                for (cpus, memory), count in sorted(sizes.items())
            )
            + "; "
            + ", ".join(
                f"{count} had their root disk on {device}"
                for device, count in sorted(disks.items())
            )
            + f". They ran on {_plural(len(models), 'CPU model')}."
        )

    actions, unversioned = action_versions(JOB_WORKFLOW.read_text(encoding="utf-8"))
    failures += unversioned
    return {
        "schema": 2,
        "subject": subject,
        "revision": pinned["child"],
        "parent": pinned["parent"],
        "toolchain": (_first(sorted(rustc)) or "").removeprefix("rustc ").split(" ")[0],
        "platform": "Linux x86_64",
        "runner": "GitHub-hosted ubuntu-26.04 runners",
        "workflow_run": workflow_run,
        "commit": commit,
        "versions": {
            "mbx": version("mbx", "tool"),
            "mr-boxington-action": actions["mr-boxington-action"],
            "rust-cache": actions["rust-cache"],
            "kache": version("kache", "tool"),
            "kache-action": actions["kache-action"],
            "cargo": _first(sorted({r["versions"]["cargo"] for r in records})),
            "rustc": _first(sorted(rustc)),
        },
        "runners": {
            "sizes": [
                {"cpus": cpus, "memory_gb": memory, "jobs": count}
                for (cpus, memory), count in sorted(sizes.items())
            ],
            "root_devices": dict(sorted(disks.items())),
            "cpu_models": dict(sorted(models.items())),
            "images": dict(sorted(Counter(r["image"] for r in records).items())),
        },
        "notes": notes,
        "passed": not failures,
        "failures": failures,
        "scenarios": scenarios,
    }


def markdown(results: dict) -> str:
    """The job summary: every cell with its range and its three parts."""
    lines = [
        f"## CI caches: {results['subject']}",
        "",
        "PASSED" if results["passed"] else "FAILED",
        "",
    ]
    lines += [f"- {failure}" for failure in results["failures"]]
    for scenario in results["scenarios"]:
        lines += [
            "",
            f"### {scenario['scenario']}",
            "",
            "| Tool | Total | Range | Restore | Fetch | Build | Jobs |",
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
        ]
        for cell in scenario["results"]:
            durations = cell["wall_durations_ns"]
            lines.append(
                f"| {_name(cell['tool'])} | {_seconds(cell['wall_duration_ns'])} "
                f"| {_seconds(min(durations))} to {_seconds(max(durations))} "
                f"| {_seconds(cell['restore_duration_ns'])} "
                f"| {_seconds(cell['fetch_duration_ns'])} "
                f"| {_seconds(cell['build_duration_ns'])} | {cell['trials']} |"
            )
        lines += ["", *(f"- {note}" for note in scenario["notes"])]
    lines += ["", *(f"- {note}" for note in results["notes"])]
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)

    planner = commands.add_parser("plan", help="print the workflow outputs for a run")
    planner.add_argument("--subject", required=True)
    planner.add_argument("--trials", type=int, default=5)

    collector = commands.add_parser("collect", help="summarize a run's job records")
    collector.add_argument("--subject", required=True, choices=sorted(SUBJECTS))
    collector.add_argument("--records", type=Path, required=True)
    collector.add_argument("--trials", type=int, default=5)
    collector.add_argument("--workflow-run")
    collector.add_argument("--commit")
    collector.add_argument("--output", type=Path, required=True)
    collector.add_argument("--summary", type=Path)

    arguments = parser.parse_args()
    if arguments.command == "plan":
        try:
            outputs = plan(arguments.subject, arguments.trials)
        except ValueError as error:
            print(f"error: {error}", file=sys.stderr)
            return 2
        for key, value in outputs.items():
            print(f"{key}={value}")
        return 0

    records, caches = load(arguments.records)
    results = summarize(
        arguments.subject,
        records,
        caches,
        trials=arguments.trials,
        workflow_run=arguments.workflow_run,
        commit=arguments.commit,
    )
    arguments.output.parent.mkdir(parents=True, exist_ok=True)
    arguments.output.write_text(json.dumps(results, indent=2) + "\n")
    summary = markdown(results)
    if arguments.summary:
        arguments.summary.write_text(summary)
    print(summary)
    return 0 if results["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
