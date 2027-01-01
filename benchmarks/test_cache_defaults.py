import contextlib
import io
import unittest
from unittest.mock import patch

import cache_defaults as bench

NONCE = "abcdef0123456789"


def jobs(subject="guichet", case="cold"):
    return {item["row"]: item for item in bench.plan(f"{subject}/{case}/{NONCE}")}


class PlanTest(unittest.TestCase):
    def test_missing_log_flag_stops_before_dispatch(self):
        args = ["cache_defaults.py", "hk", "--ref", "bench", "--output", "results.json"]
        with (
            patch("sys.argv", args),
            patch.object(bench, "gh", return_value="Usage: gh api") as gh,
            contextlib.redirect_stderr(io.StringIO()) as err,
            self.assertRaises(SystemExit) as failure,
        ):
            bench.main()
        self.assertEqual(failure.exception.code, 2)
        self.assertIn("GitHub CLI 2.97.0", err.getvalue())
        gh.assert_called_once_with("api", "--help")

    def test_matched_commits_isolated_keys_and_separate_saves(self):
        for subject in bench.SUBJECTS:
            with self.subTest(subject=subject):
                for case, sha in bench.scenarios(subject).items():
                    variants = jobs(subject, case)
                    self.assertRegex(sha, r"^[0-9a-f]{40}$")
                    self.assertEqual({v["ref"] for v in variants.values()}, {sha})
                    self.assertEqual(
                        {v["toolchain"] for v in variants.values()}, {bench.TOOLCHAIN}
                    )
                    self.assertEqual(
                        len({v["generation"] for v in variants.values()}), len(variants)
                    )
                    self.assertEqual(
                        variants["candidate"]["save"],
                        case in ("cold", "sibling", "unchanged"),
                    )
                self.assertEqual(
                    jobs(subject),
                    {
                        row: dict(item, scenario="cold")
                        for row, item in jobs(subject, "unchanged").items()
                    },
                )

    def test_worker_seeds_a_newer_sibling_in_the_same_generation(self):
        seed = jobs()["candidate"]
        worker = jobs(case="sibling")["candidate"]
        self.assertEqual(worker["generation"], seed["generation"])
        self.assertEqual((worker["suffix"], seed["suffix"]), ("test-worker", "test"))
        self.assertEqual(jobs("entrepot")["candidate"]["suffix"], "")

    def test_only_fixed_projects_and_cases_can_be_dispatched(self):
        for invalid in [
            f"unknown/cold/{NONCE}",
            f"hk/sibling/{NONCE}",
            f"mise/custom/{NONCE}",
            "hk/edit/",
            "hk/edit/0123456789abcd\nef",
            f"hk/cold/{NONCE}/extra",
        ]:
            with self.assertRaises(ValueError):
                bench.plan(invalid)

    def test_cleanup_scopes_both_cache_prefix_and_ref(self):
        prefix = f"linux-x64-mbx-ci-defaults-{NONCE}-candidate-target-rust-abc"
        mine = {"ref": "refs/heads/bench", "key": prefix}
        others = [
            dict(mine, ref="refs/heads/main"),
            dict(mine, key="foreign-" + prefix),
            dict(mine, key=prefix.replace(NONCE, NONCE + "a")),
            dict(mine, key=prefix.replace("-target-", "-objects-")),
        ]
        with patch.object(
            bench, "api", return_value={"actions_caches": [mine, *others]}
        ):
            self.assertEqual(bench.entries(NONCE, "bench"), [mine])


def timed(name, duration):
    return {
        "name": name,
        "conclusion": "success",
        "started_at": "2027-01-01T00:00:00Z",
        "completed_at": f"2027-01-01T00:00:{duration:02}Z",
    }


class ResultsTest(unittest.TestCase):
    def setUp(self):
        self.job = {
            **timed("defaults-candidate", 40),
            "html_url": "example",
            "steps": [
                timed("Build", 2),
                timed("Fetch", 0),
                timed("Candidate action", 5),
                timed("Post Candidate action", 19),
            ],
        }
        self.spec = jobs(case="unchanged")["candidate"]
        self.key = (
            f"linux-x64-mbx-{self.spec['generation']}-target-rust-abc-test:deps-1234"
        )
        self.log = (
            'echo "benchmark image $ImageOS/$ImageVersion"\n'
            f"benchmark commit {self.spec['ref']}\nbenchmark image ubuntu26/1\n"
            "Keying the cache on dependencies (deps-1234): 2 files\n"
            f"Restored mbx cache from {self.key}\n"
            "Cache Size: ~1 MB (1000000 B)\nCache Size: ~0 MB (10 B)\n"
        )

    def test_post_step_and_prefetched_bytes_count_once(self):
        key = self.key + "-incremental-sha"
        log = (
            self.log + "Cache Size: ~0 MB (830 B)\n"
            f"Restored the incremental state {key}, downloaded ahead\n"
            f"Restored the incremental state from {key}\n"
            "Sent 50 of 90 (55.6%), 0.0 MBs/sec\nSent 90 of 90 (100.0%), 0.0 MBs/sec\n"
        )
        result = bench.record(self.spec, self.job, log)
        self.assertEqual(result["job_s"], 40)
        self.assertEqual(result["post_s"], 19)
        self.assertEqual(result["image"], "ubuntu26/1")
        self.assertEqual(result["downloaded"], 1000840)
        self.assertEqual(result["uploaded"], 90)

    def test_skipping_state_is_a_valid_zero_upload(self):
        log = (
            self.log
            + "Not downloading the incremental state: no workspace unit will be rebuilt\n"
        )
        result = bench.record(self.spec, self.job, log)
        self.assertTrue(result["skipped_state"])
        self.assertEqual(result["uploaded"], 0)

    def test_rejects_misses_wrong_commits_and_unexpected_fallbacks(self):
        for invalid in [
            self.log.replace(self.key, "foreign"),
            self.log.replace(self.key, ""),
            self.log.replace(self.spec["ref"], "another"),
            self.log.replace("(deps-1234)", "(deps-2345)"),
        ]:
            with self.assertRaises(ValueError):
                bench.record(self.spec, self.job, invalid)

    def test_difference_is_paired_before_taking_the_median(self):
        trials = [
            [
                {
                    "row": row,
                    "scenario": "edit",
                    "job_s": seconds,
                    "setup_s": 0,
                    "post_s": 0,
                    "downloaded": 0,
                    "uploaded": 0,
                }
                for row, seconds in zip(bench.ROWS, (10, before, after))
            ]
            for before, after in [(1, 11), (5, 6), (15, 16)]
        ]
        result = bench.summary(trials)["edit"]
        self.assertEqual(result["median_candidate_minus_released"]["job_s"], 1)
