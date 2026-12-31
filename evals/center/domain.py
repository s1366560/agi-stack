"""Tool benchmark adapter. One process per trial and one simulator per conversation."""

import json
import re
import tempfile
import time
import uuid
from contextlib import nullcontext
from pathlib import Path

from agistack.host import TurnStopped, run_host
from agistack.meter import serve
from agistack.suite import _unique_keys
from agistack.trajectory import VERDICT, submitted_calls
from isolation.pi_agent import PI_VERSION, PiAgent, run_pi

from .benchmarks import bfcl
from .catalog import bundle_path, encode


def schema(value):
    if isinstance(value, list):
        return [schema(v) for v in value]
    if not isinstance(value, dict):
        return value
    result = {k: schema(v) for k, v in value.items()}
    if "type" in result and isinstance(result["type"], str):
        kind = result["type"]
        result["type"] = {
            "dict": "object",
            "float": "number",
            "list": "array",
            "tuple": "array",
            "bool": "boolean",
        }.get(kind, kind)
    return result


class DomainHost:
    def __init__(self, job, complete, cancelled):
        self.agent = job.get("agent_id", "agistack")
        if self.agent not in ("agistack", "pi"):
            raise ValueError("unknown_harness")
        self.version = job["spec"].get("versions", {}).get(
            self.agent, PI_VERSION if self.agent == "pi" else "0.2.0"
        )
        self.model = job["spec"]["model"]
        self.timeout = job["spec"]["timeout_s"]
        self.deadline = time.monotonic() + self.timeout
        self.pi = None
        self.complete = complete
        self.cancelled = cancelled
        self.steps = []
        self.bootstrap = None
        self.invalid_submission = None
        self.rejection = "invalid_tool_arguments"
        self.single_action = job["spec"]["kind"] == "tau"

    def step(self, source, role, tools=()):
        step = {
            "step_id": len(self.steps) + 1,
            "source": source,
            "extra": {"role": role},
            "message": "[content omitted]",
        }
        if source == "agent":
            step["model_name"] = self.model
        if tools:
            step["extra"]["tools"] = tools
        self.steps.append(step)

    def action(self, messages, tools):
        """Translate only registered benchmark tools. The simulator owns dispatch and history."""
        self.step("user", "environment")
        definitions = []
        names = {}
        for item in tools or []:
            fn = item["function"]
            alias = "eval_" + re.sub("[^A-Za-z0-9_]", "_", fn["name"])
            if alias in names or len(alias) > 64:
                raise ValueError("invalid_domain_tool")
            names[alias] = fn["name"]
            definitions.append(
                {
                    "name": alias,
                    "description": fn.get("description", ""),
                    "input_schema": schema(fn["parameters"]),
                }
            )
        actions = []

        def decide(body):
            offered = body.get("tools") or []
            if [f["function"]["name"] for f in offered] == [VERDICT]:
                return self.complete(body, "supervisor")
            selected = [f for f in offered if f["function"]["name"] in names]
            if len(selected) != len(names):
                raise RuntimeError("domain_tools_unavailable")
            # Only the simulator enforces one action per step. BFCL must
            # observe all native submissions, including later duplicates.
            if selected and not (self.single_action and actions):
                body["tools"] = selected
            else:
                body.pop("tools", None)
                body.pop("tool_choice", None)
            reply = self.complete(body, "agent")
            calls = submitted_calls(reply)
            for call in calls:
                f = call["function"]
                if f["name"] not in names or (self.single_action and actions):
                    self.invalid_submission = "unregistered" if f["name"] not in names else "extra_action"
                    self.rejection = "disallowed_tool"
                    raise RuntimeError(self.rejection)
                if self.single_action:
                    try:
                        obj = json.loads(f["arguments"], object_pairs_hook=_unique_keys)
                        if not isinstance(obj, dict):
                            raise TypeError()
                    except (TypeError, ValueError, RecursionError):
                        # Only retain the registered name, never the raw arguments.
                        self.invalid_submission = names[f["name"]]
                        raise RuntimeError("invalid_tool_arguments") from None
                actions.append(dict(call, function=dict(f, name=names[f["name"]])))
            return reply

        prompt = (
            "Act as the assistant in the supplied conversation. To take an action, "
            "use exactly one native eval_ tool call and end your turn. Writing a "
            "function or JSON in the reply text does not submit it. The submission "
            "receipt confirms recording only. Never resubmit after that receipt. "
            "Wait for the next environment result before reporting an outcome. "
            "If no action is needed, reply to the user directly.\n"
            + encode(messages)
        )
        if self.agent == "pi":
            run = self.pi.run if self.pi else run_pi
            reply = run(
                prompt=prompt,
                model=self.model,
                eval_tools=definitions,
                complete=decide,
                deadline=self.deadline,
                cancelled=self.cancelled,
            )
        else:
            with tempfile.TemporaryDirectory() as workspace, serve(decide) as (url, token):
                reply = run_host(
                    bundle=bundle_path(),
                    workspace=Path(workspace),
                    prompt=prompt,
                    model=self.model,
                    base_url=url,
                    token=token,
                    timeout_s=self.timeout,
                    eval_tools=definitions,
                    bootstrap=self.bootstrap,
                    cancelled=self.cancelled,
                )
        observed = reply["tool_calls"]
        if [
            names.get(c["name"]) for c in observed
        ] != [c["function"]["name"] for c in actions]:
            raise RuntimeError("domain_dispatch_error")
        if any(c["is_error"] is not False for c in observed):
            raise RuntimeError("invalid_tool_arguments")
        if not actions and not reply["final_text"].strip():
            raise RuntimeError("empty_response")
        self.step("agent", "agent", [c["function"]["name"] for c in actions])
        message = {"role": "assistant", "content": None if actions else reply["final_text"]}
        if actions:
            message["tool_calls"] = actions
        return message

    def trajectory(self):
        return {
            "schema_version": "ATIF-v1.8",
            "session_id": str(uuid.uuid4()),
            "agent": {"name": self.agent, "version": self.version, "model_name": self.model},
            "steps": self.steps,
            "extra": {"redacted": True},
        }


