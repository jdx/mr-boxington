#!/usr/bin/env python3
"""Write the pull request body for a benchmark refresh.

The refresh pull request exists to be read by someone deciding whether new
numbers may go on the site. What they need first is what moved since the
numbers the site shows now, and whether a move is mbx or the machine. The
tables `real_world.py` prints answer neither: they hold one run, so the reader
has to open the site beside them and do the subtraction.

This compares the published results with the refreshed ones and leads with
the answer: the rows that need a look, then one before-and-after table per
subject. The full per-tool tables follow, folded away.

A timing is only called faster or slower when it moved by more than `NOISE`
and the two sets of trials do not overlap. Cache misses are reported as well,
because a count does not depend on how fast the runner was that day.
"""

from __future__ import annotations

import argparse
import json
import math
import sys
from pathlib import Path

SITE = "https://mr-boxington.jdx.dev/benchmarks"

# Where each subject's published results live, in the order they are reported.
SUBJECT_FILES = {"hk": "results.json", "aube": "results-aube.json"}

# The row the page is about. Every comparison is of this tool with itself.
MBX = "mbx"

# A tool in the same scenario that mbx's changes do not reach, by scenario
# kind. When it moved as far as mbx did, the runner is the likelier cause.
# Raw cargo is that control wherever it runs. The contention batch has no
# cargo row; its unscheduled variant is the nearest thing, a cold build with
# the scheduler off, though it is still mbx and shares any cold-build cost.
CONTROLS = {"build": "cargo", "contention": "mbx-unscheduled"}

# Below this a change in a median is not reported as one. Measured on the
# refresh runner: raw cargo cold-building the same hk commit took 19.9 s and
# 25.1 s a week apart (26%), and 22.4 s and 25.1 s in two scenarios of one run
# (12%). A tool's three trials run back to back, so their range is narrower
# than the drift between two runs and cannot stand in for it.
NOISE_PERCENT = 15
NOISE = NOISE_PERCENT / 100

Cell = dict[str, object]


def load(path: Path) -> dict[str, object] | None:
    """One results file, or None when it has not been published yet."""
    try:
        return json.loads(path.read_text(encoding="utf-8"))  # type: ignore[no-any-return]
    except FileNotFoundError:
        return None


# What reading a malformed results file raises. ArithmeticError covers a zero
# duration and JSON's 1e400, which parses as infinity and does not fit an int.
UNREADABLE = (AttributeError, KeyError, TypeError, ValueError, ArithmeticError)


def load_published(path: Path) -> tuple[dict[str, object] | None, bool]:
    """The published results, and whether a file was there but unreadable.

    The workflow re-measures when main's file does not parse, so the refresh
    pull request is how a broken file gets replaced. Failing here would leave
    it broken; the report says nothing was compared instead.
    """
    try:
        published = load(path)
    except ValueError:
        return None, True
    if published is None:
        # No file, or a file that holds JSON null: only the first is missing.
        return None, path.is_file()
    if not isinstance(published, dict):
        return None, True
    return published, False


def scenarios(result: dict[str, object] | None) -> dict[str, dict[str, object]]:
    if result is None:
        return {}
    return {str(entry["scenario"]): entry for entry in result["scenarios"]}  # type: ignore[union-attr,index]


def published_scenarios(
    result: dict[str, object] | None,
) -> tuple[dict[str, dict[str, object]], int]:
    """The published scenarios by name, and how many entries could not be read.

    One malformed entry costs its own row its comparison, not the others
    theirs. The refreshed file gets no such allowance: see `scenarios`.
    """
    if result is None:
        return {}, 0
    entries = result["scenarios"]
    if not isinstance(entries, list):
        # Text or a mapping would iterate, one character or key at a time.
        # That is not a list with bad entries; the whole file is unreadable.
        raise TypeError("the published scenarios are not a list")
    found: dict[str, dict[str, object]] = {}
    lost = 0
    for entry in entries:
        try:
            found[str(entry["scenario"])] = entry
        except UNREADABLE:
            lost += 1
    return found, lost


def tools(scenario: dict[str, object] | None) -> dict[str, Cell]:
    if scenario is None:
        return {}
    return {str(cell["tool"]): cell for cell in scenario["results"]}  # type: ignore[union-attr,index]


def checked(scenario: dict[str, object]) -> dict[str, object]:
    """A refreshed scenario, once every duration in it is a usable number.

    The refreshed file is this run's own output, so a fault in it is fatal.
    It has to be caught here: `compare` takes an error during a row's
    comparison to be the published row's, and an infinite duration raises
    only once it is compared with something.
    """
    for tool, cell in tools(scenario).items():
        durations = [cell["wall_duration_ns"], *(cell.get("wall_durations_ns") or [])]  # type: ignore[misc]
        for value in durations:
            usable = isinstance(value, (int, float)) and not isinstance(value, bool)
            if not usable or not math.isfinite(value) or value <= 0:
                raise ValueError(
                    f"refreshed {scenario.get('scenario')}: {tool} has the duration {value!r}"
                )
    return scenario


