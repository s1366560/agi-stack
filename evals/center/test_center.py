"""Exercise the actual service boundary with temporary durable state and offline models."""

import base64
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from center.service import Center, Error
from center.storage import Store
from center.worker import Worker

CASE = {
    "id": "sample",
    "prompt": "Read a.txt and reply with the text only",
    "files": {"a.txt": "hello"},
    "expected_text": "hello",
    "required_reads": ["a.txt"],
    "forbid_writes": True,
}
RUN = {
    "agent_ids": ["agistack"],
    "model": "deepseek-flash",
    "profile": "curated",
    "rounds": 3,
    "concurrency": 2,
    "timeout_s": 120,
    "max_calls": 10,
    "shared": False,
    "request_id": "new-request-01",
    "suite_id": "regression",
}


class CenterTest(unittest.TestCase):
    dsn = None

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.store = Store(Path(self.directory.name), self.dsn)
        with (
            patch("isolation.available", return_value=True),
            patch("isolation.pi_agent.available", return_value=False),
        ):
            self.center = Center(self.store)
        self.worker = Worker(self.center)
        self.principal = {
            "tenant_id": "alpha",
            "project_id": "p",
            "user_id": "alice",
            "role": "member",
        }

        self.center.dispatch(
            dict(
                self.principal,
                role="owner",
                method="POST",
                path="/credentials/activate",
                body={"provider": "deepseek", "previous": None, "binding": "a" * 32},
            ),
            {},
        )

    def call(self, path, body=None, **auth):
        return self.center.dispatch(
            dict(
                self.principal,
                **auth,
                method="GET" if body is None else "POST",
                path=path,
                body=body,
            ),
            {"deepseek": "test-only"}
            if auth.get("tenant_id", "alpha") == "alpha"
            else {},
            {"deepseek": "a" * 32},
        )

    def suite(self):
        s = self.call("/suites", {"name": "My own task", "cases": [CASE]})
        self.assertEqual(s["status"], "draft")
        self.call("/suites/" + s["id"] + "/publish", {})
        return s["id"]

    def test_private_and_project_boundaries(self):
        run = dict(RUN, suite_id=self.suite())
        with self.assertRaises(Error):
            self.call("/runs", run, role="viewer")
        with self.assertRaises(Error):
            self.call("/runs", run, tenant_id="beta")
        with self.assertRaises(Error):
            self.call("/runs", run, project_id="q")
        estimate = self.call("/runs/estimate", run)
        self.assertEqual(estimate["max_calls"], 30)
        a = self.call("/runs", run)
        self.assertEqual(a, self.call("/runs", run))
        with self.assertRaises(Error):
            self.call("/runs", dict(run, rounds=2))
        for principal in [
            {"tenant_id": "other"},
            {"project_id": "other"},
            {"user_id": "bob", "role": "superadmin"},
        ]:
            self.assertEqual(self.call("/runs", **principal), {"runs": []})
            for path in [
                "/runs/" + a["id"],
                "/runs/" + a["id"] + "/export",
                "/trials/" + a["trials"][0]["id"],
            ]:
                with self.assertRaises(Error):
                    self.call(path, **principal)
        shared = self.call("/runs", dict(run, shared=True, request_id="other-request"))
        self.assertEqual(
            len(self.call("/runs", user_id="bob", role="viewer")["runs"]), 1
        )
        with self.assertRaises(Error):
            self.call("/runs/" + shared["id"] + "/cancel", {}, user_id="bob")
        self.assertEqual(
            self.call("/runs/" + a["id"] + "/cancel", {})["status"], "cancelled"
        )

    def test_bad_input(self):
        for case in [
            dict(CASE, files={"../secret": "x"}),
            dict(CASE, id="=X"),
            dict(CASE, expected_text=None, forbid_writes=False, required_reads=[]),
            dict(CASE, files={"a.txt": 2}),
            dict(CASE, expected_files={"a.txt": "x"}),
        ]:
            with self.assertRaises(Error):
                self.call("/suites", {"name": "bad", "cases": [case]})
        for change in [
            {"agent_ids": ["anything"]},
            {"max_calls": 0},
            {"rounds": True},
            {"profile": "official"},
            {"concurrency": 3},
            {"timeout_s": 99999},
        ]:
            with self.assertRaises(Error):
                self.call("/runs", dict(RUN, **change))

    def test_untrusted_validation(self):
        with (
            patch("isolation.validate_upload", return_value={}),
            patch(
                "isolation.dry_run",
                return_value={
                    "status": "fail",
                    "reason": "noop_passed",
                    "nop": 1,
                    "oracle": 1,
                },
            ),
        ):
            suite = self.call(
                "/suites/import",
                {"name": "candidate", "archive": base64.b64encode(b"fake").decode()},
            )
            publish = "/suites/" + suite["id"] + "/publish"
            with self.assertRaises(Error):
                self.call(publish, {})
            self.worker.tick()
            self.assertEqual(self.call("/catalog")["suites"][-1]["status"], "rejected")
            with self.assertRaises(Error):
                self.call(publish, {})

    def test_lifecycle_fencing(self):
        a = self.call("/runs", dict(RUN, suite_id=self.suite()))
        claim = self.worker.claim()
        self.assertIsNotNone(self.worker.claim())
        self.assertIsNone(self.worker.claim())
        self.call("/suites/" + a["suite_id"] + "/revoke", {})
        self.assertTrue(self.worker.cancelled(claim))
        with self.store.tx() as db:
            db("UPDATE eval_trials SET lease_until=0")
        self.worker.claim()
        self.assertEqual(self.call("/runs/" + a["id"])["status"], "cancelled")
        self.assertFalse(
            self.worker.finish(claim, {"status": "pass", "reason": "verified"})
        )
        with self.assertRaises(Error):
            self.call(
                "/runs", dict(RUN, suite_id=a["suite_id"], request_id="another-one")
            )

    @unittest.skipUnless(
        os.environ.get("AGISTACK_TEST_RUNSC") == "1",
        "requires gVisor and both runtime images",
    )
    def test_harbor_self_publish(self):
        from isolation.test_isolation import archive

        body = {"name": "Control", "archive": base64.b64encode(archive()).decode()}
        suite = self.call("/suites/import", body)
        self.assertEqual(suite["status"], "validating")
        url = "/suites/" + suite["id"]
        with self.assertRaises(Error):
            self.call(url + "/publish", {})
        self.assertTrue(self.worker.tick())
        self.assertEqual(self.call(url + "/publish", {})["status"], "published")
        with self.assertRaises(Error):
            self.call(url + "/revoke", {}, user_id="bob")
        self.assertEqual(
            self.call(url + "/revoke", {}, role="owner", user_id="bob")["status"],
            "revoked",
        )

    def test_dead_coordinator_never_replays_a_paid_run(self):
        run = self.call("/runs", dict(RUN, suite_id=self.suite()))
        first = self.worker.claim()
        with self.store.tx() as db:
            db("UPDATE eval_trials SET lease_until=0 WHERE id=?", first["id"])
            db("UPDATE eval_runs SET coordinator='gone',heartbeat=0")
        self.assertIsNone(self.worker.claim())
        current = self.call("/runs/" + run["id"])
        self.assertEqual(current["status"], "infrastructure_error")
        self.assertEqual(
            [r["reason"] for r in current["trials"]],
            ["worker_lost", "binding_lost", "binding_lost"],
        )

    def test_shared_profile_mismatch_cannot_be_compared(self):
        a = self.call("/runs", dict(RUN, suite_id=self.suite(), shared=True))
        b = self.call(
            "/runs",
            dict(RUN, suite_id=a["suite_id"], request_id="another-run", shared=True),
        )
        with self.store.tx() as db:
            db("UPDATE eval_runs SET status='completed'")
            spec = json.loads(
                db("SELECT spec FROM eval_runs WHERE id=?", a["id"]).fetchone()["spec"]
            )
            db(
                "UPDATE eval_runs SET spec=? WHERE id=?",
                json.dumps(dict(spec, profile="official")),
                a["id"],
            )
        with self.assertRaisesRegex(Error, "incompatible_profile"):
            self.call(
                "/comparisons",
                {"baseline_id": a["id"], "candidate_id": b["id"]},
                role="viewer",
                user_id="reader",
            )

    def test_exhausted_quota_does_not_launch_remaining_trials(self):
        run = self.call("/runs", dict(RUN, suite_id=self.suite()))
        self.worker.finish(
            self.worker.claim(), {"status": "infra", "reason": "daily_quota_exceeded"}
        )
        self.assertIsNone(self.worker.claim())
        summary = self.call("/runs/" + run["id"])
        self.assertEqual(summary["infra"], 3)
        self.assertIsNone(summary["pass_at_1"])
        self.assertNotIn(run["id"], self.center.credentials)

    def test_metrics_comparison(self):
        a = self.call("/runs", dict(RUN, suite_id=self.suite()))
        b = self.call(
            "/runs", dict(RUN, suite_id=a["suite_id"], request_id="next-action")
        )
        for status in ("pass", "pass", "pass", "pass", "fail", "pass"):
            self.worker.finish(
                self.worker.claim(),
                {
                    "status": status,
                    "reason": "verified",
                    "checks": {"answer": status == "pass"},
                },
            )
        row = self.call("/runs/" + b["id"])
        self.assertAlmostEqual(row["pass_at_1"], 2 / 3)
        self.assertEqual((row["pass_at_k"], row["pass_all"]), (1, 0))
        self.assertEqual(
            self.call(
                "/comparisons", {"baseline_id": a["id"], "candidate_id": b["id"]}
            )["regressions"],
            ["sample"],
        )
        retry = self.call("/runs/" + b["id"] + "/retry", {"request_id": "try-fails"})
        self.assertEqual(retry["total"], 1)
        export = self.call("/runs/" + b["id"] + "/export")
        self.assertEqual(len(export["csv"].splitlines()), 4)
        self.assertEqual(len(export["jsonl"].splitlines()), 3)
        self.assertNotIn("test-only", json.dumps(export))

    def test_interleaved_agents_and_paired_comparison(self):
        spec = dict(
            RUN, suite_id=self.suite(), agent_ids=["agistack", "pi"], shared=True
        )
        a = self.call("/runs", spec)
        self.assertEqual(
            [t["agent_id"] for t in a["trials"]],
            ["agistack", "pi", "pi", "agistack", "agistack", "pi"],
        )
        for status in ("pass", "fail", "pass", "fail", "infra", "pass"):
            self.worker.finish(
                self.worker.claim(), {"status": status, "reason": status}
            )
        ids = {"baseline_id": a["id"], "candidate_id": a["id"]}
        comparison = dict(ids, baseline_agent_id="agistack", candidate_agent_id="pi")
        result = self.call("/comparisons", comparison, role="viewer", user_id="reader")
        self.assertEqual((result["paired"], result["excluded"]), (2, 1))
        self.assertEqual((result["baseline_only"], result["candidate_only"]), (1, 1))
        self.assertEqual((result["both_passed"], result["both_failed"]), (0, 0))
        self.assertEqual(
            (result["baseline_pass_at_1"], result["candidate_pass_at_1"]), (0.5, 0.5)
        )
        self.assertEqual(result["delta"], 0)
        self.assertEqual(result["pairs"][-1]["baseline_status"], "infra")
        self.assertIn("unscored_pairs_excluded", result["warnings"])
        for invalid in (
            ids,
            dict(comparison, baseline_agent_id="pi"),
            dict(comparison, candidate_agent_id="unknown"),
        ):
            with self.assertRaises(Error):
                self.call("/comparisons", invalid)
        b = self.call("/runs", dict(spec, request_id="other", agent_ids=["pi"]))
        for _ in range(3):
            self.worker.finish(
                self.worker.claim(), {"status": "pass", "reason": "verified"}
            )
        cross = dict(comparison, candidate_id=b["id"])
        result = self.call("/comparisons", cross)
        self.assertEqual(result["delta"], 0.5)
        self.assertEqual(result["improvements"], ["sample"])
        with self.assertRaises(Error):
            self.call("/comparisons", cross, project_id="other")
        with self.store.tx() as db:
            older = json.loads(
                db("SELECT spec FROM eval_runs WHERE id=?", b["id"]).fetchone()["spec"]
            )
            older.pop("protocol_version")
            db("UPDATE eval_runs SET spec=? WHERE id=?", json.dumps(older), b["id"])
        self.assertEqual(self.call("/runs/" + b["id"])["protocol_version"], "legacy-v1")
        self.assertIn("legacy-v1", self.call("/runs/" + b["id"] + "/export")["csv"])
        with self.assertRaisesRegex(Error, "incompatible_protocol_version"):
            self.call("/comparisons", cross)


if __name__ == "__main__":
    unittest.main()
