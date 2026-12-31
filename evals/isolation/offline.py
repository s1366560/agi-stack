"""Air-gapped execution of the two operator-provisioned, single-service Harbor suites.

The model can only submit commands to a disposable unprivileged guest. No model
credentials, Docker socket, reference solution or hidden tests are mounted.
"""

import io
import json
import os
import re
import subprocess
import tarfile
import tempfile
import time
import tomllib
import uuid
from contextlib import contextmanager
from pathlib import Path

from agistack.host import TurnStopped, run_host
from agistack.meter import serve
from agistack.suite import _unique_keys
from agistack.trajectory import VERDICT, Recorder, submitted_calls

from . import DATASETS
from .prepare import SWE_TASKS, TERMINAL_TASKS
from .runtime import PI_VERSION, Stop, _docker, check

SHELL = {
    "name": "eval_bash",
    "description": "Run a Bash command in the task container. Files persist between calls. Each call starts in the task directory. No internet. Limit output to 12000 characters.",
    "input_schema": {
        "type": "object",
        "properties": {"command": {"type": "string"}},
        "required": ["command"],
        "additionalProperties": False,
    },
}
RECEIPT = "Action submitted. End this turn now."
# Mirrors the AGI runtime admission bound for diagnostic attribution only.
# The Host owns validation and recovery. This adapter never rewrites a call.
RECOVERY_ARGUMENT_BYTES = 4096


def offline_image(task):
    """Only operator-built images on the pinned task lists, never an upload."""
    key = (task.parent.name, task.name)
    if key[0] == DATASETS[0] and key[1] in TERMINAL_TASKS:
        prefix = "agistack-terminal:"
    elif key[0] == DATASETS[1] and key[1] in SWE_TASKS:
        prefix = "agistack-swe-django:"
    else:
        return None
    settings = tomllib.loads((task / "task.toml").read_text()).get("environment", {})
    image = settings.get("docker_image", "")
    if not isinstance(image, str) or not re.fullmatch(
        prefix + r"[a-zA-Z0-9._-]+", image
    ):
        return None
    return image


def installed(images):
    """The catalog must never pull from a registry or build on a read."""
    try:
        if (
            Path(_docker("info", "--format", "{{.Runtimes.runsc.Path}}")).name
            != "runsc"
        ):
            return set()
        local = _docker(
            "image", "ls", "--format", "{{.Repository}}:{{.Tag}}"
        ).splitlines()
        return set(images).intersection(local)
    except (OSError, subprocess.SubprocessError):
        return set()


def failed_tests(output):
    return sorted(set(re.findall(r"(?m)^(?:FAILED|ERROR) [^\s:]+::([\w.]+)", output)))[
        :50
    ]