def seconds(cell: Cell) -> float:
    return float(cell["wall_duration_ns"]) / 1e9  # type: ignore[arg-type]


def spread(cell: Cell) -> tuple[float, float]:
    """The fastest and slowest trial; a single trial is its own range."""
    durations = cell.get("wall_durations_ns")
    if not isinstance(durations, list) or not durations:
        return seconds(cell), seconds(cell)
    return min(durations) / 1e9, max(durations) / 1e9


def disjoint(first: Cell, second: Cell) -> bool:
    """Whether no trial of one landed inside the other's range."""
    low, high = spread(first)
    other_low, other_high = spread(second)
    return high < other_low or other_high < low


def change(before: Cell, now: Cell) -> float:
    return seconds(now) / seconds(before) - 1


def beyond_noise(before: Cell, now: Cell) -> bool:
    """Whether the median moved by more than the noise threshold, either way.

    In whole nanoseconds: as a ratio, a 15% drop comes out a hair past 0.15
    and a 15% rise a hair short of it, and the two would read differently.
    """
    was, new = int(before["wall_duration_ns"]), int(now["wall_duration_ns"])  # type: ignore[call-overload]
    return abs(new - was) * 100 > was * NOISE_PERCENT


def duration_text(cell: Cell) -> str:
    value = seconds(cell)
    # Two places under ten seconds: several rows differ only in the second one.
    return f"{value:.2f} s" if value < 10 else f"{value:.1f} s"


def percent(value: float) -> str:
    return "0%" if round(value * 100) == 0 else f"{value:+.0%}"


def misses(cell: Cell | None) -> int | None:
    """Cache misses, where the cell recorded them. The contention batch does not."""
    stats = cell.get("stats") if cell is not None else None
    count = stats.get("misses") if isinstance(stats, dict) else None
    return count if isinstance(count, int) else None


def times(count: int) -> str:
    return "once" if count == 1 else f"{count} times"


def control_name(scenario: dict[str, object]) -> str:
    return CONTROLS[str(scenario.get("kind", "build"))]


def read(before: Cell | None, now: Cell, control_before: Cell | None, control_now: Cell | None) -> str:
    """What one mbx row's movement amounts to, in a word or two."""
    if before is None:
        return "new"
    delta = change(before, now)
    if not beyond_noise(before, now) or not disjoint(before, now):
        return "within noise"
    if control_before is not None and control_now is not None:
        drift = change(control_before, control_now)
        if drift * delta > 0 and abs(drift) >= abs(delta):
            return "follows the control"
    return "slower" if delta > 0 else "faster"


def short(revision: object) -> str:
    return str(revision)[:8]


def context(
    subject: str,
    published: dict[str, object] | None,
    refreshed: dict[str, object],
    unreadable: bool = False,
) -> str:
    """What else differs between the two measurements besides mbx."""
    if unreadable:
        return (
            "The published results for this subject could not be read, so no row is compared."
        )
    if published is None:
        return (
            "Nothing is published for this subject yet, so nothing is compared and every row "
            "is new."
        )
    notes = []
    if published.get("revision") != refreshed.get("revision"):
        notes.append(
            f"the pinned {subject} revision moved (`{short(published.get('revision'))}` to "
            f"`{short(refreshed.get('revision'))}`), so part of every change below is "
            f"{subject} itself rather than mbx"
        )
    if published.get("toolchain") != refreshed.get("toolchain"):
        notes.append(
            f"Rust went from {published.get('toolchain')} to {refreshed.get('toolchain')}, "
            "which changes every compile time"
        )
    old_versions = published.get("versions") or {}
    new_versions = refreshed.get("versions") or {}
    # `kache --version` prints its own name first.
    old_kache = str(old_versions.get("kache") or "").removeprefix("kache ")  # type: ignore[union-attr]
    new_kache = str(new_versions.get("kache") or "").removeprefix("kache ")  # type: ignore[union-attr]
    if old_kache != new_kache and old_kache and new_kache:
        notes.append(f"kache went from {old_kache} to {new_kache}")
    if not notes:
        return "Same pinned revision, Rust and kache as the published run."
    text = "; ".join(notes)
    return f"Also different from the published run: {text}."


