"""The same metering tests run on SQLite and an optional ephemeral PostgreSQL cluster."""

import json
import os
import tempfile
import threading
import unittest
from http.client import HTTPConnection
from http.server import ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch

from .__main__ import Handler
from .gateway import Gateway, settle
from .service import Center, Error
from .storage import Store
from .test_center import RUN
from .worker import Worker

ROOT = Path(__file__).resolve().parents[2]


def reply(tokens=True):
    response = {
        "model": RUN["model"],
        "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
    }
    if tokens:
        response.update(
            usage={"prompt_tokens": 200, "prompt_cache_hit_tokens": 100, "completion_tokens": 12}
        )
    return response


class GatewayTests(unittest.TestCase):
    def setUp(self):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        self.root = Path(d.name)
        self.store = Store(self.root)
        self.auth = {"tenant_id": "alpha", "project_id": "p", "user_id": "owner", "role": "owner"}
        self.body = {"model": RUN["model"], "messages": [{"role": "user", "content": "Hello"}]}

    def start(self):
        with patch("isolation.available", return_value=True):
            self.c = Center(self.store)
        self.msg = dict(
            self.auth, method="POST", path="/runs", body=dict(RUN, suite_id="workspace", max_calls=2)
        )
        self.ids = self.c.dispatch(
            dict(
                self.auth,
                method="POST",
                path="/credentials/activate",
                body={"provider": "deepseek", "previous": None, "binding": "a" * 32},
            ),
            {},
        )
        self.run_id = self.c.dispatch(self.msg, {"deepseek": "private-token"}, self.ids)["id"]
        self.worker = Worker(self.c)
        self.claim = self.worker.claim()
        self.gw = Gateway(self.c, self.claim)

    def test_limit_and_accounting(self):
        self.start()
        with patch("agistack.meter.Meter._post", side_effect=[reply(), reply(False)]) as post:
            self.gw.complete(self.body)
            self.gw.complete(self.body, "supervisor")
            with self.assertRaisesRegex(RuntimeError, "call_limit"):
                self.gw.complete(self.body)
            self.assertEqual(post.call_count, 2)
        result = self.c.dispatch(dict(self.auth, method="GET", path="/runs/" + self.run_id), {})
        self.assertEqual(result["calls"], 2)
        self.assertIsNone(result["cost_usd"])
        self.assertNotIn("private-token", json.dumps(result))
        self.assertNotIn(b"private-token", (self.root / "evals.db").read_bytes())

    def test_agent_budget_counts_other_roles_and_never_changes_simulator(self):
        self.start()
        self.claim["spec"].update(kind="tau", profile="adapted")
        with patch("agistack.meter.Meter._post", side_effect=[reply(), reply()]) as post:
            self.gw.complete(self.body, "simulator")
            self.gw.complete(self.body)
            simulated, agent = [c.args[0]["messages"] for c in post.call_args_list]
        self.assertEqual(len(self.body["messages"]), 1)
        self.assertEqual(simulated, self.body["messages"])
        self.assertEqual(agent[:-1], simulated)
        self.assertEqual(agent[-1]["role"], "system")
        self.assertIn("1 of 2", agent[-1]["content"])
        self.assertIn("2048", agent[-1]["content"])
        self.assertNotIn("private-token", str(agent))

    def test_revocation_blocks_dispatch(self):
        self.start()
        self.c.dispatch(
            dict(
                self.auth,
                method="POST",
                path="/credentials/activate",
                body={"provider": "deepseek", "previous": "a" * 32, "binding": None},
            ),
            {},
        )
        with patch("agistack.meter.Meter._post") as post:
            with self.assertRaisesRegex(RuntimeError, "lease_lost"):
                self.gw.complete(self.body)
            post.assert_not_called()

    def test_other_host_rotation_rejects_stale_writes_and_delayed_runs(self):
        self.start()
        with patch("isolation.available", return_value=True):
            other = Center(self.store)
        change = dict(
            self.auth,
            method="POST",
            path="/credentials/activate",
            body={"provider": "deepseek", "previous": self.ids["deepseek"], "binding": "b" * 32},
        )
        updated = other.dispatch(change, {})
        with self.assertRaisesRegex(Error, "binding_changed"):
            self.c.dispatch(change, {})
        create = dict(self.msg, body=dict(self.msg["body"], request_id="delayed"))
        with self.assertRaisesRegex(Error, "binding_changed"):
            self.c.dispatch(create, {"deepseek": "stale"}, self.ids)
        self.assertTrue(self.worker.cancelled(self.claim))
        self.assertEqual(other.dispatch(create, {"deepseek": "current"}, updated)["status"], "queued")

    def test_loopback_requires_host_token(self):
        self.start()
        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as httpd:
            httpd.center = self.c
            httpd.auth = b"Bearer fake-control"
            thread = threading.Thread(target=httpd.serve_forever, daemon=True)
            thread.start()
            try:
                for valid in (False, True):
                    conn = HTTPConnection(*httpd.server_address, timeout=5)
                    conn.request(
                        "POST",
                        "/internal/v1/evals",
                        json.dumps(dict(self.auth, method="GET", path="/catalog")),
                        {
                            "Authorization": "Bearer fake-control" if valid else "",
                            "X-Evals-Providers": "deepseek",
                            "X-Evals-DeepSeek-Id": "a" * 32,
                        },
                    )
                    resp = conn.getresponse()
                    self.assertEqual(resp.status, 200 if valid else 403)
                    if valid:
                        self.assertEqual(json.load(resp)["providers"], ["deepseek"])
                    conn.close()
            finally:
                httpd.shutdown()

    @unittest.skipUnless(os.environ.get("EVAL_TEST_PG"), "install pgserver, psycopg, moto[s3]")
    def test_pg_governance_and_s3(self):
        import boto3
        import pgserver
        import psycopg
        from moto import mock_aws

        with pgserver.get_server(self.root / "pg") as server, mock_aws():
            dsn = server.get_uri()
            sql = next((ROOT / "crates/storage-pg/migrations").glob("*governance*.sql")).read_text()
            with psycopg.connect(dsn) as conn:
                conn.execute(
                    "CREATE TABLE tenants(id TEXT PRIMARY KEY,status TEXT); INSERT INTO tenants VALUES('alpha','active')"
                )
                conn.execute(
                    sql[
                        sql.index("CREATE TABLE IF NOT EXISTS tenant_quota_policies") : sql.index(
                            "CREATE TABLE IF NOT EXISTS platform_audit_events"
                        )
                    ]
                )
                conn.execute("""INSERT INTO tenant_quota_policies(tenant_id,limits_json,updated_by,updated_at_ms)
                            VALUES('alpha','{"max_monthly_model_tokens":10000}','owner',0)""")
            boto3.client("s3", region_name="us-east-1").create_bucket(Bucket="tenant-evaluation")
            self.store = Store(self.root, dsn, "tenant-evaluation")
            self.start()
            with patch("agistack.meter.Meter._post", return_value=reply()):
                self.gw.complete(self.body)
                with self.store.tx() as db:
                    call = db("SELECT id FROM eval_model_calls").fetchone()
                    settle(
                        db,
                        self.claim,
                        call["id"],
                        RUN["model"],
                        {"input_tokens": 200, "output_tokens": 12},
                    )
                    self.assertEqual(
                        db("SELECT SUM(total_delta) AS n FROM usage_rollups_hourly").fetchone()["n"], 212
                    )
                    self.assertEqual(
                        db("SELECT state FROM quota_reservations").fetchone()["state"], "committed"
                    )
                    db(
                        """UPDATE tenant_quota_policies SET limits_json='{"max_monthly_model_tokens":212}'"""
                    )
                with self.assertRaisesRegex(RuntimeError, "token_quota_exceeded"):
                    self.gw.complete(self.body)
            self.worker.finish(
                self.claim, {"status": "pass", "reason": "verified", "trajectory": {"redacted": True}}
            )
            response = self.c.dispatch(
                dict(self.auth, method="GET", path="/trials/" + self.claim["id"]), {}
            )
            self.assertEqual(json.loads(response["trajectory"]), {"redacted": True})
            with self.store.tx() as db:
                db("UPDATE eval_artifacts SET expires=0")
            self.store.prune()
            self.assertNotIn("Contents", self.store.s3.list_objects_v2(Bucket=self.store.bucket))
