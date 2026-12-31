"""Exercise benchmark routing and verifiers without sending requests to model providers."""

import json
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

from .catalog import Error, plan
from .diagnostics import diagnose
from .domain import score_bfcl
from .runner import declarative
from .test_center import RUN


class BenchmarkTests(unittest.TestCase):
    def test_tau_waits_for_environment_before_offering_tools_again(self):
        from .domain import DomainHost

        messages = []

        def complete(body, role):
            messages.append(body)
            msg = {"role": "assistant", "content": "done"}
            if len(messages) == 1:
                msg["tool_calls"] = [
                    {
                        "id": "call",
                        "type": "function",
                        "function": {"name": "eval_a", "arguments": "{}"},
                    }
                ]
            return {"choices": [{"message": msg}]}

        def run_host(**kw):
            import http.client
            from urllib.parse import urlsplit

            for _ in range(2):
                conn = http.client.HTTPConnection(
                    "127.0.0.1", urlsplit(kw["base_url"]).port
                )
                conn.request(
                    "POST",
                    "/v1/chat/completions",
                    json.dumps({"tools": [{"function": {"name": "eval_a"}}]}),
                    {"Authorization": "Bearer " + kw["token"]},
                )
                self.assertEqual(conn.getresponse().status, 200)
                conn.close()
            return {
                "tool_calls": [{"name": "eval_a", "is_error": False}],
                "final_text": "done",
            }

        host = DomainHost({"spec": dict(RUN, kind="tau")}, complete, lambda: False)
        with patch("center.domain.run_host", run_host):
            result = host.action(
                [], [{"function": {"name": "a", "parameters": {"type": "object"}}}]
            )
        self.assertEqual(result["tool_calls"][0]["function"]["name"], "a")
        self.assertIn("tools", messages[0])
        self.assertNotIn("tools", messages[1])

    def test_tau_invalid_submission_keeps_only_registered_names(self):
        from http.client import HTTPConnection
        from urllib.parse import urlsplit

        from .domain import simulate

        def run_host(**kw):
            conn = HTTPConnection("127.0.0.1", urlsplit(kw["base_url"]).port)
            try:
                conn.request(
                    "POST",
                    "/v1/chat/completions",
                    json.dumps({"tools": [{"function": {"name": "eval_lookup"}}]}),
                    {"Authorization": "Bearer " + kw["token"]},
                )
                self.assertNotEqual(conn.getresponse().status, 200)
            finally:
                conn.close()
            raise RuntimeError("host stopped")

        def tau(job, host):
            host.action(
                [], [{"function": {"name": "lookup", "parameters": {"type": "object"}}}]
            )

        for name, reason in (
            ("eval_lookup", "invalid_tool_arguments"),
            ("eval_private_other", "disallowed_tool"),
        ):
            with (
                self.subTest(name=name),
                patch("center.domain.run_host", run_host),
                patch("center.tau.run_tau", tau),
            ):
                call = {"function": {"name": name, "arguments": '{"private":'}}
                reply = {"choices": [{"message": {"tool_calls": [call]}}]}
                result = simulate(
                    {"spec": dict(RUN, kind="tau")},
                    Mock(return_value=reply),
                    lambda: False,
                )
                self.assertEqual(result["status"], "fail")
                self.assertEqual(result["reason"], reason)
                self.assertNotIn("private", json.dumps(result))
                self.assertNotIn("reward", result["evidence"])

    def test_tau_keys_and_profiles(self):
        request = dict(RUN, profile="official")
        suite = {
            "kind": "tau",
            "version": "test",
            "status": "published",
            "profiles": ["adapted", "official"],
            "case_ids": ["airline-0"],
            "agents": ["agistack"],
        }
        with self.assertRaisesRegex(Error, "openai_not_configured"):
            plan(request, suite, {"deepseek": True}, [])
        self.assertEqual(
            plan(request, suite, {"deepseek": True, "openai": True}, [])["profile"],
            "official",
        )
        self.assertEqual(
            plan(dict(request, profile="adapted"), suite, {"deepseek": True}, [])[
                "profile"
            ],
            "adapted",
        )
        with self.assertRaisesRegex(Error, "incompatible_profile"):
            plan(RUN, suite, {"deepseek": True}, [])

    def test_simple_python_has_no_executable_output(self):
        data = {"ground_truth": [{"ping": {"flag": [True], "size": [1, ""]}}]}

        def call(args):
            return score_bfcl(
                data,
                {
                    "tool_calls": [
                        {"function": {"name": "ping", "arguments": json.dumps(args)}}
                    ]
                },
            )

        self.assertTrue(all(call({"flag": True}).values()))
        self.assertFalse(all(call({"flag": 1}).values()))
        self.assertFalse(all(call({"flag": True, "extra": 1}).values()))
        self.assertFalse(all(score_bfcl(data, {}).values()))

    def test_bfcl_float_arguments_and_duplicate_keys(self):
        data = {
            "ground_truth": [
                {"f": {"interval": [[1.0, 3.0]], "x": ["", 0.0], "n": [1]}}
            ],
            "function": [{"parameters": {"required": ["interval", "n"]}}],
        }

        def score(raw):
            call = {"function": {"name": "f", "arguments": raw}}
            return score_bfcl(data, {"tool_calls": [call]})

        self.assertTrue(all(score('{"interval":[1,3],"x":0,"n":1}').values()))
        self.assertTrue(all(score('{"interval":[1.0,3],"n":1}').values()))
        self.assertFalse(score('{"interval":[true,3],"n":1}')["argument/interval"])
        self.assertFalse(score('{"interval":[1,3],"n":1.0}')["argument/n"])
        self.assertFalse(score('{"interval":[1,3],"x":false,"n":1}')["argument/x"])
        self.assertFalse(score('{"interval":[1,3],"n":2,"n":1}')["parameters"])

    def test_bfcl_required_boolean_with_an_omission_alternative(self):
        data = {
            "ground_truth": [{"f": {"number": [450], "formatted": [True, ""]}}],
            "function": [{"parameters": {"required": ["number", "formatted"]}}],
        }
        for extra, accepted in [
            ({}, False),
            ({"formatted": ""}, False),
            ({"formatted": True}, True),
        ]:
            args = json.dumps({"number": 450, **extra})
            call = {"function": {"name": "f", "arguments": args}}
            checks = score_bfcl(data, {"tool_calls": [call]})
            self.assertEqual(checks["argument/formatted"], accepted)

    def test_declarative_forbids_writes_and_checks_exact_types(self):
        case = {
            "expected_files": {},
            "files": {"a.txt": "seed"},
            "required_reads": ["a.txt"],
            "expected_json": {"ok": True},
            "forbid_writes": True,
        }
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / "a.txt").write_text("seed")
            self.assertTrue(
                all(
                    declarative(
                        case, root, '{"ok":true,"extra":1}', ["a.txt"], ["read"]
                    ).values()
                )
            )
            checks = declarative(case, root, '{"ok":1}', [], ["write"])
            for k in ("no_write_attempt", "required_reads", "json/ok"):
                self.assertFalse(checks[k])
            self.assertFalse(
                all(declarative(case, root, '{"ok":false,"ok":true}', [], []).values())
            )

    def test_explanations_must_cite_failed_checks(self):
        gateway = SimpleNamespace(error=None, c={"spec": RUN}, complete=Mock())
        result = {"status": "fail", "checks": {"read": True, "json": False}}
        for refs in (["read"], ["invented"], ["json"]):
            args = json.dumps({"summary": "Missing order", "citations": refs})
            tool = {"function": {"name": "explain_failure", "arguments": args}}
            gateway.complete.return_value = {
                "choices": [{"message": {"tool_calls": [tool]}}]
            }
            diagnose(gateway, result)
            self.assertEqual("evidence" in result, refs == ["json"])
            self.assertEqual(result["status"], "fail")

    def test_once_only_role_routing(self):
        from .gateway import Gateway
        from .test_gateway import reply

        center = SimpleNamespace(
            credentials={"run": {"deepseek": "d", "openai": "o"}}, store=Mock(dsn=None)
        )
        center.store.tx.return_value = unittest.mock.MagicMock()
        claim = {"spec": dict(RUN, kind="tau", profile="official"), "run_id": "run"}
        gw = Gateway(center, claim)
        with (
            patch.object(gw, "begin", side_effect=lambda model, role, body, size: ("test", body)),
            patch("center.gateway.official", return_value=reply()) as provider,
        ):
            for role, model in (
                ("simulator", "gpt-5.5"),
                ("judge", "gpt-5.5"),
                ("assertion", "gpt-5.4-mini-2026-03-17"),
            ):
                body = {"model": model, "messages": []}
                gw.complete(body, role)
                provider.assert_called_with("o", body)
            with self.assertRaisesRegex(RuntimeError, "model_mismatch"):
                gw.complete({"model": "gpt-5.5"}, "agent")
            self.assertEqual(provider.call_count, 3)