class Bridge:
    """Execute only acknowledged submissions, once per harness call ID."""

    def __init__(self, run):
        self.run = run
        self.pending = {}
        self.results = {}
        self.codes = []
        self.truncated = set()
        self.length_stops = 0
        self.last_failure = None
        self.argument_bytes = None

    def record(self, reply):
        choice = reply["choices"][0]
        message = choice["message"]
        self.last_failure = None
        self.argument_bytes = None
        if choice.get("finish_reason") == "length":
            self.length_stops += 1
            self.last_failure = (
                "recovery_failed" if self.length_stops > 1 else "turn_max_tokens"
            )
            for item in message.get("tool_calls") or []:
                # Even parseable arguments can be a prefix. Remember only the
                # ID so Pi's synthetic failure can be replayed without dispatch.
                key = item.get("id")
                if isinstance(key, str) and key:
                    if key in self.pending or key in self.results:
                        raise Stop("invalid_trajectory")
                    self.truncated.add(key)
            return
        calls = submitted_calls(reply)
        text = message.get("content") or ""
        if not calls and not isinstance(text, str):
            raise Stop("invalid_protocol")
        if not calls and not text.strip():
            self.last_failure = "empty_response"
        for item in calls:
            self.remember(item)
        if self.length_stops and len(calls) == 1:
            size = len(calls[0]["function"]["arguments"].encode())
            if size > RECOVERY_ARGUMENT_BYTES:
                self.last_failure = "recovery_argument_limit"
                self.argument_bytes = size

    def remember(self, item):
        key = item.get("id")
        function = item["function"]
        if (
            not isinstance(key, str)
            or not key.strip()
            or key in self.pending
            or key in self.results
            or key in self.truncated
            or function["name"] != "eval_bash"
        ):
            raise Stop("invalid_trajectory")
        try:
            data = json.loads(function["arguments"], object_pairs_hook=_unique_keys)
        except (ValueError, TypeError, RecursionError):
            raise Stop("invalid_tool_arguments") from None
        if not isinstance(data, dict) or set(data) != {"command"}:
            raise Stop("invalid_tool_arguments")
        command = data["command"]
        if (
            not isinstance(command, str)
            or "\0" in command
            or len(command.encode()) > 65536
        ):
            raise Stop("invalid_tool_arguments")
        self.pending[key] = command

    def observe(self, message):
        if message.get("role") != "tool":
            return message
        key = message.get("tool_call_id")
        if not isinstance(key, str):
            raise Stop("invalid_trajectory")
        if key in self.truncated:
            # Pi 1.10 emits this tool result even though execute() was never
            # called. A success receipt for a truncated proposal is invalid.
            if "was not executed: the response hit the output token limit" in str(
                message.get("content")
            ):
                return message
            raise Stop("invalid_trajectory")
        if key in self.pending and key != next(iter(self.pending)):
            raise Stop("invalid_trajectory")
        if (
            key in self.pending
            and message.get("content") == "Tool batch stopped before dispatch."
        ):
            # Supervisor interrupted this batch. Preserve the intervention for
            # the next turn and never dispatch the command in the guest.
            self.pending.pop(key)
            self.codes.append(None)
            self.results[key] = message["content"]
        if key in self.pending and str(message.get("content")).startswith(RECEIPT):
            self.last_failure = None
            code, text = self.run(self.pending.pop(key))
            self.codes.append(code)
            self.results[key] = f"exit {code}\n{text}"
        if key not in self.results:
            raise Stop("invalid_trajectory")
        return dict(
            message, content=message["content"].replace(RECEIPT, self.results[key], 1)
        )


def _adapter(*, harness, prompt, model, eval_tools, complete, deadline, cancelled):
    common = {
        "prompt": prompt,
        "model": model,
        "eval_tools": eval_tools,
        "cancelled": cancelled,
    }
    if harness == "pi":
        from .pi_agent import run_pi

        return run_pi(**common, complete=complete, deadline=deadline)
    if harness != "agistack":
        raise ValueError("unsupported_harness")
    with tempfile.TemporaryDirectory() as workspace, serve(complete) as (url, token):
        return run_host(
            **common,
            bundle=os.environ.get(
                "AGISTACK_EVAL_BUNDLE",
                Path(__file__).resolve().parents[2] / "target/agistack-eval",
            ),
            workspace=workspace,
            base_url=url,
            token=token,
            timeout_s=max(1, deadline - time.monotonic()),
        )


