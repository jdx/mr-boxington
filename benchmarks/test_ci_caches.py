import contextlib
import io
import json
import re
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import ci_caches
import real_world

WORKFLOWS = Path(__file__).resolve().parent.parent / ".github" / "workflows"
SECOND = 1_000_000_000
KACHE_REPORT = (
    "  Hit rate  99.8%  924 of 926 crates from cache, 2 compiled, 9 not cached\n"
)


def record(row, case, trial, *, restore, build, image="ubuntu26/1", units=5, **extra):
    return {
        "kind": "job",
        "schema": 1,
        "subject": "hk",
        "row": row,
        "case": case,
        "trial": trial,
        "restore_ns": restore * SECOND,
        "fetch_ns": 2 * SECOND,
        "build_ns": build * SECOND,
        "compiled_units": units,
        "image": image,
        "cpu": "AMD EPYC 7763 64-Core Processor",
        "cpus": 4,
        "memory_kb": 16_373_000,
        "root_device": "/dev/sda1",
        "free_bytes": 90_000_000_000,
        "versions": {
            "rustc": "rustc 1.100.1 (20ddd0171 2026-11-25)",
            "cargo": "cargo 1.100.1 (0123abc 2026-11-20)",
            "tool": {"mbx": "mbx 2.0.0", "kache": "kache 2.5.0"}.get(row, ""),
        },
        "tool_report": KACHE_REPORT if row == "kache" else "",
        "workflow_run": "1",
        **extra,
    }


def run(trials=3, overrides=None):
    """A complete run: every row seeded and measured `trials` times."""
    builds = {"cargo": 80, "rust-cache": 12, "kache": 30, "mbx": 4}
    overrides = overrides or {}
    records = []
    for row in ci_caches.ROWS:
        if row != "cargo":
            records.append(
                record(row, ci_caches.SEED, 0, restore=1, build=90, units=400)
            )
        for case in ci_caches.CASES:
            for trial in range(1, trials + 1):
                records.append(
                    record(
                        row,
                        case,
                        trial,
                        restore=0 if row == "cargo" else 6,
                        build=builds[row] + trial,
                        units=400 if row in ("cargo", "kache") else 5,
                        **overrides.get((row, case, trial), {}),
                    )
                )
    return records


def cell(results, case, tool):
    scenario = next(s for s in results["scenarios"] if s["scenario"] == f"ci-{case}")
    return next(c for c in scenario["results"] if c["tool"] == tool)


class PlanTest(unittest.TestCase):
    def test_names_the_commits_real_world_pins(self) -> None:
        outputs = ci_caches.plan("hk", 5)

        self.assertEqual(outputs["repository"], "jdx/hk")
        self.assertEqual(outputs["parent"], real_world.SUBJECTS["hk"]["parent"])
        self.assertEqual(outputs["child"], real_world.SUBJECTS["hk"]["child"])
        self.assertEqual(json.loads(outputs["rows"]), list(ci_caches.ROWS))
        self.assertEqual(json.loads(outputs["trials"]), [1, 2, 3, 4, 5])

    def test_refuses_a_subject_it_does_not_pin(self) -> None:
        with self.assertRaisesRegex(ValueError, "unknown subject"):
            ci_caches.plan("bench-ci-caches:hk; rm -rf /", 5)

    def test_refuses_too_few_trials_to_show_a_range(self) -> None:
        with self.assertRaisesRegex(ValueError, "trials"):
            ci_caches.plan("hk", 2)