def heading(
    subject: str,
    published: dict[str, object] | None,
    refreshed: dict[str, object],
    unreadable: bool = False,
) -> str:
    new = refreshed["versions"]["mbx"]  # type: ignore[index]
    if unreadable:
        return f"### {subject}: mbx {new}, nothing to compare with"
    if published is None:
        return f"### {subject}: mbx {new}, first measurement"
    versions = published.get("versions")
    old = versions.get("mbx") if isinstance(versions, dict) else None
    if old is None:
        return f"### {subject}: mbx {new}, published version not recorded"
    if old == new:
        return f"### {subject}: mbx {new}, measured again"
    return f"### {subject}: mbx {old} to {new}"


def compare_row(
    subject: str,
    name: str,
    scenario: dict[str, object],
    published: dict[str, object] | None,
    unreadable: bool = False,
) -> tuple[str, list[str], str] | None:
    """One scenario's table row, its findings and its verdict; None when the
    run has no mbx row for it. `unreadable` marks a published scenario, or a
    whole published file, that was there and could not be read, which is not
    the same as a new row."""
    findings: list[str] = []
    now_tools = tools(scenario)
    before_tools = tools(published)
    now = now_tools.get(MBX)
    if now is None:
        return None
    before = before_tools.get(MBX)
    control = control_name(scenario)
    verdict = read(before, now, before_tools.get(control), now_tools.get(control))
    if unreadable:
        verdict = "not compared"
    where = f"**{subject} {name}**"

    control_text = "-"
    if control in before_tools and control in now_tools:
        drift = percent(change(before_tools[control], now_tools[control]))
        control_text = f"{control.removeprefix('mbx-')} {drift}"

    missed, missed_before = misses(now), misses(before)
    if missed is None:
        misses_text = "-"
    elif missed_before is None or missed_before == missed:
        misses_text = str(missed)
    else:
        misses_text = f"{missed_before} to {missed}"

    row = (
        f"| {name} | {duration_text(before) if before else '-'} | {duration_text(now)} "
        f"| {percent(change(before, now)) if before else '-'} | {control_text} "
        f"| {misses_text} | {verdict} |"
    )

    if verdict == "slower" and before is not None:
        finding = (
            f"{where}: mbx took {duration_text(now)}, up from {duration_text(before)} "
            f"({percent(change(before, now))}), and no trial of one run reached the other's range."
        )
        if control_text != "-":
            # Stated, not characterized: the control may have moved less
            # the same way, or the other way entirely.
            finding += f" Its control: {control_text}."
        else:
            finding += " This row has no control, so the move may be the runner's."
        findings.append(finding)
    if missed is not None and missed_before is not None and missed > missed_before:
        findings.append(
            f"{where}: mbx missed the cache {times(missed)}, up from {missed_before}. "
            "A miss count does not depend on the runner's speed."
        )
    for tool, cell in now_tools.items():
        if tool == MBX or not (disjoint(cell, now) and seconds(cell) < seconds(now)):
            continue
        was = before_tools.get(tool)
        if before is not None and was is not None:
            if disjoint(was, before) and seconds(was) < seconds(before):
                continue  # Already behind this tool on the site.
            since = "On the site now it is not."
        elif unreadable:
            since = "The published row could not be read, so this may not be new."
        else:
            since = "The site has no earlier number for this pair."
        findings.append(
            f"{where}: {tool} is ahead of mbx in every trial "
            f"({duration_text(cell)} against {duration_text(now)}). {since}"
        )
    return row, findings, verdict


def compare(
    subject: str,
    published: dict[str, object] | None,
    refreshed: dict[str, object],
    unreadable: bool = False,
) -> tuple[list[str], list[str], int]:
    """One subject's section, the findings that belong above every table, and
    how many rows had a published one to compare with."""
    before_scenarios, lost = published_scenarios(published)
    rows: list[str] = []
    findings: list[str] = []
    reads: list[str] = []
    if lost:
        findings.append(
            f"**{subject}**: {lost} published scenario {'entry' if lost == 1 else 'entries'} "
            "could not be read, so a row that was among them reads as new."
        )

    for name, scenario in scenarios(refreshed).items():
        checked(scenario)
        was = before_scenarios.get(name)
        try:
            # `unreadable` here is the whole published file: its rows are not
            # new, and the section says once why none is compared.
            outcome = compare_row(subject, name, scenario, was, unreadable)
        except UNREADABLE:
            if was is None:
                raise
            # One published row that cannot be read costs that row its
            # comparison, not every other row its findings. The refreshed
            # row was checked above, so the fault is the published one's.
            outcome = compare_row(subject, name, scenario, None, unreadable=True)
            if outcome is not None:
                note = f"**{subject} {name}**: the published row could not be read, so this row was not compared."
                outcome = (outcome[0], [note, *outcome[1]], outcome[2])
        if outcome is None:
            continue
        row, found, verdict = outcome
        rows.append(row)
        findings += found
        reads.append(verdict)

    counts = ", ".join(
        f"{reads.count(verdict)} {verdict}"
        for verdict in ("not compared", "slower", "faster", "follows the control", "within noise", "new")
        if verdict in reads
    )
    section = [
        heading(subject, published, refreshed, unreadable),
        "",
        f"{counts}. {context(subject, published, refreshed, unreadable)}",
        "",
        "| Scenario | Published | Refreshed | Change | Control | Misses | Read |",
        "| :--- | ---: | ---: | ---: | :--- | :--- | :--- |",
        *rows,
        "",
    ]
    return section, findings, sum(verdict not in ("new", "not compared") for verdict in reads)


