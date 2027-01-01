"""Run paired cache experiments, including the action's completed post step."""

import argparse
import json
import re
import secrets
import statistics
import subprocess
import sys
import time
from datetime import datetime
from pathlib import Path

from ci_caches import SUBJECTS, TOOLCHAIN

REPO = "jdx/mr-boxington"
WORKFLOW = "bench-ci-caches.yml"
ROWS = ("cargo", "released", "candidate")
# A Rust edit with the same dependency key, then a different lockfile. Use
# the same controls as the published comparison, without changing its schema.
DEPENDENCIES = {
    # Guichet rolls back one dependency change from its seed.
    "guichet": "80b24cb6e3ae4b632ebdac6c7f48269d9ad032af",
    "entrepot": "64de7c1f052d8b6963fb5281eebc6f810e27f9a4",
    "hk": "6189ceff84f486ce766e9ebc6fff96eb3ef04e53",
    "aube": "4cd80b8b0597138ba89a658bdb0ea4fbc3a7bb91",
    "mise": "6193e998add7d583795e9566f6b010f87f8c99f3",
}


def scenarios(subject):
    return {
        "cold": SUBJECTS[subject]["parent"],
        **({"sibling": SUBJECTS[subject]["parent"]} if subject == "guichet" else {}),
        "edit": SUBJECTS[subject]["child"],
        "dependencies": DEPENDENCIES[subject],
        # Last so the two restore-only cases always see the original seed.
        "unchanged": SUBJECTS[subject]["parent"],
    }


def plan(experiment):
    """Only repository-owned pins and the generated cache namespace reach jobs."""
    subject, scenario, nonce = experiment.split("/")
    if subject not in SUBJECTS or scenario not in scenarios(subject):
        raise ValueError("unknown subject or scenario")
    if not re.fullmatch("[0-9a-f]{16}", nonce):
        raise ValueError("invalid cache namespace")
    suffix = ""
    if subject == "guichet":
        suffix = "test-worker" if scenario == "sibling" else "test"
    return [
        {
            "subject": subject,
            "scenario": scenario,
            "repository": SUBJECTS[subject]["repository"],
            "ref": scenarios(subject)[scenario],
            "toolchain": TOOLCHAIN,
            "row": row,
            "generation": f"ci-defaults-{nonce}-{row}",
            "suffix": suffix,
            "save": scenario in ("cold", "sibling", "unchanged"),
        }
        for row in ROWS
        if not (scenario == "sibling" and row == "cargo")
    ]


def seconds(item):
    return (
        datetime.fromisoformat(item["completed_at"])
        - datetime.fromisoformat(item["started_at"])
    ).total_seconds()


def record(spec, job, log):
    """Use completed runner timings. A zero-second step is different from a missing one."""
    row, case = spec["row"], spec["scenario"]
    steps = {s["name"]: s for s in job["steps"] if s["conclusion"] == "success"}
    if job["conclusion"] != "success" or f"benchmark commit {spec['ref']}" not in log:
        raise ValueError(f"{job['html_url']}: failed build or wrong checkout")
    # The log also contains the shell command with unexpanded variables.
    image = re.search(r"benchmark image ([\w.-]+/[\w.-]+)", log)
    if not image:
        raise ValueError("missing runner image")
    result = {
        "row": row,
        "scenario": case,
        "commit": spec["ref"],
        "job": job["html_url"],
        "image": image[1],
        "job_s": seconds(job),
        "build_s": seconds(steps["Build"]),
        "fetch_s": seconds(steps["Fetch"]),
        "setup_s": 0,
        "post_s": 0,
        "downloaded": 0,
        "uploaded": 0,
    }
    if row == "cargo":
        return result
    name = row.capitalize() + " action"
    result["setup_s"] = seconds(steps[name])
    result["post_s"] = seconds(steps["Post " + name])
    # Both the action's parallel downloader and the SDK log one Cache Size
    # line per archive. The subsequent "downloaded ahead" line is a receipt.
    result["downloaded"] = sum(map(int, re.findall(r"Cache Size: .*?\((\d+) B\)", log)))
    result["uploaded"] = sum(map(int, re.findall(r"Sent (\d+) of \1 \(100\.0%\)", log)))
    restored = re.search(r"Restored mbx cache from (\S+)", log)
    result["restored"] = restored[1] if restored else None
    result["skipped_state"] = "Not downloading the incremental state:" in log
    generation = spec["generation"]
    if case in ("cold", "sibling"):
        saved = re.search(r"Saved mbx target cache (\S+) \(ID (\d+)\)", log)
        if not saved or f"-mbx-{generation}-" not in saved[1]:
            raise ValueError(f"{row}: {case} did not seed a fresh target")
    if case == "cold":
        if restored:
            raise ValueError(f"{row}: cold job reused an existing target")
    elif not restored or f"-mbx-{generation}-" not in restored[1]:
        raise ValueError(f"{row}/{case}: missing or foreign restore")
    else:
        digest = re.search(
            r"Keying the cache on dependencies \((deps-[0-9a-f]+)\)", log
        )
        if not digest or ((digest[1] in restored[1]) != (case != "dependencies")):
            raise ValueError(f"{row}/{case}: unexpected dependency key")
        if spec["suffix"]:
            result["source_job"] = (
                "test-worker" if "test-worker" in restored[1] else "test"
            )
            if case != "dependencies" and result["source_job"] != "test":
                raise ValueError(f"{row}/{case}: restored a different job's target")
    return result