def _argument_matches(actual, expected):
    # Simple Python allows an integer for a float, including array elements.
    # Keep integer parameters strict and never coerce JSON booleans to numbers.
    if type(expected) is float:
        return type(actual) in (int, float) and actual == expected
    if type(actual) is not type(expected):
        return False
    if isinstance(expected, list):
        return len(actual) == len(expected) and all(
            _argument_matches(a, b) for a, b in zip(actual, expected)
        )
    if isinstance(expected, dict):
        return actual.keys() == expected.keys() and all(
            _argument_matches(actual[k], v) for k, v in expected.items()
        )
    return actual == expected


def score_bfcl(data, msg):
    calls = msg.get("tool_calls") or []
    checks = {"one_submission": len(calls) == 1}
    if len(calls) == 1:
        name, expected = next(iter(data["ground_truth"][0].items()))
        f = calls[0]["function"]
        checks["function"] = f["name"] == name
        try:
            args = json.loads(f["arguments"], object_pairs_hook=_unique_keys)
        except (KeyError, TypeError, ValueError, RecursionError):
            args = None
        parameters = data.get("function", [{}])[0].get("parameters", {})
        required = set(parameters.get("required", []))
        checks["parameters"] = isinstance(args, dict) and args.keys() <= expected.keys()
        if checks["parameters"]:
            for k, choices in expected.items():
                # The empty-string alternative denotes omission. A required
                # parameter must have a real value even if its docs give a default.
                checks["argument/" + k] = (
                    any(_argument_matches(args[k], v) for v in choices if v != "" or k not in required)
                    if k in args
                    else k not in required and "" in choices
                )
    return checks


def simulate(job, complete, cancelled):
    host = DomainHost(job, complete, cancelled)
    try:
        with PiAgent() if host.agent == "pi" else nullcontext() as pi:
            host.pi = pi
            return _simulate(job, host)
    except RuntimeError as exc:
        # Only the Host's typed stop carries a public turn outcome. An
        # unrelated runner error must still reach the infrastructure handler.
        if host.invalid_submission:
            reason = host.rejection
        elif isinstance(exc, TurnStopped):
            reason = exc.reason
        elif str(exc) in {
            "pi_stopped", "invalid_tool_arguments", "disallowed_tool",
            "empty_response", "call_limit", "timeout",
        }:
            reason = str(exc)
        else:
            raise
        host.step("agent", "agent", [host.invalid_submission] if host.invalid_submission else [])
        evidence = {"tool": host.invalid_submission} if host.invalid_submission else {}
        checks = {"valid_tool_submission": False} if reason in {
            "invalid_tool_arguments", "disallowed_tool"
        } else {}
        return {
            "status": "fail", "reason": reason, "checks": checks,
            "evidence": evidence, "trajectory": host.trajectory(),
        }


def _simulate(job, host):
    if job["spec"]["kind"] == "bfcl":
        data = bfcl()[job["case_id"]]
        msg = host.action(
            data["question"][0], [{"type": "function", "function": f} for f in data["function"]]
        )
        checks = score_bfcl(data, msg)
        evidence = {"submitted": encode([c["function"]["name"] for c in msg.get("tool_calls", [])])}
    else:
        from .tau import run_tau

        with tempfile.TemporaryDirectory(prefix="tau-profile-") as directory:
            host.bootstrap = Path(directory) / "seed"
            checks, evidence = run_tau(job, host)
    ok = all(checks.values())
    return {
        "status": "pass" if ok else "fail",
        "reason": "verified" if ok else "verification_failed",
        "checks": checks,
        "evidence": evidence,
        "trajectory": host.trajectory(),
    }
