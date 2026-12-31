"""Public worker interface for private uploads and operator-curated Harbor tasks."""

import base64
import io
import os
import re
import time
import zipfile
from pathlib import Path

from agistack.trajectory import Recorder

from .archive import check_files, parse, validate_upload
from .runtime import PI_VERSION, Stop, available, invoke

__all__ = [
    "PI_VERSION",
    "available",
    "dataset_tasks",
    "dry_run",
    "run_pi",
    "run_task",
    "run_workspace",
    "validate_upload",
]
DATASETS = ("terminal-bench@2.1", "swebench-verified@1.0")
CURATED = Path(__file__).resolve().parents[1] / "tasks"


def dataset_tasks(dataset: str) -> dict[str, Path]:
    """Only provisioned snapshots. Never interpret a client-supplied path or URL."""
    directory = os.environ.get(
        "AGISTACK_EVAL_DATASETS",
        Path(__file__).resolve().parents[2] / "target/eval-datasets",
    )
    if not directory or dataset not in DATASETS:
        return {}
    root = Path(directory).resolve() / dataset
    if not root.is_dir() or root.is_symlink():
        return {}
    return {
        p.name: p
        for p in sorted(root.iterdir())
        if re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_+.-]{0,199}", p.name)
        and p.is_dir()
        and not p.is_symlink()
        and (p / "task.toml").is_file()
        and (p / "instruction.md").is_file()
        and (p / "tests/test.sh").is_file()
        and (p / "environment").is_dir()
    }


def _curated(task):
    if (
        task.parent != CURATED
        or task.is_symlink()
        or not (task / "task.toml").is_file()
    ):
        raise ValueError("unknown_task")
    archive = io.BytesIO()
    with zipfile.ZipFile(archive, "w") as z:
        for path in task.rglob("*"):
            if path.is_symlink():
                raise ValueError("invalid_task_file")
            if path.is_file():
                z.write(path, path.relative_to(task))
    return parse(archive.getvalue())


def _failure(reason):
    if reason not in {
        "cancelled",
        "timeout",
        "call_limit",
        "missing_inference",
        "provider_bad_reply",
        "model_mismatch",
        "provider_model_mismatch",
        "provider_unavailable",
        "gateway_error",
        "invalid_protocol",
        "disallowed_tool",
        "disallowed_path",
        "invalid_tool_arguments",
        "isolation_unavailable",
        "invalid_guest_response",
        "guest_exit",
        "missing_reward",
        "oracle_exit",
        "invalid_reward",
        "invalid_guest_request",
        "artifact_invalid",
        "invalid_trajectory",
        "benchmark_unavailable",
        "benchmark_error",
        "guest_error",
        "request_too_large",
        "relay_timeout",
        "answer_too_large",
        "turn_stopped",
    } and not re.fullmatch(r"provider_http_\d{3}", reason):
        reason = "isolation_error"
    status = (
        "fail"
        if reason
        in {
            "timeout",
            "call_limit",
            "disallowed_tool",
            "invalid_tool_arguments",
            "disallowed_path",
        }
        else "infra"
    )
    return {"status": status, "reason": reason, "reward": None, "trajectory": None}


def _verify(task, files, deadline, cancelled):
    selected = {
        name: data
        for name, data in files.items()
        if any(
            path == "/app"
            or "/app/" + name == path
            or ("/app/" + name).startswith(path + "/")
            for path in task.artifacts
        )
    }
    check_files(selected)
    reply = invoke(
        {
            "phase": "verify",
            "inputs": selected,
            "scripts": task.tests,
            "timeout": task.test_timeout,
        },
        deadline,
        cancelled,
    )
    if reply.get("status") in ("fail", "infra"):
        raise Stop(str(reply.get("reason", "missing_reward")))
    value = reply.get("reward")
    if type(value) not in (int, float) or not 0 <= value <= 1:
        raise Stop("invalid_reward")
    if value and reply.get("exit") != 0:
        raise Stop("invalid_reward")
    return value


def dry_run(archive: bytes, *, cancelled=lambda: False) -> dict:
    task = parse(archive)
    deadline = time.monotonic() + 240
    oracle = nop = None
    try:
        solved = invoke(
            {
                "phase": "oracle",
                "inputs": task.inputs,
                "scripts": task.solution,
                "timeout": 60,
            },
            deadline,
            cancelled,
        )
        if solved.get("status") != "done":
            raise Stop(str(solved.get("reason", "oracle_exit")))
        oracle = _verify(task, solved["files"], deadline, cancelled)
        nop = _verify(task, task.inputs, deadline, cancelled)
        ok = oracle == 1 and nop == 0
        status, reason = ("pass", "verified") if ok else ("fail", "control_failed")
    except (RuntimeError, ValueError, KeyError, TypeError) as exc:
        status, reason = "infra", _failure(str(exc))["reason"]
    return {"status": status, "reason": reason, "oracle": oracle, "nop": nop}


