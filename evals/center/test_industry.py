"""No network, credentials, images, or benchmark downloads needed."""

import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from . import catalog, industry
from .worker import Worker, worker_result


class BatchTests(unittest.TestCase):
    def test_early_stop_retains_redacted_commands_and_overrides_gateway_error(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            self.assertEqual(
                worker_result(root, 1, True, None),
                {"status": "fail", "reason": "timeout"},
            )
            partial = {
                "status": "infra",
                "reason": "gateway_error",
                "trajectory": {"extra": {"redacted": True, "reason": "gateway_error"}},
                "evidence": {"exit_codes": "[0,124]"},
            }
            (root / "result.json").write_text(json.dumps(partial))
            result = worker_result(root, 0, False, "call_limit")
            self.assertEqual(result["status"], "fail")
            self.assertEqual(result["reason"], "call_limit")
            self.assertEqual(result["trajectory"]["extra"]["reason"], "call_limit")
            self.assertEqual(result["evidence"], partial["evidence"])
            partial["trajectory"]["extra"]["redacted"] = False
            (root / "result.json").write_text(json.dumps(partial))
            self.assertNotIn("trajectory", worker_result(root, 0, False, "call_limit"))

    @staticmethod
    def suite():
        return {
            "id": "bfcl",
            "name": "Demo",
            "kind": "bfcl",
            "version": "demo",
            "profiles": ["curated"],
            "status": "published",
            "case_ids": ["one"],
            "agents": ["agistack"],
            "count": 1,
        }

    def test_three_attempts_and_no_key_in_exports(self):
        sample = self.suite()
        with (
            tempfile.TemporaryDirectory() as folder,
            patch.object(
                catalog,
                "platform",
                return_value=(catalog.AGENTS, [dict(sample, id="workspace"), sample]),
            ),
            patch.object(
                Worker, "execute", return_value={"status": "pass", "reason": "verified"}
            ) as mocked,
            patch.object(
                catalog,
                "agent_versions",
                side_effect=lambda ids, k: dict.fromkeys(ids, "test"),
            ),
        ):
            output = Path(folder) / "batch"
            self.assertTrue(industry.run(["bfcl"], output, "demo-provider-secret"))
            self.assertEqual(mocked.call_count, 3)
            report = json.loads((output / "bfcl" / "summary.json").read_bytes())
            self.assertEqual(report["passed"], 3)
            self.assertEqual({r["attempt"] for r in report["trials"]}, {1, 2, 3})
            for path in (output / "bfcl").iterdir():
                self.assertNotIn("demo-provider-secret", path.read_text())
            with self.assertRaises(FileExistsError):
                industry.run(["bfcl"], output, "demo-provider-secret")
            self.assertTrue(
                industry.run(["bfcl"], output, "demo-provider-secret", resume=True)
            )
            self.assertEqual(mocked.call_count, 3)
            with self.assertRaises(ValueError):
                industry.run(
                    ["bfcl"], output, "demo-provider-secret", rounds=2, resume=True
                )

            sample["agents"].append("pi")
            paired = Path(folder) / "paired"
            self.assertTrue(
                industry.run(["bfcl"], paired, "secret", agents=["agistack", "pi"])
            )
            self.assertEqual(mocked.call_count, 9)
            comparison = json.loads((paired / "bfcl" / "comparison.json").read_text())
            self.assertEqual(comparison["paired"], 3)
            self.assertEqual(comparison["both_passed"], 3)

    def test_resume_never_replays_an_ambiguous_claim(self):
        suite = self.suite()
        passed = {"status": "pass", "reason": "verified"}
        with (
            tempfile.TemporaryDirectory() as folder,
            patch.object(
                catalog,
                "platform",
                return_value=(catalog.AGENTS, [dict(suite, id="workspace"), suite]),
            ),
            patch.object(catalog, "agent_versions", return_value={"agistack": "v1"}),
            patch.object(Worker, "execute", return_value=passed) as executed,
        ):
            state = Path(folder) / "history"
            output = Path(folder) / "batch"

            def run(resume=False, workers=2):
                return industry.run(
                    ["bfcl"],
                    output,
                    "fixture",
                    control_dir=state,
                    resume=resume,
                    workers=workers,
                )

            with self.assertRaises(ValueError):
                run(workers=3)
            self.assertFalse(output.exists())
            # Simulate shutdown after one durable result and one unpaid-or-paid
            # claim. Only the third trial is safe to execute on restart.
            with patch.object(Worker, "tick", return_value=False):
                self.assertFalse(run())
            with self.assertRaisesRegex(ValueError, "--resume"):
                industry.run(
                    ["bfcl"], Path(folder) / "other", "fixture", control_dir=state
                )
            executed.assert_not_called()
            store = industry.Store(state)
            with store.tx() as db:
                db(
                    "UPDATE eval_trials SET status='pass',reason='verified' WHERE attempt=1"
                )
                db("UPDATE eval_trials SET status='running' WHERE attempt=2")
            with patch.object(
                industry, "ThreadPoolExecutor", wraps=industry.ThreadPoolExecutor
            ) as pool:
                self.assertFalse(run(resume=True, workers=1))
                pool.assert_called_once_with(1)
            self.assertEqual(executed.call_count, 1)
            self.assertEqual(executed.call_args.args[0]["attempt"], 3)
            report = json.loads((output / "bfcl" / "summary.json").read_text())
            self.assertEqual(report["concurrency"], 2)
            self.assertEqual(
                [r["reason"] for r in report["trials"]],
                ["verified", "worker_lost", "verified"],
            )
            self.assertFalse(run(resume=True))
            self.assertEqual(executed.call_count, 1)

    def test_resume_after_completed_suite_keeps_the_later_queue(self):
        sample = dict(self.suite(), agents=["agistack", "pi"])
        terminal = dict(sample, id="terminal", kind="terminal")
        issued = []

        def fake(claim):
            issued.append((claim["spec"]["kind"], claim["agent_id"]))
            if len(issued) == 3:
                raise KeyboardInterrupt()
            return {"status": "pass", "reason": "verified"}

        with (
            tempfile.TemporaryDirectory() as folder,
            patch.object(
                catalog, "platform", return_value=(catalog.AGENTS, [sample, terminal])
            ),
            patch.object(Worker, "execute", side_effect=fake),
            patch.object(
                catalog,
                "agent_versions",
                return_value=dict.fromkeys(sample["agents"], "v1"),
            ),
        ):
            output = Path(folder) / "batch"
            options = {
                "suites": ["bfcl", "terminal"],
                "output": output,
                "key": "fixture",
                "agents": sample["agents"],
                "rounds": 1,
                "workers": 1,
            }
            with self.assertRaises(KeyboardInterrupt):
                industry.run(**options)
            store = industry.Store(output / ".control")
            with store.tx() as db:
                db("UPDATE eval_runs SET heartbeat=0")
                db("UPDATE eval_trials SET lease_until=0 WHERE status='running'")
            self.assertFalse(industry.run(**options, resume=True))
            self.assertEqual(len(issued), 4)
            self.assertEqual(len(set(issued)), 4)
            summary = json.loads((output / "terminal" / "summary.json").read_text())
            self.assertEqual(
                [r["reason"] for r in summary["trials"]], ["worker_lost", "verified"]
            )
