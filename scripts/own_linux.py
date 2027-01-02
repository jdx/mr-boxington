#!/usr/bin/env python3
"""Hands the longest Linux jobs of ci.yml to our own machines (own-linux.yml).

  own_linux.py route          wait until each job has started there or can't any more,
                              and print `own=` with the ones that did, for ci.yml
  own_linux.py result JOBS    wait for those jobs, and fail unless all succeeded
  own_linux.py report         how it went in the last days, next to Namespace

`route` and `result` run in ci.yml and read its environment. They only read public
data. `report` runs anywhere with a signed-in `gh`, and makes about 4 requests for
each commit that CI ran on.
"""

import argparse
import datetime
import json
import os
import statistics
import subprocess
import sys
import time
from collections import defaultdict

JOBS = ["lint", "linux", "linux-musl"]
# A job starts within this many seconds of its run or not at all. own-linux.yml has
# the same number.
DEADLINE = 90
# What GitHub may take to show that a job has started.
MARGIN = 25


def api(path):
    """One GET, tried again, because one failed request must not decide a check."""
    for attempt in range(4):
        done = subprocess.run(["gh", "api", path], capture_output=True, text=True)
        if done.returncode == 0:
            return json.loads(done.stdout)
        time.sleep(2**attempt)
    raise RuntimeError(f"{path}: {done.stderr.strip()}")


def epoch(stamp):
    return datetime.datetime.fromisoformat(stamp.replace("Z", "+00:00")).timestamp()


def admitted(job):
    """Whether a machine took the job. Otherwise it ended without building anything."""
    return any(
        step["name"] == "Admitted" and step["conclusion"] == "success"
        for step in job.get("steps") or []
    )


def own_run(repo, sha, event, since=0):
    """The newest run of own-linux.yml for this commit that isn't from an older event."""
    runs = api(
        f"repos/{repo}/actions/workflows/own-linux.yml/runs?head_sha={sha}&event={event}"
    )["workflow_runs"]
    runs = [run for run in runs if epoch(run["created_at"]) >= since]
    return max(runs, key=lambda run: run["created_at"], default=None)


def own_jobs(repo, run):
    jobs = api(f"repos/{repo}/actions/runs/{run['id']}/jobs?per_page=100")["jobs"]
    return {job["name"]: job for job in jobs}


def find_run():
    """The own-linux run that belongs to the ci run this is called from."""
    repo = os.environ["GITHUB_REPOSITORY"]
    ci = api(f"repos/{repo}/actions/runs/{os.environ['GITHUB_RUN_ID']}")
    since = epoch(ci["created_at"]) - 60
    return repo, own_run(repo, os.environ["HEAD_SHA"], os.environ["GITHUB_EVENT_NAME"], since)


def route():
    repo, run = find_run()
    for _ in range(3):
        if run:
            break
        time.sleep(5)
        repo, run = find_run()
    if not run:
        return []
    end = epoch(run["run_started_at"]) + DEADLINE + MARGIN
    while True:
        late = time.time() > end
        jobs = own_jobs(repo, run)
        taken = [name for name in JOBS if name in jobs and admitted(jobs[name])]
        open_ = [
            name
            for name in JOBS
            if name not in taken
            and (name not in jobs or jobs[name]["status"] != "completed")
        ]
        if late or not open_:
            return taken
        time.sleep(5)


def result(names):
    repo, run = find_run()
    if not run:
        print("The run of own-linux.yml is gone. Repeat all jobs of this run.")
        return False
    while True:
        jobs = own_jobs(repo, run)
        if all(name in jobs and jobs[name]["status"] == "completed" for name in names):
            break
        time.sleep(15)
    good = True
    for name in names:
        job = jobs[name]
        passed = job["conclusion"] == "success" and admitted(job)
        good = good and passed
        print(f"{name}: {'passed' if passed else 'did not pass'} {job['html_url']}")
    if not good:
        print("Repeat all jobs of this run, not only the failed ones, to use Namespace.")
    return good


def minutes(values):
    return f"{statistics.median(values) / 60:.1f}" if values else "-"


def report(repo, days):
    since = datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(days=days)
    since = since.strftime("%Y-%m-%dT%H:%M:%SZ")
    count = defaultdict(lambda: defaultdict(int))
    waits, times = defaultdict(list), defaultdict(list)
    for workflow, place in (("own-linux.yml", "own"), ("ci.yml", "Namespace")):
        page = 1
        while True:
            runs = api(
                f"repos/{repo}/actions/workflows/{workflow}/runs"
                f"?created=>={since}&per_page=100&page={page}"
            )["workflow_runs"]
            for run in runs:
                jobs = own_jobs(repo, run)
                for name in JOBS:
                    job = jobs.get(name)
                    if not job or job["conclusion"] == "skipped":
                        continue
                    started = bool(job.get("runner_name")) and job["started_at"]
                    if place == "own" and not admitted(job):
                        late = not started or (
                            epoch(job["started_at"]) > epoch(run["run_started_at"]) + DEADLINE
                        )
                        count[name]["late" if late else "refused"] += 1
                        continue
                    if not started or job["status"] != "completed":
                        continue
                    count[name][place] += 1
                    waits[name, place].append(epoch(job["started_at"]) - epoch(job["created_at"]))
                    if job["conclusion"] == "success":
                        times[name, place].append(
                            epoch(job["completed_at"]) - epoch(job["started_at"])
                        )
            if len(runs) < 100:
                break
            page += 1
    print("Median minutes. `refused`: the machine was busy. `late`: no runner was free in time.\n")
    row = "{:<12}{:>6}{:>9}{:>6}{:>11}{:>10}{:>9}{:>16}{:>15}"
    print(
        row.format(
            "job", "own", "refused", "late", "Namespace",
            "own wait", "own run", "Namespace wait", "Namespace run",
        )
    )  # fmt: skip
    for name in JOBS:
        c = count[name]
        print(
            row.format(
                name, c["own"], c["refused"], c["late"], c["Namespace"],
                minutes(waits[name, "own"]), minutes(times[name, "own"]),
                minutes(waits[name, "Namespace"]), minutes(times[name, "Namespace"]),
            )
        )  # fmt: skip


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("route")
    commands.add_parser("result").add_argument("jobs", type=json.loads)
    parsed = commands.add_parser("report")
    parsed.add_argument("--days", type=int, default=7)
    parsed.add_argument("--repo", default="jdx/mr-boxington")
    args = parser.parse_args()
    if args.command == "route":
        print(f"own={json.dumps(route())}")
    elif args.command == "result":
        sys.exit(0 if result(args.jobs) else 1)
    else:
        report(args.repo, args.days)


if __name__ == "__main__":
    main()