def _agent(task, model, bridge, deadline, cancelled, rec, harness):
    errors = []

    def dispatch(body):
        try:
            check(deadline, cancelled)
            tools = body.get("tools") or []
            if [f["function"]["name"] for f in tools] == [VERDICT]:
                return rec(body)
            messages = [bridge.observe(m) for m in body["messages"]]
            reply = rec(dict(body, messages=messages))
            bridge.record(reply)
            return reply
        except Stop as exc:
            errors.append(exc)
            raise
        except subprocess.SubprocessError as exc:
            reason = "timeout" if time.monotonic() >= deadline else "benchmark_error"
            error = Stop(reason)
            errors.append(error)
            raise error from exc

    try:
        reply = _adapter(
            harness=harness,
            prompt=(
                "Complete the following task inside the offline Linux container using eval_bash. "
                "Use it to inspect the filesystem, edit files and test your work. "
                "Do not access the hidden verifier or alter tests. Finish when the requested files are ready.\n\n"
                + (task / "instruction.md").read_text()
            ),
            model=model,
            eval_tools=[SHELL],
            complete=dispatch,
            deadline=deadline,
            cancelled=cancelled,
        )
    except RuntimeError as exc:
        if errors:
            raise errors[0] from None
        if (
            harness == "agistack"
            and not rec.error
            and bridge.last_failure
            and (
                str(exc).startswith("AGI Stack exited with status ")
                or str(exc) in {"turn_max_tokens", "turn_error"}
            )
        ):
            raise TurnStopped(bridge.last_failure) from None
        raise
    if errors:
        raise errors[0]
    if not rec.usage:
        raise Stop("missing_inference")
    if rec.error:
        raise Stop(rec.error)
    if not (reply.get("final_text") or "").strip():
        raise TurnStopped("empty_response")
    calls = reply["tool_calls"]
    if (
        bridge.pending
        or [c["name"] for c in calls] != rec.requested
        or len(bridge.codes) != len(calls)
        or any(
            c["is_error"] is not False and code is not None
            for c, code in zip(calls, bridge.codes, strict=True)
        )
    ):
        raise Stop("invalid_trajectory")


def _tests(task):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w") as packet:
        for path in sorted((task / "tests").rglob("*")):
            if path.is_symlink():
                raise Stop("benchmark_unavailable")
            if path.is_file():
                packet.add(path, str(path.relative_to(task)), recursive=False)
    return data.getvalue()


@contextmanager
def guest(task, image, deadline, cancelled):
    name = "agi-offline-" + uuid.uuid4().hex
    swe = task.parent.name == DATASETS[1]
    directory = "/testbed" if swe else "/app"
    if Path(_docker("info", "--format", "{{.Runtimes.runsc.Path}}")).name != "runsc":
        raise Stop("isolation_unavailable")
    digest = _docker("image", "inspect", "--format", "{{.Id}}", image)
    if not re.fullmatch("sha256:[a-f0-9]{64}", digest):
        raise Stop("benchmark_unavailable")

    def execute(*args, user="0", workdir="/", timeout=50, data=None, allow=False):
        check(deadline, cancelled)
        with tempfile.TemporaryFile() as out:
            process = subprocess.run(
                ["docker", "exec", "-i", "--user", user, "-w", workdir, name, *args],
                input=data or b"",
                check=False,
                stdout=out,
                stderr=subprocess.STDOUT,
                timeout=min(timeout, max(1, deadline - time.monotonic())),
            )
            if not allow and process.returncode:
                raise Stop("benchmark_error")
            size = out.tell()
            out.seek(max(0, size - 65536))
            output = out.read(65536).decode(errors="replace")
            return process.returncode, output

    def run(command):
        # Limit each command at the source, even if candidate code emits
        # unbounded output. Decode only a small window of the guest stream.
        code, output = execute(
            "timeout",
            "-k",
            "3",
            "90",
            "bash",
            "-c",
            'bash -c "$1" 2>&1 | tail -c 65536; exit "${PIPESTATUS[0]}"',
            "eval",
            command,
            user="65534:65534",
            workdir=directory,
            timeout=100,
            allow=True,
        )
        if len(output) > 12000:
            output = output[:6000] + "\n[output truncated]\n" + output[-6000:]
        return code, output

    def verify():
        # No tests in the guest until the last Host turn exits. No bind mounts.
        execute("mkdir", "-p", "/tests", "/logs/verifier")
        execute("tar", "xf", "-", "--no-same-owner", "-C", "/", data=_tests(task))
        code, text = execute(
            "bash", "/tests/test.sh", workdir=directory, timeout=600, allow=True
        )
        _, raw = execute("cat", "/logs/verifier/reward.txt")
        if raw.strip() not in ("0", "1") or (code and raw.strip() == "1"):
            raise Stop("invalid_reward")
        evidence = {"image": digest}
        if swe:
            _, details = execute("cat", "/logs/verifier/details.json")
            evidence["tests"] = json.dumps(json.loads(details), sort_keys=True)[:8192]
        else:
            evidence["failed_tests"] = json.dumps(failed_tests(text))
            evidence["passed_tests"] = str(len(re.findall(r"(?m)^PASSED ", text)))
        return int(raw.strip()), evidence

    try:
        check(deadline, cancelled)
        shared = swe and (task / "environment/repo.tar.gz").is_file()
        workspace = (
            [
                "--tmpfs",
                "/testbed:rw,nodev,nosuid,uid=65534,gid=65534,size=256m,mode=0755",
            ]
            if shared
            else []
        )
        _docker(
            "run",
            "--detach",
            "--rm",
            "--name",
            name,
            "--pull=never",
            "--runtime=runsc",
            "--network=none",
            "--cap-drop=ALL",
            "--cap-add=DAC_OVERRIDE",
            *workspace,
            "--security-opt=no-new-privileges",
            "--pids-limit=128",
            "--cpus=1",
            "--memory=2048m",
            "--memory-swap=2048m",
            "--log-driver=none",
            "--ulimit=nofile=1024:1024",
            "--ulimit=nproc=128:128",
            "--ulimit=fsize=134217728:134217728",
            "--ulimit=core=0:0",
            "--user=0",
            "--entrypoint=/bin/sleep",
            digest,
            "infinity",
            timeout=90,
        )
        if shared:
            execute(
                "tar",
                "xzf",
                "-",
                "--strip-components=1",
                "--no-same-owner",
                "-C",
                directory,
                data=(task / "environment/repo.tar.gz").read_bytes(),
                user="65534:65534",
                timeout=120,
            )
        yield run, verify
    finally:
        subprocess.run(
            ["docker", "rm", "--force", name],
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=45,
        )


