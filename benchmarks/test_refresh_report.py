import contextlib
import io
import json
import tempfile
import unittest
from pathlib import Path

import refresh_report


def cell(tool: str, *trials: float, misses: int | None = None) -> dict[str, object]:
    """A published cell: the median trial, every trial, and a miss count."""
    durations = [int(trial * 1e9) for trial in trials]
    result: dict[str, object] = {
        "tool": tool,
        "wall_duration_ns": sorted(durations)[len(durations) // 2],
        "wall_durations_ns": durations,
    }
    if misses is not None:
        result["stats"] = {"misses": misses}
    return result


def scenario(name: str, *cells: dict[str, object], kind: str = "build") -> dict[str, object]:
    return {"scenario": name, "kind": kind, "results": list(cells), "skipped": []}


def results(*scenarios: dict[str, object], mbx: str = "2.0.0", **metadata: object) -> dict[str, object]:
    return {
        "subject": "hk",
        "revision": "a" * 40,
        "toolchain": "1.94.0",
        "versions": {"mbx": mbx, "kache": "kache 2.5.1"},
        "scenarios": list(scenarios),
        **metadata,
    }


class ReadTest(unittest.TestCase):
    def test_a_small_move_is_noise_however_tight_the_trials(self) -> None:
        before, now = cell("mbx", 10.0, 10.0, 10.0), cell("mbx", 11.0, 11.0, 11.0)

        self.assertEqual(refresh_report.read(before, now, None, None), "within noise")

    def test_a_move_of_exactly_the_threshold_is_noise_in_both_directions(self) -> None:
        middle = cell("mbx", 10.0, 10.0, 10.0)
        up, down = cell("mbx", 11.5, 11.5, 11.5), cell("mbx", 8.5, 8.5, 8.5)

        self.assertEqual(refresh_report.read(middle, up, None, None), "within noise")
        self.assertEqual(refresh_report.read(middle, down, None, None), "within noise")

    def test_a_move_one_nanosecond_past_the_threshold_is_named(self) -> None:
        middle = cell("mbx", 10.0, 10.0, 10.0)
        up, down = cell("mbx", 11.5, 11.5, 11.5), cell("mbx", 8.5, 8.5, 8.5)
        for moved, step in ((up, 1), (down, -1)):
            moved["wall_duration_ns"] += step  # type: ignore[operator]
            moved["wall_durations_ns"] = [moved["wall_duration_ns"]] * 3

        self.assertEqual(refresh_report.read(middle, up, None, None), "slower")
        self.assertEqual(refresh_report.read(middle, down, None, None), "faster")

    def test_a_large_move_is_noise_while_the_trials_overlap(self) -> None:
        before, now = cell("mbx", 9.0, 10.0, 13.0), cell("mbx", 12.5, 13.0, 14.0)

        self.assertEqual(refresh_report.read(before, now, None, None), "within noise")

    def test_a_large_move_clear_of_the_trials_is_named(self) -> None:
        slow, fast = cell("mbx", 12.5, 13.0, 14.0), cell("mbx", 9.0, 10.0, 10.5)

        self.assertEqual(refresh_report.read(fast, slow, None, None), "slower")
        self.assertEqual(refresh_report.read(slow, fast, None, None), "faster")

    def test_a_move_the_control_also_made_follows_the_control(self) -> None:
        before, now = cell("mbx", 10.0, 10.0, 10.0), cell("mbx", 12.0, 12.0, 12.0)
        cargo_before, cargo_now = cell("cargo", 20.0), cell("cargo", 25.0)

        self.assertEqual(
            refresh_report.read(before, now, cargo_before, cargo_now), "follows the control"
        )

    def test_a_control_that_moved_less_or_the_other_way_does_not_excuse_the_row(self) -> None:
        before, now = cell("mbx", 10.0, 10.0, 10.0), cell("mbx", 12.0, 12.0, 12.0)

        self.assertEqual(
            refresh_report.read(before, now, cell("cargo", 20.0), cell("cargo", 21.0)), "slower"
        )
        self.assertEqual(
            refresh_report.read(before, now, cell("cargo", 20.0), cell("cargo", 15.0)), "slower"
        )

    def test_a_row_with_nothing_published_is_new(self) -> None:
        self.assertEqual(refresh_report.read(None, cell("mbx", 1.0), None, None), "new")


class CompareTest(unittest.TestCase):
    def test_reports_a_slowdown_with_how_far_the_control_moved(self) -> None:
        published = results(scenario("commit", cell("cargo", 20.0), cell("mbx", 10.0, 10.0, 10.0)))
        refreshed = results(scenario("commit", cell("cargo", 21.0), cell("mbx", 12.0, 12.0, 12.0)))

        section, findings, _ = refresh_report.compare("hk", published, refreshed)

        self.assertIn("| commit | 10.0 s | 12.0 s | +20% | cargo +5% | - | slower |", section)
        self.assertEqual(len(findings), 1)
        self.assertIn("**hk commit**: mbx took 12.0 s, up from 10.0 s (+20%)", findings[0])
        self.assertIn("Its control: cargo +5%.", findings[0])

    def test_does_not_call_a_control_that_sped_up_a_smaller_move(self) -> None:
        published = results(scenario("commit", cell("cargo", 20.0), cell("mbx", 10.0, 10.0, 10.0)))
        refreshed = results(scenario("commit", cell("cargo", 14.0), cell("mbx", 12.0, 12.0, 12.0)))

        _, findings, _ = refresh_report.compare("hk", published, refreshed)

        self.assertEqual(len(findings), 1)
        self.assertTrue(findings[0].endswith("Its control: cargo -30%."), findings[0])

    def test_the_contention_batch_is_read_against_the_unscheduled_run(self) -> None:
        published = results(
            scenario("contention", cell("mbx-unscheduled", 50.0), cell("mbx", 30.0), kind="contention")
        )
        refreshed = results(
            scenario("contention", cell("mbx-unscheduled", 65.0), cell("mbx", 36.0), kind="contention")
        )

        section, findings, _ = refresh_report.compare("hk", published, refreshed)

        self.assertIn(
            "| contention | 30.0 s | 36.0 s | +20% | unscheduled +30% | - | follows the control |",
            section,
        )
        self.assertEqual(findings, [])

    def test_reports_new_misses_even_when_the_timing_held(self) -> None:
        published = results(scenario("warm", cell("mbx", 1.25, misses=0)))
        refreshed = results(scenario("warm", cell("mbx", 1.25, misses=1)))

        section, findings, _ = refresh_report.compare("hk", published, refreshed)

        self.assertIn("| warm | 1.25 s | 1.25 s | 0% | - | 0 to 1 | within noise |", section)
        self.assertEqual(
            findings,
            [
                "**hk warm**: mbx missed the cache once, up from 0. "
                "A miss count does not depend on the runner's speed."
            ],
        )

    def test_reports_a_tool_that_newly_beats_mbx_in_every_trial(self) -> None:
        published = results(
            scenario("warm", cell("mbx", 3.9, 4.2, 4.5), cell("kache", 3.5, 4.0, 4.3))
        )
        refreshed = results(
            scenario("warm", cell("mbx", 4.2, 4.2, 4.5), cell("kache", 2.5, 2.6, 3.0))
        )

        _, findings, _ = refresh_report.compare("hk", published, refreshed)

        self.assertEqual(
            findings,
            [
                "**hk warm**: kache is ahead of mbx in every trial (2.60 s against 4.20 s). "
                "On the site now it is not."
            ],
        )

    def test_says_nothing_of_a_tool_that_already_led_or_only_ties(self) -> None:
        led = scenario("edit", cell("mbx", 3.0, 3.1, 3.2), cell("cargo", 2.0, 2.1, 2.2))
        tie = scenario("warm", cell("mbx", 1.2, 1.3, 1.5), cell("kache", 1.1, 1.2, 1.3))

        _, findings, _ = refresh_report.compare("hk", results(led, tie), results(led, tie))

        self.assertEqual(findings, [])

    def test_a_scenario_the_site_does_not_have_is_new(self) -> None:
        refreshed = results(scenario("worktree", cell("cargo", 22.0), cell("mbx", 1.5, misses=0)))

        section, findings, _ = refresh_report.compare("hk", results(), refreshed)

        self.assertIn("| worktree | - | 1.50 s | - | - | 0 | new |", section)
        self.assertEqual(findings, [])

    def test_names_what_else_changed_between_the_runs(self) -> None:
        published = results(mbx="1.19.0", revision="b" * 40)
        published["versions"]["kache"] = "kache 0.26.3"  # type: ignore[index]

        section, _, _ = refresh_report.compare("aube", published, results())

        self.assertEqual(section[0], "### aube: mbx 1.19.0 to 2.0.0")
        self.assertIn("the pinned aube revision moved (`bbbbbbbb` to `aaaaaaaa`)", section[2])
        self.assertIn("kache went from 0.26.3 to 2.5.1", section[2])

    def test_a_subject_with_nothing_published_is_all_new(self) -> None:
        refreshed = results(scenario("warm", cell("mbx", 1.0, misses=0)))

        section, findings, _ = refresh_report.compare("hk", None, refreshed)

        self.assertEqual(section[0], "### hk: mbx 2.0.0, first measurement")
        self.assertIn("| warm | - | 1.00 s | - | - | 0 | new |", section)
        self.assertEqual(findings, [])


class BodyTest(unittest.TestCase):
    def write(self, root: Path, published: dict[str, object], refreshed: dict[str, object]) -> str:
        for directory, result in (("published", published), ("refreshed", refreshed)):
            (root / directory).mkdir()
            for name in refresh_report.SUBJECT_FILES.values():
                (root / directory / name).write_text(json.dumps(result), encoding="utf-8")
        for subject in refresh_report.SUBJECT_FILES:
            (root / "summaries" / subject).mkdir(parents=True)
            (root / "summaries" / subject / "real-world.md").write_text(
                f"## Real-world benchmark: {subject}\n", encoding="utf-8"
            )
        return refresh_report.body(
            root / "published", root / "refreshed", root / "summaries", "https://example.test/run"
        )

    def test_leads_with_the_findings_and_folds_the_full_tables_away(self) -> None:
        published = results(scenario("commit", cell("mbx", 10.0, 10.0, 10.0)), mbx="1.32.0")
        refreshed = results(scenario("commit", cell("mbx", 12.0, 12.0, 12.0)))

        with tempfile.TemporaryDirectory() as directory:
            body = self.write(Path(directory), published, refreshed)

        look = body.index("### Needs a look")
        table = body.index("### hk: mbx 1.32.0 to 2.0.0")
        folded = body.index("<summary>Every tool in every hk scenario</summary>")
        self.assertLess(look, table)
        self.assertLess(table, folded)
        self.assertIn("- **hk commit**: mbx took 12.0 s, up from 10.0 s (+20%)", body)
        self.assertIn("## Real-world benchmark: aube", body)
        self.assertIn("[run](https://example.test/run)", body)

    def test_says_so_when_nothing_stands_out(self) -> None:
        same = results(scenario("commit", cell("mbx", 10.0, 10.0, 10.0)))

        with tempfile.TemporaryDirectory() as directory:
            body = self.write(Path(directory), same, same)

        self.assertIn("Nothing stands out", body)
        self.assertIn("### hk: mbx 2.0.0, measured again", body)

    def test_gives_no_all_clear_when_nothing_was_compared(self) -> None:
        refreshed = results(scenario("commit", cell("mbx", 10.0, 10.0, 10.0)))

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            body = self.write(root, refreshed, refreshed)
            for name in refresh_report.SUBJECT_FILES.values():
                (root / "published" / name).unlink()
            first = refresh_report.body(
                root / "published", root / "refreshed", root / "summaries", "https://example.test/run"
            )
            (root / "published" / "results.json").write_text("{not json", encoding="utf-8")
            (root / "published" / "results-aube.json").write_text(
                json.dumps(refreshed), encoding="utf-8"
            )
            warnings = io.StringIO()
            with contextlib.redirect_stderr(warnings):
                broken = refresh_report.body(
                    root / "published", root / "refreshed", root / "summaries", "https://example.test/run"
                )
                (root / "published" / "results.json").write_text('{"versions": {}}', encoding="utf-8")
                wrong_shape = refresh_report.body(
                    root / "published", root / "refreshed", root / "summaries", "https://example.test/run"
                )
                (root / "published" / "results.json").write_text(
                    '{"versions": {"mbx": "1.9.0"}, "scenarios": "broken"}', encoding="utf-8"
                )
                not_a_list = refresh_report.body(
                    root / "published", root / "refreshed", root / "summaries", "https://example.test/run"
                )
        self.assertEqual(warnings.getvalue().count("::warning::"), 3)

        self.assertIn("Nothing stands out", body)
        self.assertIn("Nothing was compared for hk or aube", first)
        self.assertNotIn("Nothing stands out", first)
        self.assertIn("### hk: mbx 2.0.0, first measurement", first)
        for text in (broken, wrong_shape, not_a_list):
            # Rows of a file that was there are not new.
            self.assertIn("| commit | - | 10.0 s | - | - | - | not compared |", text)
            self.assertIn("\n1 not compared. The published results for this subject", text)
            # aube was compared and is clear; hk was not, and says so.
            self.assertIn("Nothing was compared for hk:", text)
            self.assertIn("Nothing stands out", text)
            self.assertIn("### hk: mbx 2.0.0, nothing to compare with", text)
            self.assertIn("The published results for this subject could not be read", text)
            self.assertIn("### aube: mbx 2.0.0, measured again", text)

    def test_gives_no_all_clear_when_no_scenario_is_shared(self) -> None:
        published = results(scenario("warm", cell("mbx", 10.0, 10.0, 10.0)))
        refreshed = results(scenario("commit", cell("mbx", 10.0, 10.0, 10.0)))

        with tempfile.TemporaryDirectory() as directory:
            body = self.write(Path(directory), published, refreshed)

        self.assertIn("Nothing was compared for hk or aube: the published results are missing,", body)
        self.assertIn("| commit | - | 10.0 s | - | - | - | new |", body)
        self.assertNotIn("Nothing stands out", body)

    def test_a_slowdown_with_no_control_says_it_has_none(self) -> None:
        published = results(scenario("warm", cell("mbx", 10.0, 10.0, 10.1)))
        refreshed = results(scenario("warm", cell("mbx", 12.0, 12.0, 12.1)))

        _, findings, matched = refresh_report.compare("hk", published, refreshed)

        self.assertEqual(matched, 1)
        self.assertEqual(len(findings), 1)
        self.assertTrue(
            findings[0].endswith("This row has no control, so the move may be the runner's."),
            findings[0],
        )

    def test_one_unreadable_published_row_costs_only_that_row(self) -> None:
        broken = cell("mbx", 3.0, 3.0, 3.0)
        del broken["wall_duration_ns"]
        published = results(
            scenario("warm", broken),
            scenario("commit", cell("mbx", 10.0, 10.0, 10.1), cell("cargo", 20.0, 20.0, 20.1)),
            mbx="1.9.0",
        )
        refreshed = results(
            scenario("warm", cell("mbx", 3.0, 3.0, 3.0)),
            scenario("commit", cell("mbx", 13.0, 13.0, 13.1), cell("cargo", 20.0, 20.0, 20.1)),
        )

        section, findings, matched = refresh_report.compare("hk", published, refreshed)

        self.assertEqual(matched, 1)
        self.assertEqual(section[0], "### hk: mbx 1.9.0 to 2.0.0")
        self.assertTrue(section[2].startswith("1 not compared, 1 slower. "), section[2])
        self.assertIn("| warm | - | 3.00 s | - | - | - | not compared |", section)
        self.assertEqual(
            findings[0],
            "**hk warm**: the published row could not be read, so this row was not compared.",
        )
        self.assertTrue(findings[1].startswith("**hk commit**: mbx took 13.0 s, up from 10.0 s (+30%)"))
        self.assertEqual(len(findings), 2)

    def test_unreadable_rows_are_not_called_new(self) -> None:
        broken = cell("mbx", 3.0, 3.0, 3.0)
        del broken["wall_duration_ns"]
        published = results(scenario("warm", broken, cell("kache", 4.0, 4.0, 4.0)))
        refreshed = results(scenario("warm", cell("mbx", 3.0, 3.0, 3.0), cell("kache", 2.0, 2.0, 2.0)))

        with tempfile.TemporaryDirectory() as directory:
            body = self.write(Path(directory), published, refreshed)
        look = body[body.index("### Needs a look") : body.index("### hk:")]

        self.assertIn("Nothing was compared for hk or aube: the published results are missing,", look)
        self.assertNotIn("is new", look)
        self.assertNotIn("Nothing stands out", look)
        self.assertIn(
            "kache is ahead of mbx in every trial (2.00 s against 3.00 s). "
            "The published row could not be read, so this may not be new.",
            look,
        )
        self.assertNotIn("The site has no earlier number", look)

    def test_an_unreadable_file_does_not_claim_no_earlier_number(self) -> None:
        refreshed = results(scenario("warm", cell("mbx", 3.0, 3.0, 3.0), cell("kache", 2.0, 2.0, 2.0)))

        _, findings, matched = refresh_report.compare("hk", None, refreshed, unreadable=True)
        _, first, _ = refresh_report.compare("hk", None, refreshed)

        self.assertEqual(matched, 0)
        self.assertEqual(
            findings,
            [
                "**hk warm**: kache is ahead of mbx in every trial (2.00 s against 3.00 s). "
                "The published row could not be read, so this may not be new."
            ],
        )
        # With nothing published at all, the row is new and there is no earlier number.
        self.assertTrue(first[0].endswith("The site has no earlier number for this pair."))

    def test_a_malformed_published_entry_costs_only_itself(self) -> None:
        published = results(
            scenario("commit", cell("mbx", 10.0, 10.0, 10.1), cell("cargo", 20.0, 20.0, 20.1)),
            mbx="1.9.0",
        )
        published["scenarios"].insert(0, None)  # type: ignore[union-attr]
        refreshed = results(
            scenario("warm", cell("mbx", 3.0, 3.0, 3.0)),
            scenario("commit", cell("mbx", 13.0, 13.0, 13.1), cell("cargo", 20.0, 20.0, 20.1)),
        )

        section, findings, matched = refresh_report.compare("hk", published, refreshed)

        self.assertEqual(matched, 1)
        self.assertEqual(section[0], "### hk: mbx 1.9.0 to 2.0.0")
        self.assertEqual(
            findings[0],
            "**hk**: 1 published scenario entry could not be read, so a row that was among "
            "them reads as new.",
        )
        self.assertTrue(findings[1].startswith("**hk commit**: mbx took 13.0 s, up from 10.0 s (+30%)"))
        self.assertEqual(len(findings), 2)

    def test_infinite_or_null_published_results_cost_only_their_row(self) -> None:
        infinite = cell("mbx", 3.0, 3.0, 3.0)
        infinite["wall_duration_ns"] = float("inf")
        null_results = scenario("warm")
        null_results["results"] = None
        for broken in (scenario("warm", infinite), null_results):
            published = results(broken, scenario("commit", cell("mbx", 10.0, 10.0, 10.1)), mbx="1.9.0")
            refreshed = results(
                scenario("warm", cell("mbx", 3.0, 3.0, 3.0)),
                scenario("commit", cell("mbx", 13.0, 13.0, 13.1)),
            )

            section, findings, matched = refresh_report.compare("hk", published, refreshed)

            self.assertEqual(matched, 1)
            self.assertIn("| warm | - | 3.00 s | - | - | - | not compared |", section)
            self.assertEqual(
                findings[0],
                "**hk warm**: the published row could not be read, so this row was not compared.",
            )
            self.assertTrue(findings[1].startswith("**hk commit**: mbx took 13.0 s, up from 10.0 s (+30%)"))

    def test_a_published_file_without_its_mbx_version_is_still_compared(self) -> None:
        published = results(scenario("commit", cell("mbx", 10.0, 10.0, 10.1)))
        del published["versions"]
        refreshed = results(scenario("commit", cell("mbx", 13.0, 13.0, 13.1)))

        section, findings, matched = refresh_report.compare("hk", published, refreshed)

        self.assertEqual(matched, 1)
        self.assertEqual(section[0], "### hk: mbx 2.0.0, published version not recorded")
        self.assertEqual(len(findings), 1)

    def test_an_unreadable_refreshed_row_is_still_fatal(self) -> None:
        broken = cell("mbx", 3.0, 3.0, 3.0)
        del broken["wall_duration_ns"]
        published = results(scenario("warm", cell("mbx", 3.0, 3.0, 3.0)))

        with tempfile.TemporaryDirectory() as directory, self.assertRaises(KeyError):
            self.write(Path(directory), published, results(scenario("warm", broken)))

    def test_a_refreshed_duration_that_is_not_a_usable_number_is_fatal(self) -> None:
        published = results(scenario("warm", cell("mbx", 3.0, 3.0, 3.0)))
        for value in (float("inf"), float("nan"), 0, "3000000000", None):
            broken = cell("mbx", 3.0, 3.0, 3.0)
            broken["wall_duration_ns"] = value
            refreshed = results(scenario("warm", broken))

            # Not blamed on the published row, with or without one to compare.
            for old in (published, None):
                with self.assertRaises((ValueError, TypeError)) as raised:
                    refresh_report.compare("hk", old, refreshed)
                self.assertIn("refreshed warm: mbx has the duration", str(raised.exception))

    def test_a_published_file_holding_null_is_unreadable_not_missing(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "results.json"
            missing = refresh_report.load_published(path)
            path.write_text("null", encoding="utf-8")
            null = refresh_report.load_published(path)

        self.assertEqual(missing, (None, False))
        self.assertEqual(null, (None, True))

    def test_a_malformed_refreshed_file_is_still_fatal(self) -> None:
        same = results(scenario("commit", cell("mbx", 10.0, 10.0, 10.0)))

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.write(root, same, same)
            (root / "refreshed" / "results.json").write_text("{not json", encoding="utf-8")
            with self.assertRaises(json.JSONDecodeError):
                refresh_report.body(
                    root / "published", root / "refreshed", root / "summaries", "https://example.test/run"
                )

    def test_the_clear_report_does_not_deny_a_slowdown_the_control_shared(self) -> None:
        published = results(scenario("commit", cell("cargo", 20.0), cell("mbx", 10.0, 10.0, 10.0)))
        refreshed = results(scenario("commit", cell("cargo", 25.0), cell("mbx", 12.0, 12.0, 12.0)))

        with tempfile.TemporaryDirectory() as directory:
            body = self.write(Path(directory), published, refreshed)

        self.assertIn("| commit | 10.0 s | 12.0 s | +20% | cargo +25% | - | follows the control |", body)
        self.assertIn(
            "no mbx row slowed by more than 15%, clear of its trials, without its control slowing as far",
            body,
        )


if __name__ == "__main__":
    unittest.main()
