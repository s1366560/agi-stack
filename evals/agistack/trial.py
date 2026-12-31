"""One headless turn, shared by the local runner and the Harbor container."""

import argparse
import json
import sqlite3
import time
from pathlib import Path

from .host import TurnStopped, run_host
from .meter import serve, totals
from .trajectory import Recorder


def write_json(path, data):
    with path.open("x", encoding="utf-8") as stream:
        json.dump(data, stream, indent=2, ensure_ascii=False, allow_nan=False)
        stream.write("\n")


def execute(
    *,
    bundle,
    workspace,
    prompt,
    model,
    complete,
    output,
    timeout_s=300,
    priced=False,
    verifier=None,
):
    output.mkdir(mode=0o700, parents=True, exist_ok=True)
    start = time.monotonic()
    recorder = Recorder(model, complete, priced)
    status, reason, checks, calls = "infra", "host_error", {}, []
    try:
        with serve(recorder) as (base_url, token):
            reply = run_host(
                bundle=bundle,
                workspace=workspace,
                prompt=prompt,
                model=model,
                base_url=base_url,
                token=token,
                timeout_s=timeout_s,
            )
        calls = reply["tool_calls"]
        if not recorder.usage:
            reason = "missing_inference"
        elif verifier is None:
            status, reason = "done", "completed"
        else:
            checks = verifier(reply, recorder.requested, recorder.paths)
            if checks and all(checks.values()):
                status, reason = "pass", "verified"
            else:
                status, reason = "fail", "verification_failed"
    except (TimeoutError, RuntimeError) as exc:
        calls = getattr(exc, "tool_calls", [])
        if isinstance(exc, TimeoutError):
            status, reason = "fail", "timeout"
        elif isinstance(exc, TurnStopped):
            status, reason = "fail", exc.reason
    except (OSError, sqlite3.Error, ValueError, KeyError):
        reason = "environment_error"
    if recorder.error:
        reason = recorder.error
        status = (
            "fail"
            if reason
            in {"call_limit", "invalid_tool_arguments", "disallowed_tool", "disallowed_path"}
            else "infra"
        )
    result = {
        "status": status,
        "reason": reason,
        "model": model,
        "checks": checks,
        "tool_calls": calls,
        "supervisor_calls": recorder.supervisor_calls,
        "elapsed_s": round(time.monotonic() - start, 3),
        **totals(recorder.usage),
    }
    write_json(output / "trajectory.json", recorder.export(calls, status, reason))
    write_json(output / "result.json", result)
    return result


def main():
    from .relay import relay

    parser = argparse.ArgumentParser()
    for name in ("bundle", "workspace", "prompt-file", "output", "relay-dir"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--priced", action="store_true")
    parser.add_argument("--timeout-s", type=int, default=300)
    args = parser.parse_args()
    result = execute(
        bundle=args.bundle,
        workspace=args.workspace,
        prompt=args.prompt_file.read_text(encoding="utf-8"),
        output=args.output,
        model=args.model,
        complete=lambda body: relay(args.relay_dir, body),
        timeout_s=args.timeout_s,
        priced=args.priced,
    )
    return 2 if result["status"] == "infra" else 0


if __name__ == "__main__":
    raise SystemExit(main())
