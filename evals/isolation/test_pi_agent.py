"""Offline SDK trials. They use the real locked runsc image and only fixture replies."""

import time
import unittest
from unittest.mock import patch

from . import runtime
from .pi_agent import PiAgent, _probe, available, run_pi

TOOLS = [
    {"name": "eval_lookup", "description": "lookup", "input_schema": {"type": "object"}}
]


def scripted(messages, expected_calls=1):
    def complete(body):
        messages.append(body)
        assert body["model"] == "mock"
        assert [x["function"]["name"] for x in body["tools"]] == ["eval_lookup"]
        msg = {"role": "assistant", "content": "done"}
        if len(messages) <= expected_calls:
            msg.update(
                content=None,
                tool_calls=[
                    {
                        "id": f"call_{len(messages)}",
                        "type": "function",
                        "function": {"name": "eval_lookup", "arguments": "{}"},
                    }
                ],
            )
        return {
            "model": "mock",
            "choices": [
                {
                    "message": msg,
                    "finish_reason": "tool_calls" if msg.get("tool_calls") else "stop",
                }
            ],
            "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11},
        }

    return complete


def options(complete):
    return {
        "prompt": "Check the tool.",
        "model": "mock",
        "eval_tools": TOOLS,
        "complete": complete,
        "deadline": time.monotonic() + 45,
        "cancelled": lambda: False,
    }


class PiIsolation(unittest.TestCase):
    def test_catalog_probe_never_starts_a_guest(self):
        _probe.cache_clear()
        self.addCleanup(_probe.cache_clear)
        with (
            patch.object(runtime, "_image", return_value="known") as image,
            patch.object(runtime.subprocess, "Popen") as start,
            patch("isolation.pi_agent.time.monotonic", return_value=120),
        ):
            self.assertTrue(available())
            self.assertTrue(available())
            image.assert_called_once_with("pi")
            start.assert_not_called()

    def test_guest_identity_is_checked_instead_of_trusting_the_job_label(self):
        agent = PiAgent()
        agent.process = object()
        with (
            patch.object(
                runtime,
                "_exchange",
                return_value={
                    "agent": "agistack",
                    "version": runtime.PI_VERSION,
                    "status": "done",
                },
            ),
            self.assertRaisesRegex(RuntimeError, "pi_identity_mismatch"),
        ):
            agent.run(**options(None))

    def test_builtin_and_duplicate_registrations_are_rejected_before_launch(self):
        with patch.object(runtime, "_image") as image:
            for tools in ([dict(TOOLS[0], name="bash")], TOOLS + TOOLS):
                with self.assertRaisesRegex(RuntimeError, "invalid_domain_tool"):
                    run_pi(**dict(options(None), eval_tools=tools))
            image.assert_not_called()

    def test_length_drops_only_an_unexecuted_error_receipt(self):
        def complete(body):
            proposal = scripted([])(body)
            proposal["choices"][0]["finish_reason"] = "length"
            return proposal

        def exchange(spec, deadline, cancelled, dispatch):
            dispatch(
                {"model": "mock", "tools": [{"function": {"name": "eval_lookup"}}]}
            )
            return {
                "status": "done",
                "final_text": "done",
                "tool_calls": [
                    {"name": "eval_lookup", "id": "call_1", "is_error": failed}
                ],
            }

        failed = True
        with patch.object(PiAgent, "_exchange", side_effect=exchange):
            self.assertEqual(run_pi(**options(complete))["tool_calls"], [])
            failed = False
            with self.assertRaisesRegex(RuntimeError, "invalid_trajectory"):
                run_pi(**options(complete))

    def test_cancel_before_sandbox(self):
        with patch.object(runtime, "_image") as image:
            with self.assertRaisesRegex(RuntimeError, "cancelled"):
                run_pi(**dict(options(None), cancelled=lambda: True))
            image.assert_not_called()

    @unittest.skipUnless(
        runtime.available("pi"), "requires the provisioned Pi runsc image"
    )
    def test_actual_pi_session_per_turn_with_native_repeat(self):
        with PiAgent() as worker:
            first = []
            result = worker.run(
                **dict(options(scripted(first, 2)), prompt="do_not_reuse_first_turn")
            )
            self.assertEqual(result["final_text"], "done")
            self.assertEqual(len(result["tool_calls"]), 2)
            self.assertTrue(all(x["is_error"] is False for x in result["tool_calls"]))
            self.assertTrue(
                any(
                    r["role"] == "tool"
                    and "Action submitted. End this turn now." in str(r)
                    for r in first[1]["messages"]
                )
            )
            second = []
            result = worker.run(**options(scripted(second, 0)))
            self.assertNotIn("do_not_reuse_first_turn", str(second[0]["messages"]))
            self.assertEqual(result["tool_calls"], [])