def body(published: Path, refreshed: Path, summaries: Path, run_url: str) -> str:
    sections: list[str] = []
    findings: list[str] = []
    folded: list[str] = []
    versions: list[str] = []
    uncompared: list[str] = []
    for subject, name in SUBJECT_FILES.items():
        new = load(refreshed / name)
        if new is None:
            raise SystemExit(f"no refreshed results for {subject} at {refreshed / name}")
        version = str(new["versions"]["mbx"])  # type: ignore[index]
        if version not in versions:
            versions.append(version)
        old, unreadable = load_published(published / name)
        try:
            section, found, matched = compare(subject, old, new)
        except UNREADABLE:
            if old is None:
                raise
            # It parsed, but is not a results file at all: a row that cannot
            # be read is handled in `compare`, and costs only that row.
            old, unreadable = None, True
        if old is None:
            section, found, matched = compare(subject, None, new, unreadable)
        if not matched:
            uncompared.append(subject)
        if unreadable:
            print(
                f"::warning::the published results at {published / name} could not be read; "
                f"nothing is compared for {subject}",
                file=sys.stderr,
            )
        sections += section
        findings += found
        summary = summaries / subject / "real-world.md"
        folded += [
            "<details>",
            f"<summary>Every tool in every {subject} scenario</summary>",
            "",
            summary.read_text(encoding="utf-8").rstrip(),
            "",
            "</details>",
            "",
        ]

    lines = [
        "## Refreshed real-world benchmarks",
        "",
        f"`mbx {' and '.join(versions)}`, compared with the numbers {SITE} shows now. "
        "Merging publishes the refreshed numbers.",
        "",
        "### Needs a look",
        "",
    ]
    if uncompared:
        # An all-clear would claim a comparison that was not made.
        lines.append(
            f"Nothing was compared for {' or '.join(uncompared)}: the published results are "
            "missing, unreadable, or share no scenario with this run."
        )
        if findings or len(uncompared) < len(SUBJECT_FILES):
            lines.append("")
    if findings:
        lines += [f"- {finding}" for finding in findings]
    elif len(uncompared) < len(SUBJECT_FILES):
        lines.append(
            f"Nothing stands out: no mbx row slowed by more than {NOISE:.0%}, clear of its trials, "
            "without its control slowing as far; no scenario gained cache misses; and no tool "
            "newly beat mbx in every trial."
        )
    lines += [
        "",
        *sections,
        "### How to read the tables",
        "",
        "- **Published** is the mbx row on the site now and **Refreshed** is this run. "
        "Both are the median of the trials.",
        f"- **Read** says faster or slower only when the median moved by more than {NOISE:.0%} "
        "and no trial of one run landed inside the other's range. Raw cargo building the same "
        "commit on this runner has measured 12% apart within one run and 26% apart a week later, "
        "so a smaller move is within noise.",
        "- **Control** is how a row that mbx's changes do not reach moved between the same two "
        "runs: raw cargo, or for the contention batch the run with mbx's scheduler off. "
        "A row that moved no further than its control follows the control.",
        "- **Misses** counts mbx cache misses, and is the same on a slow runner as a fast one.",
        "",
        *folded,
        "---",
        "Measured on the fixed Namespace Linux xlarge profile: pinned checkouts of jdx/hk and "
        "jdx/aube built under raw cargo, mbx, and kache, three trials of each scenario. "
        f"The [run]({run_url}) has the per-build logs. Generated by the `bench-refresh` workflow.",
    ]
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--published", type=Path, required=True, help="directory holding the results on the site now")
    parser.add_argument("--refreshed", type=Path, required=True, help="directory holding this run's results")
    parser.add_argument("--summaries", type=Path, required=True, help="directory holding <subject>/real-world.md")
    parser.add_argument("--run-url", required=True, help="the workflow run that measured the refreshed results")
    args = parser.parse_args()
    sys.stdout.write(body(args.published, args.refreshed, args.summaries, args.run_url))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
