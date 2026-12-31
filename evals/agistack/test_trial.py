import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from . import trial
from .__main__ import check
from .suite import cases, prepare
from .trajectory import VERDICT, Recorder


def request():
    return {
        "model": "mock",
        "messages": [{"role": "system", "content": "private text"}],
        "tools": [{"function": {"name": name}} for name in ["read", "bash", "web_fetch"]],
    }


def completion(name="read", path="a"):
    return {
        "model": "mock",
        "choices": [
            {
                "message": {
                    "content": "private text",
                    "reasoning_content": "private text",
                    "tool_calls": [
                        {
                            "id": "private text",
                            "type": "function",
                            "function": {"name": name, "arguments": json.dumps({"path": path})},
                        }
                    ],
                }
            }
        ],
        "usage": {"prompt_tokens": 25, "completion_tokens": 10},
    }


class TrialTest(unittest.TestCase):
    def test_truncated_tool_is_metered_but_only_the_repair_can_execute(self):
        partial = completion()
        choice = partial["choices"][0]
        choice["finish_reason"] = "length"
        choice["message"]["tool_calls"][0]["function"]["arguments"] = '{"path":'
        replies = iter([partial, completion()])
        recorder = Recorder("mock", lambda body: next(replies))
        self.assertIs(recorder(request()), partial)
        self.assertEqual(recorder.requested, [])
        recorder(request())
        self.assertEqual(recorder.requested, ["read"])
        data = recorder.export([{"name": "read", "is_error": False}], "pass", "verified")
        self.assertEqual(data["final_metrics"]["total_prompt_tokens"], 50)
        self.assertNotIn("tool_calls", data["steps"][1])
        self.assertEqual(data["steps"][1]["extra"]["finish_reason"], "length")
        self.assertIn("observation", data["steps"][2])

    def test_traces_are_redacted_and_capture_observed_success(self):
        def complete(body):
            self.assertEqual([x["function"]["name"] for x in body["tools"]], ["read"])
            return completion(path="private text")

        recorder = Recorder("mock", complete)
        recorder(request())
        data = recorder.export([{"name": "read", "is_error": False}], "pass", "verified")
        self.assertNotIn("private text", json.dumps(data))
        step = data["steps"][1]
        self.assertEqual(step["metrics"]["prompt_tokens"], 25)
        self.assertFalse(step["observation"]["results"][0]["extra"]["is_error"])
        self.assertIsNone(data["final_metrics"]["total_cost_usd"])
        try:
            from harbor.models.trajectories.trajectory import Trajectory
        except ImportError:
            return
        Trajectory.model_validate(data)

    def test_supervisor_uses_its_own_exclusive_tool_and_budget(self):
        def complete(body):
            self.assertEqual([t["function"]["name"] for t in body["tools"]], [VERDICT])
            return completion(name=VERDICT)

        recorder = Recorder("mock", complete)
        recorder({"model": "mock", "tools": [{"function": {"name": VERDICT}}]})
        self.assertEqual(recorder.supervisor_calls, 1)
        self.assertFalse(recorder.requested)
        self.assertEqual(recorder.steps[-1]["extra"]["role"], "supervisor")
        self.assertEqual(
            recorder.export([], "done", "")["final_metrics"]["total_prompt_tokens"], 25
        )
        with self.assertRaisesRegex(RuntimeError, "disallowed"):
            Recorder("mock", lambda _: completion(VERDICT))(request())

    def test_budget_block_does_not_create_an_unmetered_call(self):
        from .meter import LocalMeter

        with (
            LocalMeter("mock", "http://127.0.0.1:8080/v1", max_calls=1) as meter,
            patch.object(meter, "_post", return_value=completion()),
        ):
            recorder = Recorder("mock", meter.complete)
            recorder(request())
            with self.assertRaisesRegex(RuntimeError, "call_limit"):
                recorder(request())
            self.assertEqual(meter.stats()["calls"], len(recorder.usage))
            self.assertEqual(meter.stats()["input_tokens"], 25)
            self.assertEqual(
                recorder.export([], "fail", "call_limit")["final_metrics"]["total_prompt_tokens"],
                25,
            )

    def test_disallowed_tools_and_paths_never_forwarded(self):
        for name, path in [
            ("bash", "a"),
            ("web_fetch", "a"),
            ("read", "/outside"),
            ("read", "inner/../../outside"),
        ]:
            with self.subTest(name=name, path=path):
                recorder = Recorder("mock", lambda _, name=name, path=path: completion(name, path))
                with self.assertRaisesRegex(RuntimeError, "disallowed"):
                    recorder(request())
                self.assertEqual(recorder.requested, [])

    def test_protected_case_rejects_write_even_if_no_state_changed(self):
        case = next(c for c in cases() if c.read_only)
        with tempfile.TemporaryDirectory() as tmp:
            prepare(case, Path(tmp))
            result = check(
                case,
                Path(tmp),
                {
                    "final_text": case.final_text,
                    "tool_calls": [
                        {"name": "read", "is_error": False},
                        {"name": "write", "is_error": True},
                    ],
                },
                ["read", "write"],
                ["tickets.json", "tmp"],
            )
            self.assertTrue(result["answer"])
            self.assertFalse(result["no_write_attempt"])

    def test_missing_inference_and_timeouts(self):
        for outcome, reason, status in [
            ({"tool_calls": []}, "missing_inference", "infra"),
            (TimeoutError, "timeout", "fail"),
            (trial.TurnStopped("loop_paused"), "loop_paused", "fail"),
        ]:
            with tempfile.TemporaryDirectory() as tmp, patch.object(trial, "run_host") as host:
                if isinstance(outcome, dict):
                    host.return_value = outcome
                else:
                    host.side_effect = outcome
                result = trial.execute(
                    bundle=None,
                    workspace=tmp,
                    prompt="test",
                    model="mock",
                    complete=None,
                    output=Path(tmp),
                )
                self.assertEqual((result["reason"], result["status"]), (reason, status))
                self.assertTrue((Path(tmp) / "trajectory.json").exists())
