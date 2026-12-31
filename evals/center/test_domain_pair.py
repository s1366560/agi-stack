"""Offline domain calibration. No credentials or model providers are used."""

import json
import os
import unittest
from unittest.mock import patch

from agistack.host import TurnStopped

from .benchmarks import bfcl, tau_cases
from .catalog import INDUSTRY_PROTOCOL, agent_versions, encode
from .domain import simulate


def native(name, arguments="{}", index=0):
    return {
        "id": f"mock_{index}",
        "type": "function",
        "function": {"name": name, "arguments": arguments},
    }


def fixture(model, content=None, calls=()):
    message = {"role": "assistant", "content": content}
    if calls:
        message["tool_calls"] = calls
    return {
        "model": model,
        "choices": [
            {
                "index": 0,
                "message": message,
                "finish_reason": "tool_calls" if calls else "stop",
            }
        ],
        "usage": {"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14},
    }


def job(kind, agent, case="example"):
    return {
        "agent_id": agent,
        "attempt": 1,
        "case_id": case,
        "spec": {
            "kind": kind,
            "profile": "adapted" if kind == "tau" else "curated",
            "model": "deepseek-flash",
            "timeout_s": 180,
            "protocol_version": INDUSTRY_PROTOCOL,
            "versions": {agent: "fixture-build"},
        },
    }


class DomainProtocolTests(unittest.TestCase):
    def test_domain_host_stops_are_scored_but_runner_errors_propagate(self):
        for kind in ("bfcl", "tau"):
            request = job(kind, "agistack")
            for reason in ("turn_max_steps", "turn_refusal", "awaiting_human"):
                with (
                    self.subTest(kind=kind, reason=reason),
                    patch("center.domain._simulate", side_effect=TurnStopped(reason)),
                ):
                    result = simulate(request, None, lambda: False)
                    self.assertEqual(
                        (result["status"], result["reason"]), ("fail", reason)
                    )
                    self.assertTrue(result["trajectory"]["extra"]["redacted"])
                    self.assertNotIn("reward", result["evidence"])
            with (
                patch(
                    "center.domain._simulate", side_effect=RuntimeError("turn_refusal")
                ),
                self.assertRaises(RuntimeError),
            ):
                simulate(request, None, lambda: False)

    def test_unknown_agent_never_falls_back(self):
        with self.assertRaisesRegex(ValueError, "unknown_harness"):
            simulate(job("bfcl", "other"), None, lambda: False)

    def simulate_tau(self, reply):
        def run(**kwargs):
            self.assertIn(encode(history), kwargs["prompt"])
            self.assertIn("receipt confirms recording only", kwargs["prompt"])
            kwargs["complete"]({"tools": [{"function": {"name": "eval_lookup"}}]})
            return {
                "final_text": reply["choices"][0]["message"]["content"],
                "tool_calls": [],
            }

        history = [{"role": "user", "content": "private history"}]

        def tau(request, host):
            message = host.action(
                history,
                [{"function": {"name": "lookup", "parameters": {"type": "object"}}}],
            )
            self.assertNotIn("tool_calls", message)
            self.assertEqual(
                message["content"], reply["choices"][0]["message"]["content"]
            )
            return {"reward": False}, {"reward": "0"}

        with (
            patch(
                "center.domain.run_host",
                side_effect=AssertionError("Pi must not use AGI Stack"),
            ),
            patch("center.domain.PiAgent.run", side_effect=run),
            patch("center.tau.run_tau", tau),
        ):
            result = simulate(job("tau", "pi"), lambda *args: reply, lambda: False)
        self.assertEqual(result["trajectory"]["agent"]["name"], "pi")
        self.assertEqual(result["trajectory"]["agent"]["version"], "fixture-build")
        self.assertNotIn("private", json.dumps(result))
        return result

    def test_textual_call_is_not_a_submission(self):
        r = self.simulate_tau(fixture("mock", json.dumps(native("eval_lookup"))))
        self.assertEqual(r["reason"], "verification_failed")
        self.assertEqual(r["evidence"]["reward"], "0")

    def test_unregistered_extra_invalid_and_empty_are_distinct(self):
        for calls, reason, detail in [
            ([native("eval_private")], "disallowed_tool", "unregistered"),
            (
                [native("eval_lookup"), native("eval_lookup", index=1)],
                "disallowed_tool",
                "extra_action",
            ),
            (
                [native("eval_lookup", '{"private":')],
                "invalid_tool_arguments",
                "lookup",
            ),
            (
                [native("eval_lookup", '{"a":1,"a":2}')],
                "invalid_tool_arguments",
                "lookup",
            ),
            ([], "empty_response", None),
        ]:
            with self.subTest(reason=reason, detail=detail):
                result = self.simulate_tau(fixture("mock", "", calls))
                self.assertEqual(result["status"], "fail")
                self.assertEqual(result["reason"], reason)
                self.assertEqual(result["evidence"].get("tool"), detail)
                self.assertNotIn("reward", result["evidence"])


@unittest.skipUnless(
    os.getenv("AGISTACK_EVAL_PAIRED_CONTROLS") == "1",
    "requires pinned datasets, real AGI Stack bundle, Pi runsc and tau2",
)
class PairedControls(unittest.TestCase):
    """Exercise the genuine guest and Host. Only the gateway's model replies are fixtures."""

    def run_case(self, agent, kind, repetitions):
        roles, offered = [], []
        task = next(iter(bfcl())) if kind == "bfcl" else tau_cases()[0]
        request = job(kind, agent, task)
        request["spec"]["versions"] = agent_versions([agent], kind)
        model = request["spec"]["model"]

        def complete(body, role):
            roles.append(role)
            self.assertLessEqual(len(roles), 6)
            if role == "simulator":
                return fixture(
                    model, "Can you help?" if len(roles) == 1 else "###STOP###"
                )
            self.assertEqual(role, "agent")
            names = [t["function"]["name"] for t in body.get("tools", [])]
            offered.append(len(names))
            n = roles.count("agent")
            if n > repetitions:
                return fixture(model, "Done.")
            target = (
                "eval_calculate_triangle_area"
                if kind == "bfcl"
                else "eval_list_all_airports"
            )
            self.assertIn(target, names)
            args = {"base": 10, "height": 5, "unit": "units"} if kind == "bfcl" else {}
            return fixture(model, calls=[native(target, json.dumps(args), n)])

        result = simulate(request, complete, lambda: False)
        identity = result["trajectory"]["agent"]
        self.assertEqual(identity["name"], agent)
        self.assertEqual(identity["version"], request["spec"]["versions"][agent])
        if kind == "tau":
            self.assertEqual(
                roles, ["simulator", "agent", "agent", "agent", "simulator"]
            )
            self.assertEqual(offered[1], 0)
            self.assertEqual(offered[0], offered[2])
            self.assertTrue(result["checks"]["reward"])
        else:
            self.assertEqual(offered, [1] * (repetitions + 1))
            self.assertEqual(result["checks"]["one_submission"], repetitions == 1)
            self.assertEqual(
                len(json.loads(result["evidence"]["submitted"])), repetitions
            )
        self.assertEqual(result["status"], "pass" if repetitions == 1 else "fail")
        return result["checks"]

    def test_paired_bfcl_single(self):
        self.assertEqual(
            self.run_case("agistack", "bfcl", 1), self.run_case("pi", "bfcl", 1)
        )

    def test_paired_bfcl_repeated(self):
        self.assertEqual(
            self.run_case("agistack", "bfcl", 2), self.run_case("pi", "bfcl", 2)
        )

    def test_paired_tau_simulator(self):
        self.assertEqual(
            self.run_case("agistack", "tau", 1), self.run_case("pi", "tau", 1)
        )
