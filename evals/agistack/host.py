"""Run one isolated AGI Stack turn against an explicitly supplied local meter."""

import json
import math
import os
import shutil
import signal
import sqlite3
import subprocess
import tempfile
import time
from contextlib import closing, suppress
from pathlib import Path
from urllib.parse import urlsplit


def _local_gateway(base_url):
    url = urlsplit(base_url)
    if (
        url.scheme != "http"
        or url.hostname not in {"127.0.0.1", "::1"}
        or not url.port
        or url.username is not None
        or url.query
        or url.fragment
    ):
        raise ValueError("Expected a loopback HTTP meter URL with an explicit port")
    return base_url.rstrip("/")


class TurnStopped(RuntimeError):
    """Only the small set of public CLI stop codes crosses the data boundary."""

    def __init__(self, reason):
        super().__init__(reason)
        self.reason = reason


def _invoke(command, env, cwd, deadline, cancelled=None):
    # Never forward the parent environment, stderr or a subprocess exception
    # containing the command line to the public scoring output.
    with subprocess.Popen(
        command,
        cwd=cwd,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=True,
    ) as process:
        try:
            while True:
                remaining = max(0, deadline - time.monotonic())
                try:
                    stdout, stderr = process.communicate(
                        timeout=min(0.5, remaining) if cancelled else remaining
                    )
                    break
                except subprocess.TimeoutExpired:
                    if not cancelled or cancelled() or time.monotonic() >= deadline:
                        raise
        except (subprocess.TimeoutExpired, KeyboardInterrupt) as exc:
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            process.communicate()
            if isinstance(exc, KeyboardInterrupt):
                raise
            raise TimeoutError("AGI Stack exceeded its task time limit") from None
    if process.returncode:
        for reason in (
            "awaiting_human",
            "awaiting_user",
            "loop_paused",
            "supervisor_unavailable",
        ):
            if f"is paused ({reason})".encode() in stderr:
                raise TurnStopped(reason)
        for reason in (
            "error",
            "aborted",
            "refusal",
            "max_steps",
            "max_tokens",
            "failed",
            "cancelled",
        ):
            if f"did not complete ({reason})".encode() in stderr:
                raise TurnStopped("turn_" + reason)
        raise RuntimeError(f"AGI Stack exited with status {process.returncode}")
    return stdout


def _trace(database, model):
    """Check the actual route and join tool requests to their recorded outcomes.

    Each disposable profile contains just one session. Do not expose raw
    arguments, tool data, messages, or model-generated call identifiers.
    """
    seen_route = False
    calls = []
    pending = {}
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
        for (row,) in db.execute(
            "SELECT envelope_json FROM segment_events ORDER BY seq"
        ):
            payload = json.loads(row)["payload"]
            kind, data = payload["type"], payload.get("data", {})
            if kind == "request_header":
                header = data["header"]
                if (
                    header["provider"] != "openai_compatible"
                    or header["model"] != model
                ):
                    raise RuntimeError("Unexpected AGI Stack model binding")
                seen_route = True
            elif kind == "tool_call":
                item = {"name": data["name"], "step": data["step"], "is_error": None}
                pending[data["call_id"]] = item
                calls.append(item)
            elif kind == "tool_result":
                item = pending.pop(data["call_id"], None)
                if item is not None:
                    item["is_error"] = data["is_error"]
    if not seen_route:
        raise RuntimeError("Missing AGI Stack model binding")
    return calls


