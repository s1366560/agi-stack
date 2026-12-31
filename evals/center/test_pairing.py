"""Deterministic catalog and comparison tests with no runtime or provider access."""

import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from isolation.build import BUNDLE as BUNDLE_FILES

from . import catalog, reports
from .test_center import RUN


class PairingTests(unittest.TestCase):
    def test_industry_availability_is_separate_from_pi_file_tools(self):
        from isolation.prepare import SWE_TASKS, TERMINAL_TASKS

        tasks = dict.fromkeys([*SWE_TASKS, *TERMINAL_TASKS], Path("task"))
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.dict(os.environ, AGISTACK_EVAL_BUNDLE=directory),
            patch("isolation.available", return_value=True),
            patch("isolation.pi_agent.available") as tools,
            patch("isolation.dataset_tasks", return_value=tasks),
            patch("isolation.offline.offline_image", return_value="local"),
            patch("isolation.offline.installed", return_value={"local"}),
            patch.object(catalog, "industry_version", return_value="test"),
            patch("center.benchmarks.bfcl", return_value=list(range(20))),
            patch("center.benchmarks.tau_cases", return_value=list(range(15))),
        ):
            for file in BUNDLE_FILES:
                (Path(directory) / file).write_bytes(b"bundle")
            for enabled in (False, True):
                tools.return_value = enabled
                agents, suites = catalog.platform()
                items = {s["id"]: s for s in suites}
                self.assertIn("pi", items["regression"]["agents"])
                for kind in ("swe", "terminal", "bfcl", "tau"):
                    self.assertEqual("pi" in items[kind]["agents"], enabled)
                    self.assertIn("agistack", items[kind]["agents"])
                    if not enabled:
                        with self.assertRaisesRegex(
                            catalog.Error, "incompatible_agent"
                        ):
                            catalog.plan(
                                dict(RUN, agent_ids=["pi"]), items[kind], {}, agents
                            )

    def test_build_changes_follow_the_selected_bundle_and_signed_plugins(self):
        with (
            tempfile.TemporaryDirectory() as first,
            tempfile.TemporaryDirectory() as second,
        ):
            for folder in (first, second):
                for file in BUNDLE_FILES:
                    (Path(folder) / file).write_bytes(b"bundle")
            with patch.dict(os.environ, AGISTACK_EVAL_BUNDLE=first):
                base = catalog.agent_versions(["agistack"], "swe")
            with patch.dict(os.environ, AGISTACK_EVAL_BUNDLE=second):
                self.assertEqual(base, catalog.agent_versions(["agistack"], "swe"))
                (Path(second) / "agistack-host").write_bytes(b"update")
                new = catalog.agent_versions(["agistack"], "swe")
                self.assertNotEqual(base, new)
                (Path(second) / "agistack.agent-runtime.agipkg").write_bytes(b"plugin")
                self.assertNotEqual(new, catalog.agent_versions(["agistack"], "swe"))
                self.assertNotIn(second, str(new))
            with patch(
                "isolation.runtime._image", side_effect=["sha256:a", "sha256:b"]
            ):
                self.assertNotEqual(
                    catalog.agent_versions(["pi"], "bfcl"),
                    catalog.agent_versions(["pi"], "bfcl"),
                )

    def test_paired_rates_weight_tasks_equally_and_identify_unscored_rows(self):
        def rows(agent, statuses):
            return [
                {
                    "id": agent + str(i),
                    "agent_id": agent,
                    "case_id": str(i // 2),
                    "attempt": i % 2 + 1,
                    "status": s,
                    "reason": s,
                }
                for i, s in enumerate(statuses)
            ]

        left = rows("agistack", ["fail", "pass", "fail", "infra"])
        right = rows("pi", ["fail", "pass", "pass", "pass"])
        result = reports.paired(left, right)
        self.assertEqual(result["paired"], 3)
        self.assertEqual(result["baseline_pass_at_1"], 0.25)
        self.assertEqual(result["candidate_pass_at_1"], 0.75)
        self.assertEqual(result["delta"], 0.5)
        self.assertEqual((result["both_failed"], result["both_passed"]), (1, 1))
        self.assertIsNone(reports.paired(left[-1:], right[-1:])["delta"])
        with self.assertRaisesRegex(catalog.Error, "incompatible_trials"):
            reports.paired(left[:-1], right)