def gh(*args):
    return subprocess.check_output(["gh", *args], text=True, timeout=90)


def api(path, *args):
    return json.loads(gh("api", f"repos/{REPO}/{path}", *args))


def entries(nonce, branch):
    # List by an exact, random prefix, then check the ref and both generated
    # row names again before using any id for cleanup. Never clear by ref.
    prefix = f"linux-x64-mbx-ci-defaults-{nonce}-"
    response = api(f"actions/caches?key={prefix}&per_page=100")
    return [
        entry
        for entry in response["actions_caches"]
        if entry["ref"] == f"refs/heads/{branch}"
        and entry["key"].startswith(
            tuple(prefix + row + "-target-" for row in ROWS[1:])
        )
    ]


def dispatch(branch, sha, experiment):
    run = api(
        f"actions/workflows/{WORKFLOW}/dispatches",
        "-f",
        f"ref={branch}",
        "-f",
        f"inputs[subject]={experiment.split('/')[0]}",
        "-f",
        f"inputs[defaults]={experiment}",
        "-F",
        "return_run_details=true",
    )
    print(experiment, run["html_url"], flush=True)
    endpoint = f"actions/runs/{run['workflow_run_id']}"
    while True:
        time.sleep(15)
        current = api(endpoint)
        if current["status"] == "completed":
            break
    if current["conclusion"] != "success" or current["head_sha"] != sha:
        raise RuntimeError(f"{run['html_url']}: failed or benchmark branch changed")
    jobs = api(f"{endpoint}/jobs?per_page=100")["jobs"]
    return {job["name"].split(" / ")[-1]: job for job in jobs}


def trial(subject, branch, sha):
    nonce = secrets.token_hex(8)
    results = []
    try:
        for case in scenarios(subject):
            experiment = f"{subject}/{case}/{nonce}"
            jobs = dispatch(branch, sha, experiment)
            for spec in plan(experiment):
                job = jobs["defaults-" + spec["row"]]
                log = gh(
                    "api",
                    "--allow-escape-sequences",
                    f"repos/{REPO}/actions/jobs/{job['id']}/logs",
                )
                row = record(spec, job, log)
                results.append(row)
                print(
                    row["row"],
                    row["job_s"],
                    "s",
                    row["downloaded"],
                    "B down",
                    row["uploaded"],
                    "B up",
                    flush=True,
                )
        return results
    finally:
        for entry in entries(nonce, branch):
            gh("api", "-X", "DELETE", f"repos/{REPO}/actions/caches/{entry['id']}")


def summary(trials):
    """Subtract within a trial before taking the median across trials."""
    results = {}
    for case in dict.fromkeys(item["scenario"] for item in trials[0]):
        if case == "sibling":
            continue
        groups = [
            {r["row"]: r for r in trial if r["scenario"] == case} for trial in trials
        ]
        results[case] = {
            "median_job_s": {
                row: statistics.median(group[row]["job_s"] for group in groups)
                for row in ROWS
            },
            "median_candidate_minus_released": {
                metric: statistics.median(
                    group["candidate"][metric] - group["released"][metric]
                    for group in groups
                )
                for metric in ("job_s", "setup_s", "post_s", "downloaded", "uploaded")
            },
        }
    return results


def main():
    if sys.argv[1:2] == ["plan"]:
        print("matrix=" + json.dumps({"include": plan(sys.argv[2])}))
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("subject", choices=SUBJECTS)
    parser.add_argument("--ref", required=True, help="pushed benchmark branch")
    parser.add_argument("--trials", type=int, choices=range(1, 10), default=3)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    # Discover CLI incompatibility before paying for a cold build. The logs
    # contain ANSI command echoes, even when the build uses plain output.
    if "--allow-escape-sequences" not in gh("api", "--help"):
        parser.error("GitHub CLI 2.97.0 or newer is required to read job logs")
    sha = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    if api(f"git/ref/heads/{args.ref}")["object"]["sha"] != sha:
        parser.error("local HEAD and the remote benchmark branch must match")
    if args.output.exists():
        parser.error("choose a new results file")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    results = {"subject": args.subject, "benchmark": sha, "trials": []}
    for _ in range(args.trials):
        results["trials"].append(trial(args.subject, args.ref, sha))
        results["summary"] = summary(results["trials"])
        args.output.write_text(json.dumps(results, indent=2) + "\n")
    print(json.dumps(results["summary"], indent=2))


if __name__ == "__main__":
    main()