class WorkflowPinTest(unittest.TestCase):
    PINS = "".join(
        f"        uses: {action}@{'a' * 40} # {version}\n"
        for action, version in (
            ("actions/checkout", "v7.0.1"),
            ("Swatinem/rust-cache", "v2.9.3"),
            ("kunobi-ninja/kache-action", "v1"),
            ("jdx/mr-boxington-action", "v1.10.1"),
        )
    )

    def test_reads_each_action_version_from_its_pin(self) -> None:
        self.assertEqual(
            ci_caches.action_versions(self.PINS),
            (
                {
                    "mr-boxington-action": "1.10.1",
                    "rust-cache": "2.9.3",
                    "kache-action": "v1",
                },
                [],
            ),
        )

    def test_fails_an_action_pinned_at_two_versions(self) -> None:
        versions, failures = ci_caches.action_versions(
            self.PINS + self.PINS.replace("v1.10.1", "v1.10.2")
        )

        self.assertIsNone(versions["mr-boxington-action"])
        self.assertEqual(
            failures,
            ["expected one pinned version of mr-boxington-action, found 1.10.1, 1.10.2"],
        )

    def test_ignores_a_commented_out_pin(self) -> None:
        old = f"        # uses: Swatinem/rust-cache@{'b' * 40} # v2.9.2\n"

        self.assertEqual(
            ci_caches.action_versions(old + self.PINS),
            ci_caches.action_versions(self.PINS),
        )
        # Nor does it stand in for the version the active pin leaves out.
        versions, failures = ci_caches.action_versions(
            old + self.PINS.replace(" # v2.9.3", "")
        )
        self.assertIsNone(versions["rust-cache"])
        self.assertEqual(len(failures), 1)

    def test_fails_an_action_when_one_of_its_pins_names_no_version(self) -> None:
        versions, failures = ci_caches.action_versions(
            self.PINS + f"      - uses: Swatinem/rust-cache@{'b' * 40}\n"
        )

        self.assertIsNone(versions["rust-cache"])
        self.assertEqual(
            failures,
            [
                "expected one pinned version of rust-cache, "
                "found a pin without a version, 2.9.3"
            ],
        )

    def test_fails_an_action_whose_comment_is_not_a_version(self) -> None:
        versions, failures = ci_caches.action_versions(
            self.PINS.replace("# v2.9.3", "# pinned for now")
        )

        self.assertIsNone(versions["rust-cache"])
        self.assertEqual(len(failures), 1)

    def test_reads_a_pin_whatever_the_case_of_its_action(self) -> None:
        versions, failures = ci_caches.action_versions(
            self.PINS + f"        uses: Swatinem/Rust-Cache@{'b' * 40} # v2.9.4\n"
        )

        self.assertIsNone(versions["rust-cache"])
        self.assertEqual(
            failures, ["expected one pinned version of rust-cache, found 2.9.3, 2.9.4"]
        )

    def test_still_writes_the_results_of_a_run_whose_pin_names_no_version(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            workflow = root / "job.yml"
            workflow.write_text(self.PINS.replace(" # v2.9.3", ""), encoding="utf-8")
            (root / "records").mkdir()
            for number, document in enumerate(run()):
                (root / "records" / f"{number}.json").write_text(
                    json.dumps(document), encoding="utf-8"
                )
            command = ["ci_caches.py", "collect", "--subject", "hk", "--trials", "3"]
            command += ["--records", str(root / "records")]
            command += ["--output", str(root / "results.json")]
            command += ["--summary", str(root / "summary.md")]
            with (
                mock.patch.object(ci_caches, "JOB_WORKFLOW", workflow),
                mock.patch("sys.argv", command),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                status = ci_caches.main()
            results = json.loads((root / "results.json").read_text(encoding="utf-8"))
            summary = (root / "summary.md").read_text(encoding="utf-8")

        failure = (
            "expected one pinned version of rust-cache, found a pin without a version"
        )
        self.assertEqual(status, 1)
        self.assertFalse(results["passed"])
        self.assertEqual(results["failures"], [failure])
        self.assertIsNone(results["versions"]["rust-cache"])
        self.assertIn(failure, summary)

    def test_publishes_the_versions_the_workflow_pins(self) -> None:
        workflow = (WORKFLOWS / "bench-ci-caches-job.yml").read_text()
        pinned, failures = ci_caches.action_versions(workflow)
        published = ci_caches.summarize("hk", run(), {}, trials=3)["versions"]

        self.assertEqual(failures, [])
        for action, version in pinned.items():
            self.assertEqual(published[action], version)

    def test_the_workflow_offers_every_subject(self) -> None:
        workflow = (WORKFLOWS / "bench-ci-caches.yml").read_text()
        options = re.search(r"options: \[([^\]]+)\]", workflow)

        self.assertIsNotNone(options)
        self.assertEqual(
            sorted(o.strip() for o in options.group(1).split(",")),
            sorted(ci_caches.SUBJECTS),
        )


class SummarizeTest(unittest.TestCase):
    def test_charges_each_row_its_restore_its_fetch_and_its_build(self) -> None:
        results = ci_caches.summarize("hk", run(), {}, trials=3)

        self.assertTrue(results["passed"], results["failures"])
        mbx = cell(results, "commit", "mbx")
        self.assertEqual(mbx["wall_durations_ns"], [13 * SECOND, 14 * SECOND, 15 * SECOND])
        self.assertEqual(mbx["wall_duration_ns"], 14 * SECOND)
        self.assertEqual(mbx["restore_duration_ns"], 6 * SECOND)
        self.assertEqual(mbx["fetch_duration_ns"], 2 * SECOND)
        self.assertEqual(mbx["build_duration_ns"], 6 * SECOND)
        cargo = cell(results, "commit", "cargo")
        self.assertEqual(cargo["restore_duration_ns"], 0)
        # Cargo downloads the sources in its fetch, and waits for it too.
        self.assertEqual(cargo["wall_duration_ns"], (2 + 82) * SECOND)
        self.assertEqual(results["versions"]["mbx"], "mbx 2.0.0")
        self.assertEqual(results["toolchain"], "1.100.1")

    def test_leaves_out_jobs_on_another_image_for_every_caching_row(self) -> None:
        other = {"image": "ubuntu26/0"}
        records = run(
            trials=4,
            overrides={
                ("rust-cache", "commit", 2): other,
                ("mbx", "commit", 3): other,
                ("cargo", "commit", 1): other,
            },
        )

        results = ci_caches.summarize("hk", records, {}, trials=4)

        self.assertTrue(results["passed"], results["failures"])
        self.assertEqual(cell(results, "commit", "rust-cache")["trials"], 3)
        self.assertEqual(cell(results, "commit", "rust-cache")["excluded_trials"], 1)
        self.assertEqual(cell(results, "commit", "mbx")["trials"], 3)
        # Plain Cargo restores nothing, so no image can spoil its job.
        self.assertEqual(cell(results, "commit", "cargo")["trials"], 4)
        notes = next(
            s["notes"] for s in results["scenarios"] if s["scenario"] == "ci-commit"
        )
        self.assertTrue(any(n.startswith("rust-cache: 3 of 4 jobs") for n in notes))
        self.assertTrue(any(n.startswith("mbx: 3 of 4 jobs") for n in notes))

    def test_fails_a_cell_left_with_too_few_jobs(self) -> None:
        other = {"image": "ubuntu26/0"}
        records = run(overrides={("kache", "no-change", 1): other})

        results = ci_caches.summarize("hk", records, {}, trials=3)

        self.assertFalse(results["passed"])
        self.assertIn("no-change/kache: 2 usable jobs, fewer than 3", results["failures"])

    def test_fails_a_job_that_restored_nothing_on_the_saving_image(self) -> None:
        records = run(
            overrides={("rust-cache", "no-change", 2): {"compiled_units": 400}}
        )

        results = ci_caches.summarize("hk", records, {}, trials=3)

        self.assertFalse(results["passed"])
        self.assertIn(
            "no-change/rust-cache: trial 2 restored nothing on the image that saved its cache",
            results["failures"],
        )

    def test_fails_when_a_job_left_no_record(self) -> None:
        records = [
            r
            for r in run()
            if (r["row"], r["case"], r["trial"]) != ("mbx", "commit", 3)
        ]

        results = ci_caches.summarize("hk", records, {}, trials=3)

        self.assertFalse(results["passed"])
        self.assertIn("commit/mbx: 2 of 3 jobs left a record", results["failures"])

    def test_notes_cache_sizes_and_first_builds(self) -> None:
        caches = {"rust-cache": 367_000_000, "kache": 346_000_000, "mbx": 547_000_000}

        results = ci_caches.summarize("hk", run(), caches, trials=3)

        first, second = (s["notes"] for s in results["scenarios"])
        self.assertIn(
            "Saved cache entries: rust-cache 367 MB, kache 346 MB, mbx 547 MB.", first
        )
        self.assertIn(
            "First build, with nothing to restore (one job each): "
            "rust-cache 93.0s, kache 93.0s, mbx 93.0s.",
            first,
        )
        self.assertFalse(any(n.startswith("Saved cache entries") for n in second))
        self.assertEqual(cell(results, "commit", "mbx")["cache_bytes"], 547_000_000)
        self.assertIn(
            "In the median job, Cargo compiled 5 packages under rust-cache; "
            "kache answered 924 of 926 compiler calls from its cache; "
            "Cargo compiled 5 packages under mbx.",
            second,
        )
        self.assertEqual(
            results["notes"],
            [
                "Of the 24 measured jobs, 24 ran with 4 CPUs and 16 GB; "
                "24 had their root disk on /dev/sda. They ran on 1 CPU model."
            ],
        )


class KacheCountsTest(unittest.TestCase):
    def test_reads_hits_and_cacheable_compiles_from_the_report(self) -> None:
        report = (
            "kache · last build session · full report\n"
            "\n"
            "Builds\n"
            "  Hit rate     99.8%    1,924 of 1,926 crates from cache, 2 compiled, 9 not cached\n"
            "  By time      71.0%    compile time served from cache\n"
        )

        self.assertEqual(ci_caches.kache_counts(report), (1924, 1926))

    def test_has_no_counts_without_a_report(self) -> None:
        self.assertIsNone(ci_caches.kache_counts(""))
        self.assertIsNone(ci_caches.kache_counts(None))

    def test_a_kache_job_with_no_hits_restored_nothing(self) -> None:
        miss = {
            "tool_report": "  Hit rate  0.0%  0 of 926 crates from cache, 935 compiled"
        }

        results = ci_caches.summarize(
            "hk", run(overrides={("kache", "commit", 1): miss}), {}, trials=3
        )

        self.assertIn(
            "commit/kache: trial 1 restored nothing on the image that saved its cache",
            results["failures"],
        )


    def test_a_kache_job_without_a_readable_report_is_not_accepted(self) -> None:
        # `kache stats` failing leaves its error text, or nothing, in the
        # record. Neither says the cache was restored.
        for report in ("", "error: no build session found\n"):
            with self.subTest(report=report):
                broken = {("kache", "no-change", 2): {"tool_report": report}}

                results = ci_caches.summarize(
                    "hk", run(overrides=broken), {}, trials=3
                )

                self.assertFalse(results["passed"])
                self.assertIn(
                    "no-change/kache: trial 2 left no kache report to read its "
                    "cache hits from",
                    results["failures"],
                )

    def test_a_kache_job_with_far_fewer_hits_is_counted_and_shown_both_ways(
        self,
    ) -> None:
        fewer = {
            "tool_report": "  Hit rate  37.9%  351 of 926 crates from cache, 578 compiled"
        }

        results = ci_caches.summarize(
            "hk", run(overrides={("kache", "no-change", 1): fewer}), {}, trials=3
        )

        self.assertTrue(results["passed"], results["failures"])
        # Restore 6, fetch 2, build 30 + trial: 39, 40 and 41 seconds.
        self.assertEqual(cell(results, "no-change", "kache")["trials"], 3)
        self.assertEqual(
            cell(results, "no-change", "kache")["wall_duration_ns"], 40 * SECOND
        )
        first, second = (s["notes"] for s in results["scenarios"])
        self.assertIn(
            "kache: 1 of 3 jobs answered far fewer compiler calls from its cache "
            "(351 of 926) than the rest. They are counted. Without them the "
            "median is 40.5s over 2 jobs.",
            first,
        )
        self.assertFalse(any(n.startswith("kache: ") for n in second))

    def test_a_kache_job_with_hits_is_accepted(self) -> None:
        results = ci_caches.summarize("hk", run(), {}, trials=3)

        self.assertTrue(results["passed"], results["failures"])
        self.assertEqual(
            cell(results, "no-change", "kache")["stats"], {"hits": 924, "lookups": 926}
        )


class LoadTest(unittest.TestCase):
    def test_reads_job_records_and_sums_each_rows_cache_entries(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "record-mbx-commit-1").mkdir()
            (root / "record-mbx-commit-1" / "record.json").write_text(
                json.dumps(record("mbx", "commit", 1, restore=6, build=5))
            )
            (root / "record-mbx-cache").mkdir()
            (root / "record-mbx-cache" / "cache.json").write_text(
                json.dumps(
                    {
                        "kind": "cache",
                        "row": "mbx",
                        "entries": [
                            {"key": "a", "ref": "r", "size_in_bytes": 500},
                            {"key": "a-source-times", "ref": "r", "size_in_bytes": 7},
                        ],
                    }
                )
            )

            records, caches = ci_caches.load(root)

        self.assertEqual([r["row"] for r in records], ["mbx"])
        self.assertEqual(caches, {"mbx": 507})


class MarkdownTest(unittest.TestCase):
    def test_lists_every_cell_with_its_range(self) -> None:
        summary = ci_caches.markdown(ci_caches.summarize("hk", run(), {}, trials=3))

        self.assertIn("PASSED", summary)
        self.assertIn(
            "| mbx | 14.0s | 13.0s to 15.0s | 6.0s | 2.0s | 6.0s | 3 |", summary
        )


if __name__ == "__main__":
    unittest.main()