def run_offline(
    task, image, model, complete, deadline, cancelled, *, harness="agistack"
):
    if harness not in ("agistack", "pi"):
        raise ValueError("unsupported_harness")
    rec = Recorder(model, complete, allowed={"eval_bash"})
    bridge = None
    evidence = {}
    reward = None
    try:
        with guest(task, image, deadline, cancelled) as (run, verify):
            bridge = Bridge(run)
            _agent(task, model, bridge, deadline, cancelled, rec, harness)
            check(deadline, cancelled)
            reward, evidence = verify()
        status, reason = (
            ("pass", "verified") if reward == 1 else ("fail", "verification_failed")
        )
    except (TurnStopped, TimeoutError) as exc:
        status, reason = "fail", getattr(exc, "reason", "timeout")
    except (
        OSError,
        RuntimeError,
        subprocess.SubprocessError,
        ValueError,
        LookupError,
    ) as exc:
        known = {
            "pi_stopped",
            "pi_protocol_error",
            "pi_unavailable",
            "pi_identity_mismatch",
            "missing_inference",
            "isolation_unavailable",
            "invalid_guest_response",
            "empty_response",
            "invalid_tool_arguments",
            "disallowed_tool",
            "timeout",
            "call_limit",
        }
        reason = rec.error or (
            str(exc)
            if isinstance(exc, Stop) or str(exc) in known
            else "benchmark_error"
        )
        if isinstance(exc, subprocess.TimeoutExpired) and time.monotonic() >= deadline:
            reason = "timeout"
        status = (
            "fail"
            if reason
            in {
                "pi_stopped",
                "empty_response",
                "invalid_tool_arguments",
                "disallowed_tool",
                "disallowed_path",
                "call_limit",
                "timeout",
            }
            else "infra"
        )
    codes = bridge.codes if bridge else []
    outcomes = [{"name": "eval_bash", "is_error": code != 0} for code in codes]
    evidence["exit_codes"] = json.dumps(codes)
    if bridge and bridge.length_stops:
        evidence["limit_truncations"] = str(bridge.length_stops)
        if reason == "recovery_argument_limit":
            evidence["recovery_argument_bytes"] = str(bridge.argument_bytes)
    trajectory = rec.export(outcomes, status, reason)
    if harness == "pi":
        trajectory["agent"].update(name="pi", version=PI_VERSION)
    return {
        "status": status,
        "reason": reason,
        "reward": reward,
        "evidence": evidence,
        "trajectory": trajectory,
        "supervisor_calls": rec.supervisor_calls,
    }
