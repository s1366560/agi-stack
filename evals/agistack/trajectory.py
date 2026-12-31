"""ATIF from observable requests and actual Host tool outcomes, without raw content."""

import json
import re
import uuid
from pathlib import PurePosixPath

from .meter import totals, usage_metrics

TOOLS = {"read", "write", "edit"}
VERDICT = "submit_supervisor_verdict"


def submitted_calls(reply):
    """A length-limited proposal is not a submission. The Host owns recovery."""
    choice = reply["choices"][0]
    if choice.get("finish_reason") == "length":
        return []
    return choice["message"].get("tool_calls") or []


def _validate_tool(call, offered):
    fn = call["function"]
    if fn["name"] not in offered:
        raise RuntimeError("disallowed_tool")
    try:
        args = json.loads(fn["arguments"])
    except (ValueError, TypeError):
        raise RuntimeError("invalid_tool_arguments") from None
    if type(args) is not dict:
        raise RuntimeError("invalid_tool_arguments")
    path = args.get("path", ".")
    if (
        not isinstance(path, str)
        or PurePosixPath(path).is_absolute()
        or ".." in PurePosixPath(path).parts
        or "\\" in path
        or "\x00" in path
    ):
        raise RuntimeError("disallowed_path")
    return fn["name"], str(PurePosixPath(path))


class Recorder:
    def __init__(self, model, complete, priced=False, *, allowed=None):
        self.allowed = TOOLS if allowed is None else frozenset(allowed)
        self.model = model
        self.complete = complete
        self.priced = priced
        self.steps = [{"step_id": 1, "source": "user", "message": "[task omitted]"}]
        self.usage = []
        self.error = None
        self.requested = []
        self.paths = []
        self.supervisor_calls = 0

    def __call__(self, body):
        if self.error:
            raise RuntimeError(self.error)
        try:
            if body["model"] != self.model:
                raise RuntimeError("model_mismatch")
            catalog = body.get("tools") or []
            supervisor = [t["function"]["name"] for t in catalog] == [VERDICT]
            if supervisor:
                self.supervisor_calls += 1
            tools = (
                catalog
                if supervisor
                else [t for t in catalog if t["function"]["name"] in self.allowed]
            )
            filtered = dict(body)
            if tools:
                filtered["tools"] = tools
            else:
                filtered.pop("tools", None)
                filtered.pop("tool_choice", None)
            self.usage.append({})
            try:
                reply = self.complete(filtered)
            except RuntimeError as exc:
                if str(exc) in {"call_limit", "model_mismatch", "request_too_large"}:
                    self.usage.pop()
                    self.supervisor_calls -= int(supervisor)
                raise
            metrics = usage_metrics(self.model if self.priced else None, reply)
            self.usage[-1] = metrics
            message = reply["choices"][0]["message"]
            step = {
                "source": "agent",
                "step_id": len(self.steps) + 1,
                "model_name": self.model,
                "message": "[response omitted]" if message.get("content") else "",
                "metrics": {
                    "prompt_tokens": metrics["input_tokens"],
                    "completion_tokens": metrics["output_tokens"],
                    "cached_tokens": metrics["cached_tokens"],
                    "cost_usd": metrics["cost_usd"],
                },
            }
            step["extra"] = {"role": "supervisor" if supervisor else "main"}
            if reply["choices"][0].get("finish_reason") == "length":
                step["extra"]["finish_reason"] = "length"
            self.steps.append(step)
            offered = {t["function"]["name"] for t in tools}
            for index, call in enumerate(submitted_calls(reply), 1):
                name, path = _validate_tool(call, offered)
                if not supervisor:
                    self.requested.append(name)
                    self.paths.append(path)
                step.setdefault("tool_calls", []).append(
                    {
                        "tool_call_id": f"tool-{len(self.steps)}-{index}",
                        "function_name": name,
                        "arguments": {},
                        "extra": {"arguments_redacted": True},
                    }
                )
            return reply
        except RuntimeError as exc:
            code = str(exc)
            safe = {
                "call_limit",
                "model_mismatch",
                "provider_model_mismatch",
                "provider_bad_reply",
                "provider_unavailable",
                "disallowed_tool",
                "disallowed_path",
                "invalid_tool_arguments",
                "request_too_large",
                "relay_timeout",
            }
            self.error = (
                code
                if code in safe or re.fullmatch(r"provider_http_\d{3}", code)
                else "gateway_error"
            )
            raise RuntimeError(self.error) from None
        except (KeyError, IndexError, TypeError, ValueError, AttributeError):
            self.error = "invalid_protocol"
            raise RuntimeError(self.error) from None

    def export(self, outcomes, status, reason):
        # Only link outcomes when the actual sequence agrees with the model trace.
        if self.requested == [c["name"] for c in outcomes]:
            results = iter(outcomes)
            for step in self.steps:
                if "tool_calls" in step and step["extra"]["role"] == "main":
                    step["observation"] = {
                        "results": [
                            {
                                "source_call_id": call["tool_call_id"],
                                "extra": {"is_error": next(results)["is_error"]},
                                "content": "[output omitted]",
                            }
                            for call in step["tool_calls"]
                        ]
                    }
        stats = totals(self.usage)
        return {
            "schema_version": "ATIF-v1.8",
            "session_id": str(uuid.uuid4()),
            "agent": {
                "name": "agistack-headless-adapter",
                "version": "0.1.0",
                "model_name": self.model,
            },
            "steps": self.steps,
            "final_metrics": {
                "total_steps": len(self.steps),
                "total_prompt_tokens": stats["input_tokens"],
                "total_completion_tokens": stats["output_tokens"],
                "total_cached_tokens": stats["cached_tokens"],
                "total_cost_usd": stats["cost_usd"],
            },
            "extra": {"status": status, "reason": reason, "redacted": True},
        }