def _turn(harness, inputs, prompt, model, complete, deadline, cancelled, timeout):
    if harness not in ("pi", "agistack"):
        raise ValueError("unsupported_harness")
    recorder = Recorder(model, complete, False)
    calls = []
    result = _failure("missing_inference")
    try:
        response = invoke(
            {
                "phase": harness,
                "model": model,
                "inputs": inputs,
                "prompt": prompt,
                "timeout": timeout,
            },
            deadline,
            cancelled,
            recorder,
        )
        if response.get("status") != "done":
            result = _failure(str(response.get("reason")))
            if response.get("status") == "fail":
                result["status"] = "fail"
                if result["reason"] == "isolation_error":
                    result["reason"] = "turn_stopped"
        elif recorder.usage:
            for event in response["tool_calls"]:
                if (
                    event.get("name") not in {"read", "edit", "write"}
                    or type(event.get("is_error")) is not bool
                ):
                    raise Stop("invalid_trajectory")
                calls.append(
                    {
                        "step": len(calls) + 1,
                        "name": event["name"],
                        "is_error": event["is_error"],
                    }
                )
            if [c["name"] for c in calls] != recorder.requested:
                raise Stop("invalid_trajectory")
            check_files(response["files"])
            result.update(status="done", reason="completed", files=response["files"])
            content = response.get("content", "")
            result["reply"] = {
                "content": content,
                "final_text": content,
                "tool_calls": calls,
            }
    except (RuntimeError, ValueError, KeyError, AttributeError, TypeError) as exc:
        result = _failure(recorder.error or str(exc))
    trajectory = recorder.export(calls, result["status"], result["reason"])
    if harness == "pi":
        trajectory["agent"].update(name="pi", version=PI_VERSION)
    return {
        "paths": [
            p
            for p, c in zip(recorder.paths, calls)
            if c["name"] == "read" and not c["is_error"]
        ],
        "requested": recorder.requested,
        "reply": {"content": "", "final_text": "", "tool_calls": calls},
        "supervisor_calls": recorder.supervisor_calls,
        **result,
        "trajectory": trajectory,
    }


def run_workspace(
    *,
    harness: str,
    workspace: Path,
    prompt: str,
    model: str,
    complete,
    timeout_s: int,
    cancelled,
) -> dict:
    if workspace.is_symlink() or not workspace.is_dir():
        raise ValueError("invalid_workspace")
    inputs = {}
    for p in workspace.iterdir():
        if (
            not p.is_file()
            or p.is_symlink()
            or p.stat().st_nlink != 1
            or p.stat().st_size > 65536
        ):
            raise ValueError("invalid_workspace_input")
        inputs[p.name] = base64.b64encode(p.read_bytes()).decode()
    check_files(inputs)
    result = _turn(
        harness,
        inputs,
        prompt,
        model,
        complete,
        time.monotonic() + timeout_s,
        cancelled,
        timeout_s,
    )
    if result["status"] == "done":
        files = check_files(result.pop("files"))
        if any("/" in p for p in files) or not inputs.keys() <= files.keys():
            result.update(status="fail", reason="artifact_invalid")
        else:
            for name, content in files.items():
                with (workspace / name).open(
                    "wb" if name in inputs else "xb"
                ) as output:
                    output.write(content)
    return result


def run_pi(**kwargs) -> dict:
    return run_workspace(harness="pi", **kwargs)


def run_task(
    *,
    task: bytes | Path,
    harness: str,
    model: str,
    complete,
    cancelled=lambda: False,
    timeout_s=600,
) -> dict:
    deadline = time.monotonic() + timeout_s
    if isinstance(task, Path):
        task = task.resolve()
        if task.parent != CURATED:
            from .benchmark import run_benchmark

            if task not in dataset_tasks(task.parent.name).values():
                raise ValueError("unregistered_benchmark")
            return run_benchmark(task, harness, model, complete, deadline, cancelled)
        spec = _curated(task)
    else:
        spec = parse(task)
    turn = _turn(
        harness,
        spec.inputs,
        spec.prompt,
        model,
        complete,
        deadline,
        cancelled,
        min(timeout_s, spec.agent_timeout),
    )
    outcome = {
        k: turn[k]
        for k in ("status", "reason", "reward", "trajectory", "supervisor_calls")
    }
    if turn["status"] == "done":
        try:
            reward = _verify(spec, turn["files"], deadline, cancelled)
            outcome.update(
                status="pass" if reward == 1 else "fail",
                reward=reward,
                reason="verified" if reward == 1 else "verification_failed",
            )
        except (RuntimeError, KeyError, ValueError) as exc:
            outcome.update(
                {k: v for k, v in _failure(str(exc)).items() if k != "trajectory"}
            )
    outcome["trajectory"]["extra"].update(
        status=outcome["status"], reason=outcome["reason"]
    )
    return outcome
