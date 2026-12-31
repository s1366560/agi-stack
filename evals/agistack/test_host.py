"""Local-only adapter checks. Build the signed bundle to enable the real Host test."""

import json
import os
import sqlite3
import tempfile
import time
import unittest
from contextlib import closing
from pathlib import Path
from unittest.mock import patch

from . import host
from .meter import serve

BUNDLE = Path(
    os.environ.get(
        "AGISTACK_EVAL_BUNDLE",
        Path(__file__).resolve().parents[2] / "target" / "agistack-eval",
    )
)


class HostTests(unittest.TestCase):
    @unittest.skipUnless((BUNDLE / "agistack-host").exists(), "build signed bundle")
    def test_benchmark_header_only_describes_available_tools(self):
        requests = []

        def scripted(body):
            requests.append(body)
            message = {"role": "assistant", "content": "done"}
            if len(requests) == 1:
                message.update(
                    content="",
                    tool_calls=[
                        {
                            "type": "function",
                            "id": "probe",
                            "function": {"name": "eval_probe", "arguments": "{}"},
                        }
                    ],
                )
            return {
                "model": "mock",
                "choices": [
                    {
                        "index": 0,
                        "message": message,
                        "finish_reason": "tool_calls" if len(requests) == 1 else "stop",
                    }
                ],
            }

        with tempfile.TemporaryDirectory() as tmp, serve(scripted) as (url, token):
            response = host.run_host(
                bundle=BUNDLE,
                workspace=Path(tmp),
                prompt="Submit one action.",
                base_url=url,
                token=token,
                model="mock",
                eval_tools=[
                    {
                        "name": "eval_probe",
                        "description": "Probe",
                        "input_schema": {"type": "object", "properties": {}},
                    }
                ],
            )
        self.assertEqual([t["name"] for t in response["tool_calls"]], ["eval_probe"])
        self.assertEqual(len(requests), 2)
        for body in requests:
            self.assertEqual(
                [f["function"]["name"] for f in body["tools"]], ["eval_probe"]
            )
            self.assertNotIn("report_delivery", str(body["messages"]))

    def test_cli_stop_reasons_are_preserved_without_diagnostic_text(self):
        import sys

        for message, reason in (
            ("is paused (awaiting_human)", "awaiting_human"),
            ("is paused (awaiting_user)", "awaiting_user"),
            ("did not complete (max_tokens)", "turn_max_tokens"),
        ):
            with self.subTest(reason=reason), tempfile.TemporaryDirectory() as tmp:
                cmd = [sys.executable, "-c", f"raise SystemExit('private: {message}.')"]
                with self.assertRaises(host.TurnStopped) as stopped:
                    host._invoke(cmd, {}, tmp, time.monotonic() + 10)
                self.assertEqual(stopped.exception.reason, reason)
                self.assertNotIn("private", str(stopped.exception))

    def test_reject_non_meter_urls(self):
        for url in (
            "https://example.org/v1",
            "http://127.0.0.1:9000@remote/v1",
            "http://127.0.0.1:5000/v1?token=x",
            "http://127.0.0.1/v1",
        ):
            with self.subTest(url=url), self.assertRaises(ValueError):
                host._local_gateway(url)

    def test_unexpected_or_missing_route_is_not_a_score(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "trial.db"
            with closing(sqlite3.connect(path)) as db, db:
                db.execute(
                    "CREATE TABLE segment_events(seq INTEGER, envelope_json TEXT)"
                )
                with self.assertRaisesRegex(RuntimeError, "Missing"):
                    host._trace(path, "mock")
                row = {
                    "payload": {
                        "type": "request_header",
                        "data": {"header": {"provider": "local", "model": "echo"}},
                    }
                }
                db.execute("INSERT INTO segment_events VALUES(0,?)", (json.dumps(row),))
            with self.assertRaisesRegex(RuntimeError, "Unexpected"):
                host._trace(path, "mock")

    def test_only_local_token_reaches_model_process(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "workspace").mkdir()
            (root / "trusted_publishers.json").write_text("[]")
            environments = []

            def fake_host(command, env, cwd, deadline):
                environments.append(dict(env))
                self.assertNotIn("synthetic-token", str(command))
                with closing(
                    sqlite3.connect(Path(env["HOME"]) / "data" / "agistack.db")
                ) as db:
                    if len(environments) == 1:
                        db.execute(
                            "CREATE TABLE runtime_settings(namespace, value_json, updated_at_ms)"
                        )
                        return b""
                    binding = db.execute(
                        "SELECT value_json FROM runtime_settings"
                    ).fetchone()[0]
                    self.assertNotIn("synthetic-token", binding)
                    self.assertEqual(
                        json.loads(binding)["provider"], "openai_compatible"
                    )
                    return b'{"reason":"accepted"}'

            with (
                patch.object(host, "_invoke", fake_host),
                self.assertRaisesRegex(RuntimeError, "did not complete"),
            ):
                host.run_host(
                    bundle=root,
                    workspace=root / "workspace",
                    prompt="test",
                    base_url="http://127.0.0.1:1234/v1",
                    model="mock",
                    token="synthetic-token",
                )
            first, second = environments
            self.assertNotIn("OPENAI_COMPATIBLE_API_KEY", first)
            self.assertEqual(second["OPENAI_COMPATIBLE_API_KEY"], "synthetic-token")
            for env in environments:
                self.assertNotIn("DEEPSEEK_API_KEY", env)
                self.assertNotIn("OPENAI_API_KEY", env)
                self.assertFalse(Path(env["HOME"]).exists())

    @unittest.skipUnless(
        (BUNDLE / "agistack-host").exists(), "build the signed bundle first"
    )
    def test_real_headless_scopes_file_access_and_records_calls(self):
        requests = []
        actions = [
            ("read", {"path": "../outside.txt"}),
            ("read", {"path": "input.txt"}),
            ("write", {"path": "output.txt", "content": "verified"}),
        ]

        def local_model(body):
            index = len(requests)
            requests.append(body)
            message = {"role": "assistant"}
            if index < len(actions):
                name, args = actions[index]
                message["tool_calls"] = [
                    {
                        "id": f"call-{index}",
                        "type": "function",
                        "function": {"name": name, "arguments": json.dumps(args)},
                    }
                ]
            else:
                message["content"] = "done"
            reason = "tool_calls" if index < len(actions) else "stop"
            return {
                "model": "mock",
                "choices": [{"message": message, "finish_reason": reason}],
            }

        # Use a trusted local callback here, independently testing the filesystem
        # guard even when the production meter would reject the first tool call.
        with tempfile.TemporaryDirectory() as tmp, serve(local_model) as (url, token):
            workspace = Path(tmp) / "task"
            workspace.mkdir()
            (workspace / "input.txt").write_text("local input")
            (Path(tmp) / "outside.txt").write_text("synthetic other workspace")
            reply = host.run_host(
                bundle=BUNDLE,
                workspace=workspace,
                model="mock",
                token=token,
                base_url=url,
                prompt="Write output.txt based on input.txt",
                timeout_s=90,
            )
            self.assertEqual(len(requests), 4)
            for body in requests:
                self.assertEqual(body["model"], "mock")
                self.assertNotIn("synthetic other workspace", json.dumps(body))
            self.assertIn("local input", requests[2]["messages"][-1]["content"])
            self.assertEqual((workspace / "output.txt").read_text(), "verified")
            self.assertEqual(reply["final_text"], "done")
            self.assertEqual(
                reply["tool_calls"],
                [
                    {"name": "read", "step": 1, "is_error": True},
                    {"name": "read", "step": 2, "is_error": False},
                    {"name": "write", "step": 3, "is_error": False},
                ],
            )
