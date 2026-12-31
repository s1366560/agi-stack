"""Pi SDK domain runner. The interpreter and the SDK live inside runsc only."""

import json
import os
import re
import subprocess
import time
import uuid
from contextlib import suppress
from functools import lru_cache
from pathlib import Path

from . import runtime

PI_VERSION = runtime.PI_VERSION


def _validate_tools(tools):
    names = set()
    for item in tools:
        name = item["name"]
        if (
            not isinstance(name, str)
            or not re.fullmatch(r"eval_[a-zA-Z0-9_]{1,59}", name)
            or name in names
            or not isinstance(item.get("input_schema"), dict)
        ):
            raise RuntimeError("invalid_domain_tool")
        names.add(name)
    if len(names) > 100 or len(json.dumps(tools).encode()) > 100_000:
        raise RuntimeError("invalid_domain_tool")
    return names


class PiAgent:
    """One isolated process per trial. Each run opens a fresh Pi agent session."""

    def __init__(self):
        self.process = None
        self.name = "agi-pi-" + uuid.uuid4().hex

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        if self.process is None:
            return
        p = self.process
        self.process = None
        with suppress(OSError):
            p.stdin.close()
        if not exc[0]:
            with suppress(subprocess.TimeoutExpired):
                p.wait(timeout=2)
        if p.poll() is None:
            with suppress(OSError, subprocess.SubprocessError):
                runtime._docker("rm", "--force", self.name)
            p.kill()
        p.wait()
        p.stdout.close()

    def _exchange(self, spec, deadline, cancelled, complete):
        runtime.check(deadline, cancelled)
        try:
            if self.process is None:
                image = runtime._image("pi")
                self.process = subprocess.Popen(
                    runtime._command(self.name, "pi-agent", image),
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL,
                    start_new_session=True,
                )
            response = runtime._exchange(self.process, spec, complete, deadline, cancelled)
        except (OSError, subprocess.SubprocessError) as exc:
            raise RuntimeError("pi_unavailable") from exc
        except (ValueError, TypeError, LookupError, RecursionError) as exc:
            raise RuntimeError("invalid_guest_response") from exc
        if response.get("status") == "error":
            raise RuntimeError("pi_protocol_error")
        if response.get("agent") != "pi" or response.get("version") != PI_VERSION:
            raise RuntimeError("pi_identity_mismatch")
        return response

    def run(self, *, prompt, model, eval_tools, complete, deadline, cancelled):
        allowed = _validate_tools(eval_tools)
        truncated = set()
        submitted = []
        requests = 0

        def dispatch(body):
            nonlocal requests
            if body.get("model") != model:
                raise RuntimeError("model_mismatch")
            tools = body.get("tools") or []
            if len(tools) != len(allowed) or {t["function"]["name"] for t in tools} != allowed:
                raise RuntimeError("pi_protocol_error")
            requests += 1
            result = complete(body)
            choice = result["choices"][0]
            native = choice["message"].get("tool_calls") or []
            if choice.get("finish_reason") == "length":
                truncated.update(t["id"] for t in native)
            else:
                submitted.extend(t["function"]["name"] for t in native)
            return result

        result = self._exchange(
            {"prompt": prompt, "model": model, "tools": eval_tools},
            deadline, cancelled, dispatch,
        )
        if not requests:
            raise RuntimeError("missing_inference")
        if result.get("status") == "stopped":
            raise RuntimeError("pi_stopped")
        if (result.get("status") != "done" or not isinstance(result.get("final_text"), str)
                or not isinstance(result.get("tool_calls"), list)):
            raise RuntimeError("invalid_guest_response")
        calls = []
        for event in result["tool_calls"]:
            if not isinstance(event, dict) or type(event.get("is_error")) is not bool:
                raise RuntimeError("invalid_guest_response")
            if event.get("id") in truncated and event["is_error"]:
                continue
            if event.get("name") not in allowed:
                raise RuntimeError("disallowed_tool")
            calls.append({"name": event["name"], "step": len(calls) + 1, "is_error": event["is_error"]})
        if [c["name"] for c in calls] != submitted:
            raise RuntimeError("invalid_trajectory")
        if not calls and not result["final_text"].strip():
            raise RuntimeError("empty_response")
        return {"final_text": result["final_text"], "tool_calls": calls}


def run_pi(*, prompt, model, eval_tools, complete, deadline, cancelled):
    with PiAgent() as agent:
        return agent.run(
            prompt=prompt, model=model, eval_tools=eval_tools, complete=complete,
            deadline=deadline, cancelled=cancelled,
        )


# The operator image is pinned by version and checked by isolation.build. Catalog
# reads must not launch a container. Before sending any prompt, the real guest
# checks the SDK and Node versions and the exact set of active tools again.
@lru_cache(maxsize=2)
def _probe(host, minute):
    try:
        return (Path(__file__).parent / "pi/agent.mjs").is_file() and bool(runtime._image("pi"))
    except (OSError, RuntimeError, subprocess.SubprocessError):
        return False


def available():
    return _probe(os.getenv("DOCKER_HOST"), int(time.monotonic() // 60))