def run_host(
    *,
    bundle,
    workspace,
    prompt,
    base_url,
    token,
    model,
    timeout_s=300,
    eval_tools=None,
    cancelled=None,
    bootstrap=None,
):
    """Return a completed headless JSON reply, leaving only task edits in workspace."""
    gateway = _local_gateway(base_url)
    if not token.strip() or not model.strip() or not prompt.strip():
        raise ValueError("A meter token, model and prompt are required")
    if not math.isfinite(timeout_s) or timeout_s <= 0:
        raise ValueError("Expected a positive timeout")
    bundle = Path(bundle).resolve(strict=True)
    workspace = Path(workspace).resolve(strict=True)
    deadline = time.monotonic() + timeout_s
    with tempfile.TemporaryDirectory(prefix="agistack-turn-") as tmp:
        data = Path(tmp) / "data"
        if data.is_relative_to(workspace) or bundle.is_relative_to(workspace):
            raise ValueError(
                "Keep the bundle and temporary profile outside the task workspace"
            )
        profile = data / "profiles" / "headless"
        profile.mkdir(parents=True)
        shutil.copyfile(
            bundle / "trusted_publishers.json", profile / "trusted_publishers.json"
        )
        env = {
            "HOME": tmp,
            "TMPDIR": tmp,
            "PATH": "/usr/local/bin:/usr/bin:/bin",
            "AGISTACK_MODELS_DEV_OFFLINE": "1",
            "AGISTACK_HITL_INLINE_PARK_MS": "0",
        }
        cache = os.environ.get("AGISTACK_HEADLESS_WASM_CACHE")
        if cache and not Path(cache).resolve().is_relative_to(workspace):
            env["AGISTACK_HEADLESS_WASM_CACHE"] = cache
        command = [
            str(bundle / "agistack-host"),
            "--profile",
            "headless",
            "--data-dir",
            str(data),
            "--workspace",
            str(workspace),
            "--session",
            "eval",
        ]
        for name in ("llm-router", "agent-runtime", "tools-workspace"):
            command += ["--plugin-package", str(bundle / f"agistack.{name}.agipkg")]

        # EOF installs the signed plugins and initializes the current schema
        # without any prompt. Set only the router's public binding while the
        # process is stopped. This database is private to the new trial.
        # A simulator may need dozens of independent turns. Reuse only the
        # pre-prompt snapshot within this one trial. Never seed from a live
        # database, a previous conversation, or a tenant-supplied directory.
        if bootstrap is not None and bootstrap.is_dir():
            shutil.copytree(bootstrap, data, dirs_exist_ok=True)
        else:
            _invoke(command, env, workspace, deadline)
            if bootstrap is not None:
                shutil.copytree(data, bootstrap)
        binding = {"provider": "openai_compatible", "model": model, "base_url": gateway}
        with closing(sqlite3.connect(data / "agistack.db")) as db, db:
            db.execute(
                "INSERT INTO runtime_settings(namespace, value_json, updated_at_ms) VALUES(?,?,?)",
                (
                    "kv:default:agistack.llm-router:active_binding",
                    json.dumps(binding),
                    time.time_ns() // 1_000_000,
                ),
            )
        env.update(
            LLM_PROVIDER=binding["provider"],
            LLM_MODEL=model,
            LLM_BASE_URL=gateway,
            OPENAI_COMPATIBLE_API_KEY=token,
        )
        try:
            if eval_tools is not None:
                env["AGISTACK_HEADLESS_EVAL_TOOLS"] = json.dumps(
                    eval_tools, ensure_ascii=False
                )
            options = {"cancelled": cancelled} if cancelled else {}
            output = _invoke(
                command + ["--prompt=" + prompt], env, workspace, deadline, **options
            )
        except (RuntimeError, TimeoutError) as exc:
            # A paused turn may have already changed the workspace. Preserve its
            # observed tool outcomes before removing the disposable database.
            with suppress(sqlite3.Error, ValueError, RuntimeError, KeyError):
                exc.tool_calls = _trace(data / "agistack.db", model)
            raise
        try:
            reply = json.loads(output)
        except ValueError:
            raise RuntimeError("Invalid headless response") from None
        if not isinstance(reply, dict) or reply.get("reason") != "completed":
            raise RuntimeError("Headless turn did not complete")
        reply["tool_calls"] = _trace(data / "agistack.db", model)
        return reply
