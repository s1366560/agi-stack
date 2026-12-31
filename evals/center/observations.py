"""Request evidence for comparing harnesses. No prompt, argument or response text."""

import json
import re

from .catalog import encode


class Observations:
    def __init__(self):
        self.events = []
        self.previous = None

    def add(self, role, body, choice):
        # Observe provider output before either runtime normalizes it. A proposal
        # (including a truncated one) is not evidence of execution.
        msg = choice["message"]
        finish = choice.get("finish_reason")
        event = {
            "role": role,
            "finish": finish if finish in ("stop", "length", "tool_calls") else "other",
        }
        self.events.append(event)
        if role != "agent":
            self.previous = None
            return
        try:
            allowed = {f["function"]["name"] for f in body.get("tools") or []}
            actions = []
            signature = []
            for call in msg.get("tool_calls") or []:
                f = call["function"]
                name, args = f["name"], f["arguments"]
                safe = name in allowed and re.fullmatch(
                    r"eval_[a-zA-Z0-9_]{1,59}", name
                )
                actions.append(
                    {
                        "name": name if safe else "unregistered",
                        "bytes": len(args.encode()),
                    }
                )
                if finish != "length":
                    signature.append((name, encode(json.loads(args))))
            if actions:
                event["proposals"] = actions
            if signature and signature == self.previous:
                event["same_as_previous"] = True
            self.previous = signature
            if not actions and not msg.get("content"):
                event["empty"] = True
            elif not actions and any(
                name in msg["content"] or name.removeprefix("eval_") in msg["content"]
                for name in allowed
            ):
                event["tool_name_in_text"] = True
        except (AttributeError, KeyError, TypeError, ValueError, RecursionError):
            self.previous = None
            event["malformed"] = True

    def attach(self, result, claim):
        events = list(self.events)
        if not events:
            return
        trace = result.get("trajectory")
        if not trace:
            # Even a terminated runner can leave metered requests. Explicitly
            # label these as observations, without fabricating tool results.
            trace = {
                "schema_version": "ATIF-v1.8",
                "session_id": claim["id"],
                "agent": {
                    "name": claim["agent_id"],
                    "version": claim["spec"]["versions"][claim["agent_id"]],
                    "model_name": claim["spec"]["model"],
                },
                "steps": [{"source": "user", "step_id": 1, "message": "[task omitted]"}]
                + [
                    {
                        "source": "agent",
                        "step_id": i,
                        "message": "[response omitted]",
                        "extra": {"role": event["role"]},
                    }
                    for i, event in enumerate(events, 2)
                ],
                "extra": {"redacted": True, "record_source": "meter_only"},
            }
            result["trajectory"] = trace
        trace["extra"].update(
            agent_id=claim["agent_id"],
            build=claim["spec"]["versions"][claim["agent_id"]],
            protocol_version=claim["spec"]["protocol_version"],
            requests=events,
        )
