"""Tests own_linux.py against a made-up GitHub, without waiting."""

import contextlib
import io
import os
import unittest
from unittest import mock

import own_linux

START = 1_800_000_000


def stamp(seconds):
    return own_linux.datetime.datetime.fromtimestamp(
        START + seconds, own_linux.datetime.timezone.utc
    ).strftime("%Y-%m-%dT%H:%M:%SZ")


def job(status, conclusion=None, admitted=None):
    steps = [{"name": "Admitted", "conclusion": admitted}] if admitted else []
    return {"status": status, "conclusion": conclusion, "steps": steps, "html_url": "URL"}


QUEUED = job("queued")
ASKING = job("in_progress")
TAKEN = job("in_progress", admitted="success")
REFUSED = job("completed", "success", "skipped")
SKIPPED = job("completed", "skipped")
PASSED = job("completed", "success", "success")
FAILED = job("completed", "failure", "success")


class OwnLinux(unittest.TestCase):
    def setUp(self):
        self.now = START + 5
        self.own_created = 0
        self.changes = []
        for patch in (
            mock.patch.dict(
                os.environ,
                GITHUB_REPOSITORY="o/r",
                GITHUB_RUN_ID="1",
                GITHUB_EVENT_NAME="push",
                HEAD_SHA="abc",
            ),
            mock.patch.object(own_linux, "api", self.api),
            mock.patch.object(own_linux.time, "time", lambda: self.now),
            mock.patch.object(own_linux.time, "sleep", self.sleep),
        ):
            patch.start()
            self.addCleanup(patch.stop)

    def sleep(self, seconds):
        self.now += seconds
        self.assertLess(self.now, START + 3600, "waits forever")

    def api(self, path):
        if "own-linux.yml" in path:
            if self.own_created is None:
                return {"workflow_runs": []}
            created = stamp(self.own_created)
            return {"workflow_runs": [{"id": 2, "created_at": created, "run_started_at": created}]}
        if path.endswith("runs/1"):
            return {"created_at": stamp(0)}
        # The latest (second, jobs) that has come.
        states = [jobs for second, jobs in self.changes if START + second <= self.now]
        return {"jobs": [{"name": n, **j} for n, j in zip(own_linux.JOBS, states[-1])]}

    def test_each_job_goes_its_own_way(self):
        self.changes = [(0, (ASKING, QUEUED, ASKING)), (20, (TAKEN, REFUSED, PASSED))]
        self.assertEqual(own_linux.route(), ["lint", "linux-musl"])
        self.assertLess(self.now, START + 30)

    def test_a_machine_that_is_off_costs_two_minutes(self):
        self.changes = [(0, (QUEUED, QUEUED, QUEUED))]
        self.assertEqual(own_linux.route(), [])
        self.assertLess(self.now, START + 125)

    def test_a_job_that_starts_at_the_deadline_is_seen(self):
        self.changes = [(0, (TAKEN, QUEUED, QUEUED)), (95, (TAKEN, TAKEN, QUEUED))]
        self.assertEqual(own_linux.route(), ["lint", "linux"])

    def test_skipped_jobs_need_no_wait(self):
        self.changes = [(0, (SKIPPED, SKIPPED, SKIPPED))]
        self.assertEqual(own_linux.route(), [])
        self.assertEqual(self.now, START + 5)

    def test_a_run_of_an_earlier_event_does_not_count(self):
        self.own_created = -600
        self.assertEqual(own_linux.route(), [])
        self.own_created = None
        self.assertEqual(own_linux.route(), [])

    def result(self, *names):
        with contextlib.redirect_stdout(io.StringIO()):
            return own_linux.result(list(names))

    def test_result_waits_and_only_looks_at_its_jobs(self):
        self.changes = [(0, (TAKEN, QUEUED, TAKEN)), (400, (PASSED, QUEUED, FAILED))]
        self.assertTrue(self.result("lint"))
        self.assertGreater(self.now, START + 400)
        self.assertFalse(self.result("lint", "linux-musl"))

    def test_a_refused_repeat_is_not_a_pass(self):
        self.changes = [(0, (REFUSED, PASSED, PASSED))]
        self.assertFalse(self.result("lint"))
        self.own_created = None
        self.assertFalse(self.result("linux"))


if __name__ == "__main__":
    unittest.main()
