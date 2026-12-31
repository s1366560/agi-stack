"""Run prepared end-state checks with a real Host. No paid requests by default."""

import argparse
import json
import os
import uuid
from contextlib import nullcontext
from pathlib import Path
from tempfile import TemporaryDirectory

from .meter import PRICES, LocalMeter, Meter
from .report import render, summarize
from .suite import cases, prepare, verify
from .trial import execute, write_json


class Script:
    """Offline transport fixture. No reference action crosses the live API boundary."""

    def __init__(self, case, max_calls):
        self.remaining = max_calls
        self.actions = iter(case.actions)
        self.final = case.final_text

    def complete(self, body):
        if not self.remaining:
            raise RuntimeError("call_limit")
        self.remaining -= 1
        action = next(self.actions, None)
        message = {"role": "assistant", "content": self.final if not action else None}
        if action:
            message["tool_calls"] = [
                {
                    "id": "call_" + uuid.uuid4().hex,
                    "type": "function",
                    "function": {
                        "name": action["name"],
                        "arguments": json.dumps(action["arguments"]),
                    },
                }
            ]
        return {
            "model": body["model"],
            "choices": [
                {
                    "index": 0,
                    "message": message,
                    "finish_reason": "tool_calls" if action else "stop",
                }
            ],
        }


def check(case, workspace, reply, requested, paths):
    checks = verify(case, workspace, reply["final_text"])
    observed = reply["tool_calls"]
    checks["tools_observed"] = requested == [c["name"] for c in observed]
    reads = {
        path for c, path in zip(observed, paths) if c["name"] == "read" and c["is_error"] is False
    }
    checks["read_inputs"] = set(case.inputs).issubset(reads)
    if case.read_only:
        checks["no_write_attempt"] = not ({"edit", "write"} & set(requested))
    return checks


def run(args, case, attempt, key):
    if args.mode == "deepseek":
        meter = Meter(args.model, key, args.max_calls)
    elif args.mode == "local":
        meter = LocalMeter(args.model, args.local_url, args.max_calls)
    else:
        meter = nullcontext(Script(case, args.max_calls))
    name = f"{case.id}-{attempt:02d}"
    with TemporaryDirectory(prefix="agistack-case-") as tmp, meter as client:
        workspace = Path(tmp).resolve() / "work"
        prepare(case, workspace)
        result = execute(
            bundle=args.bundle,
            workspace=workspace,
            prompt=case.prompt,
            model=args.model,
            complete=client.complete,
            output=args.output / name,
            timeout_s=args.timeout,
            priced=args.mode == "deepseek",
            verifier=lambda reply, names, paths: check(case, workspace, reply, names, paths),
        )
        if args.mode != "scripted":
            result.update(client.stats())
        return dict(
            result,
            case_id=case.id,
            category=case.category,
            attempt=attempt,
            mode=args.mode,
            max_calls=args.max_calls,
            timeout_s=args.timeout,
            trajectory=f"{name}/trajectory.json",
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("scripted", "local", "deepseek"), default="scripted")
    parser.add_argument("--model")
    parser.add_argument("--local-url", help="Loopback OpenAI base URL for --mode local only")
    parser.add_argument("--case", choices=[c.id for c in cases()], action="append")
    parser.add_argument("--attempts", type=int, default=1)
    parser.add_argument("--max-calls", type=int, default=10)
    parser.add_argument(
        "--timeout", type=int, default=300, help="Wall time per Host turn in seconds"
    )
    parser.add_argument(
        "--bundle", type=Path, default=Path(__file__).resolve().parents[2] / "target/agistack-eval"
    )
    parser.add_argument("--output", type=Path, required=True, help="New output directory")
    args = parser.parse_args()
    key = os.environ.pop("DEEPSEEK_API_KEY", None)
    if not (args.bundle / "agistack-host").is_file():
        parser.error("Build the signed bundle with node evals/agistack/bundle.mjs first")
    if min(args.attempts, args.max_calls, args.timeout) < 1:
        parser.error("Attempts, max calls and timeout must be positive")
    if args.mode == "deepseek":
        args.model = args.model or "deepseek-flash"
        if not key or not key.strip() or args.model not in PRICES:
            parser.error("Provide DEEPSEEK_API_KEY and a supported DeepSeek model")
    elif args.mode == "local":
        if not args.local_url or not args.model:
            parser.error("Local mode requires --model and --local-url")
        try:
            LocalMeter(args.model, args.local_url)
        except ValueError:
            parser.error("Invalid local model URL")
    elif args.model:
        parser.error("Scripted mode uses a fixed test model")
    else:
        args.model = "scripted"
    if args.local_url and args.mode != "local":
        parser.error("--local-url requires --mode local")
    try:
        args.output.mkdir(mode=0o700, parents=True)
    except FileExistsError:
        parser.error("Choose a new output directory")
    rows = []
    stop = False
    selected = [c for c in cases() if not args.case or c.id in args.case]
    with (args.output / "trials.jsonl").open("x", encoding="utf-8") as stream:
        for attempt in range(1, args.attempts + 1):
            for case in selected:
                row = run(args, case, attempt, key)
                rows.append(row)
                print(json.dumps(row, ensure_ascii=False), file=stream, flush=True)
                print(
                    f"{case.id} {attempt}  {row['status']}  {row['reason']}  {row['elapsed_s']}s",
                    flush=True,
                )
                # Do not keep sending requests after endpoint or credential failures.
                if row["status"] == "infra" and row["reason"] != "host_error":
                    stop = True
                    break
            if stop:
                break
    summary = summarize(rows)
    summary["planned_trials"] = len(selected) * args.attempts
    write_json(args.output / "summary.json", summary)
    print(render(summary))
    if summary["n_infra"]:
        return 2
    return 0 if summary["n_pass"] == len(rows) else 1


if __name__ == "__main__":
    raise SystemExit(main())
