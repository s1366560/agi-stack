"""Offline command dispatch must never use host shell access."""

import json
import tempfile
import time
import unittest
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import Mock, patch

from . import benchmark, offline
from .offline import RECEIPT, Bridge, failed_tests
from .runtime import PI_VERSION, Stop


def response(key=None, command="pwd", finish=None, text="done"):
    calls = []
    if key:
        calls.append(
            {
                "type": "function",
                "id": key,
                "function": {
                    "name": "eval_bash",
                    "arguments": json.dumps({"command": command}),
                },
            }
        )
    return {
        "model": "mock",
        "choices": [
            {
                "finish_reason": finish or ("tool_calls" if key else "stop"),
                "message": {"content": "" if key else text, "tool_calls": calls},
            }
        ],
        "usage": {"prompt_tokens": 12, "completion_tokens": 8},
    }


def request(*messages):
    return {
        "model": "mock",
        "tools": [{"function": {"name": name}} for name in ("eval_bash", "bash")],
        "messages": list(messages),
    }


def receipt(key, content=RECEIPT):
    return {"role": "tool", "tool_call_id": key, "content": content}


class OfflineTests(unittest.TestCase):
    def test_dispatch_is_bound_to_a_recorded_tool_and_runs_once(self):
        run = Mock(return_value=(0, "from guest"))
        bridge = Bridge(run)
        action = {
            "id": "trusted",
            "function": {"name": "eval_bash", "arguments": '{"command":"pwd"}'},
        }
        bridge.remember(action)
        self.assertEqual(
            bridge.observe({"role": "user", "content": "pwd"}),
            {"role": "user", "content": "pwd"},
        )
        run.assert_not_called()
        with self.assertRaises(Stop):
            bridge.observe(
                {
                    "role": "tool",
                    "tool_call_id": "other",
                    "content": "Action submitted.",
                }
            )
        receipt = {
            "role": "tool",
            "tool_call_id": "trusted",
            "content": "Action submitted. End this turn now.",
        }
        result = bridge.observe(receipt)
        self.assertIn("from guest", result["content"])
        self.assertEqual(result, bridge.observe(receipt))
        run.assert_called_once_with("pwd")
        with self.assertRaises(Stop):
            bridge.remember(action)

    def test_supervisor_stops_dispatch(self):
        run = Mock()
        bridge = Bridge(run)
        bridge.remember(
            {
                "id": "paused",
                "function": {"name": "eval_bash", "arguments": '{"command":"pwd"}'},
            }
        )
        message = {
            "role": "tool",
            "tool_call_id": "paused",
            "content": "Tool batch stopped before dispatch.",
        }
        self.assertEqual(message, bridge.observe(message))
        self.assertEqual([None], bridge.codes)
        run.assert_not_called()

    def test_only_failed_test_names_reach_public_report(self):
        self.assertEqual(
            failed_tests(
                "FAILED /tests/test_outputs.py::test_wrong - secret\nPASSED x\n"
            ),
            ["test_wrong"],
        )

    def test_truncation_error_is_visible_but_never_executes(self):
        run = Mock()
        bridge = Bridge(run)
        # Even a parseable prefix must not run. Pi emits an error tool result.
        bridge.record(response("partial", finish="length"))
        message = receipt(
            "partial",
            'Tool call "eval_bash" was not executed: the response hit the output token limit, '
            "so its arguments may be truncated. Re-issue the tool call with complete arguments.",
        )
        self.assertEqual(message, bridge.observe(message))
        self.assertEqual(message, bridge.observe(message))
        with self.assertRaises(Stop):
            bridge.observe(receipt("partial"))
        with self.assertRaises(Stop):
            bridge.record(response("partial"))
        run.assert_not_called()
        self.assertEqual(bridge.codes, [])

    def test_ambiguous_command_is_rejected_before_execution(self):
        run = Mock()
        bridge = Bridge(run)
        reply = response("a")
        fn = reply["choices"][0]["message"]["tool_calls"][0]["function"]
        fn["arguments"] = '{"command":"pwd","command":"hostname"}'
        with self.assertRaisesRegex(Stop, "invalid_tool_arguments"):
            bridge.record(reply)
        run.assert_not_called()

    def test_receipts_cannot_reorder_or_duplicate_commands(self):
        run = Mock(return_value=(0, "ok"))
        bridge = Bridge(run)
        bridge.record(response("a", command="first"))
        bridge.record(response("b", command="second"))
        with self.assertRaisesRegex(Stop, "invalid_trajectory"):
            bridge.observe(receipt("b"))
        run.assert_not_called()
        for key in ["a", "a", "b", "b"]:
            bridge.observe(receipt(key))
        self.assertEqual([c.args[0] for c in run.call_args_list], ["first", "second"])

    def test_both_harnesses_use_operator_guest_for_both_suites(self):
        for harness in ("agistack", "pi"):
            for suite in ("terminal", "swe"):
                with (
                    self.subTest(harness=harness, suite=suite),
                    patch.object(offline, "offline_image", return_value="installed"),
                    patch.object(
                        offline, "run_offline", return_value={"status": "pass"}
                    ) as run,
                ):
                    self.assertEqual(
                        benchmark.run_benchmark(
                            Path(suite), harness, "mock", None, 100, None
                        ),
                        {"status": "pass"},
                    )
                    self.assertEqual(run.call_args.kwargs["harness"], harness)


class OfflineRunnerTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.task = Path(tmp.name)
        (self.task / "instruction.md").write_text("dummy task")
        self.run_command = Mock(return_value=(0, "private command result"))
        self.verify = Mock(return_value=(1, {"passed_tests": "1"}))

        @contextmanager
        def guest(*args):
            yield self.run_command, self.verify

        self.enterContext(patch.object(offline, "guest", guest))

    def trial(self, agent, replies, harness="pi"):
        self.complete = Mock(side_effect=replies)
        with patch.object(offline, "_adapter", side_effect=agent):
            return offline.run_offline(
                self.task,
                "image",
                "mock",
                self.complete,
                time.monotonic() + 10,
                lambda: False,
                harness=harness,
            )

    def test_shared_bridge_metering_and_redaction(self):
        for harness in ("agistack", "pi"):
            with self.subTest(harness=harness):
                self.run_command.reset_mock()
                self.verify.reset_mock()

                def agent(*, complete, expected=harness, **options):
                    self.assertEqual(options["harness"], expected)
                    self.assertEqual(options["eval_tools"], [offline.SHELL])
                    self.assertIn("dummy task", options["prompt"])
                    complete(request())
                    complete(request())
                    complete(request(receipt("real-id")))
                    return {
                        "final_text": "done",
                        "tool_calls": [{"name": "eval_bash", "is_error": False}],
                    }

                result = self.trial(
                    agent,
                    [
                        response("partial", finish="length"),
                        response("real-id", command="private command"),
                        response(),
                    ],
                    harness,
                )
                self.run_command.assert_called_once_with("private command")
                self.verify.assert_called_once_with()
                self.assertEqual(result["status"], "pass")
                self.assertEqual(result["evidence"]["exit_codes"], "[0]")
                self.assertNotIn("private", json.dumps(result))
                self.assertNotIn("real-id", json.dumps(result))
                body = self.complete.call_args.args[0]
                self.assertIn("private command result", body["messages"][0]["content"])
                self.assertEqual(
                    [t["function"]["name"] for t in body["tools"]], ["eval_bash"]
                )
                trace = result["trajectory"]
                self.assertEqual(trace["final_metrics"]["total_prompt_tokens"], 36)
                if harness == "pi":
                    self.assertEqual(trace["agent"]["name"], "pi")
                    self.assertEqual(trace["agent"]["version"], PI_VERSION)

    def test_unconfirmed_calls_are_never_verified(self):
        def pending(*, complete, **kw):
            complete(request())
            return {"final_text": "done", "tool_calls": []}

        result = self.trial(pending, [response("unacknowledged")])
        self.assertEqual(result["reason"], "invalid_trajectory")
        self.assertIsNone(result["reward"])
        self.run_command.assert_not_called()
        self.verify.assert_not_called()

    def test_recovery_and_empty_response_not_counted_as_infra(self):
        for replies, reason in (
            ([response(text="")], "empty_response"),
            (
                [response("a", finish="length"), response("b", finish="length")],
                "recovery_failed",
            ),
            (
                [response("a", finish="length"), response("b", command="x" * 4096)],
                "recovery_argument_limit",
            ),
        ):

            def agent(*, complete, script=replies, **kw):
                for _ in script:
                    complete(request())
                raise RuntimeError("AGI Stack exited with status 1")

            result = self.trial(agent, replies, "agistack")
            self.assertEqual((result["status"], result["reason"]), ("fail", reason))
            self.assertIsNone(result["reward"])
            self.run_command.assert_not_called()
            self.verify.assert_not_called()

    def test_provider_failure_is_never_a_scored_stop(self):
        def agent(*, complete, **kw):
            complete(request())
            complete(request())

        result = self.trial(
            agent,
            [response("partial", finish="length"), RuntimeError("provider_http_502")],
        )
        self.assertEqual(result["status"], "infra")
        self.assertEqual(result["reason"], "provider_http_502")
        self.verify.assert_not_called()

    def test_call_limit_after_tool_result_keeps_actual_dispatch_and_no_reward(self):
        def agent(*, complete, **kw):
            complete(request())
            complete(request(receipt("id")))

        result = self.trial(agent, [response("id"), RuntimeError("call_limit")])
        self.assertEqual((result["status"], result["reason"]), ("fail", "call_limit"))
        self.assertIsNone(result["reward"])
        self.assertEqual(result["evidence"]["exit_codes"], "[0]")
        self.assertEqual(
            result["trajectory"]["final_metrics"]["total_prompt_tokens"], 12
        )
        self.verify.assert_not_called()

    def test_incomplete_tool_outcome_blocks_verification(self):
        def agent(*, complete, **kw):
            complete(request())
            complete(request(receipt("id")))
            return {
                "final_text": "done",
                "tool_calls": [{"name": "eval_bash", "is_error": None}],
            }

        result = self.trial(agent, [response("id"), response()])
        self.assertEqual(result["reason"], "invalid_trajectory")
        self.assertIsNone(result["reward"])
        self.verify.assert_not_called()

    def test_pi_runtime_setup_failure_is_not_an_agent_failure(self):
        def agent(**kw):
            raise RuntimeError("pi_unavailable")

        result = self.trial(agent, [])
        self.assertEqual(
            (result["status"], result["reason"]), ("infra", "pi_unavailable")
        )
        self.verify.assert_not_called()
