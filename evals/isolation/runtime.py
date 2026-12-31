"""Hosts an isolated process. Only the bounded JSON channel crosses the boundary."""

import json
import os
import queue
import re
import select
import subprocess
import threading
import time
import uuid
from pathlib import Path

BASE = "python@sha256:df5f432ededef71dda688441d1e57f631b2427541ac6cce5cf65da41745d3f76"
PI_VERSION = "1.10.0"
IMAGES = {
    "": BASE,
    "agistack": "agistack-eval-host:0.2.0",
    "pi": f"agistack-eval-pi:{PI_VERSION}",
}
MAX_FRAME = 16 * 1024 * 1024
GUEST = Path(__file__).with_name("guest.py").read_text()


class Stop(RuntimeError):
    pass


def _docker(*args, timeout=10):
    return subprocess.check_output(
        ["docker", *args],
        timeout=timeout,
        text=True,
        stderr=subprocess.DEVNULL,
    ).strip()


def _image(harness):
    if harness not in IMAGES:
        raise Stop("unknown_harness")
    runtime = _docker("info", "--format", "{{.Runtimes.runsc.Path}}")
    if Path(runtime).name != "runsc":
        raise Stop("isolation_unavailable")
    image = _docker("image", "inspect", "--format", "{{.Id}}", IMAGES[harness])
    if not re.fullmatch(r"sha256:[a-f0-9]{64}", image):
        raise Stop("image_unavailable")
    return image


def available(harness=""):
    try:
        _image(harness)
        if harness:
            _image("")
        return True
    except (OSError, Stop, subprocess.SubprocessError):
        return False


def _command(name, phase, image):
    verifier = phase == "verify"
    uid = "0" if verifier else "65534"
    options = [
        "docker",
        "run",
        "--name",
        name,
        "--interactive",
        "--rm",
        "--runtime=runsc",
        "--pull=never",
        "--network=none",
        "--read-only",
        "--user",
        f"{uid}:{uid}",
        "--cpus=1",
        "--memory=1536m",
        "--memory-swap=1536m",
        "--pids-limit=128",
        "--security-opt=no-new-privileges",
        "--cap-drop=ALL",
        "--log-driver=none",
        "--env=HOME=/tmp",
        "--workdir=/app",
        "--ulimit=nofile=1024:1024",
        "--ulimit=nproc=128:128",
        "--ulimit=fsize=67108864:67108864",
        "--ulimit=core=0:0",
        "--hostname=trial",
    ]
    if verifier:
        # Built-in duration-fix uses a second, unprivileged child to invoke candidate code.
        options += ["--cap-add=SETUID", "--cap-add=SETGID"]
    mounts = {
        "/app": 32,
        "/tmp": 512,
        "/logs": 16,
        "/tests" if verifier else "/solution": 16,
    }
    for folder, size in mounts.items():
        flags = "exec" if folder == "/tmp" and phase == "agistack" else "noexec"
        options += [
            "--tmpfs",
            f"{folder}:rw,nodev,nosuid,{flags},mode=0700,uid={uid},gid={uid},size={size}m",
        ]
    command = [*options, "--entrypoint=/usr/local/bin/python3", image, "-IB", "-c", GUEST]
    if phase == "pi-agent":
        # Only fixed platform code goes into argv. Trial inputs use the bounded pipe.
        command.append((Path(__file__).parent / "pi/agent.mjs").read_text())
    return command


def check(deadline, cancelled):
    if cancelled():
        raise Stop("cancelled")
    if time.monotonic() >= deadline:
        raise Stop("timeout")


def _reply(complete, request, deadline, cancelled):
    """Stop sandbox work promptly even if an already-metered call is still settling."""
    replies = queue.Queue(maxsize=1)

    def call():
        try:
            replies.put((complete(request), None))
        except (
            RuntimeError,
            OSError,
            ValueError,
            TypeError,
            LookupError,
            AssertionError,
        ) as error:
            replies.put((None, error))

    threading.Thread(target=call, daemon=True).start()
    while True:
        check(deadline, cancelled)
        try:
            result, error = replies.get(timeout=0.2)
        except queue.Empty:
            continue
        if error:
            raise error
        return result


def _exchange(process, spec, complete, deadline, cancelled):
    out = process.stdout.fileno()
    into = process.stdin.fileno()
    os.set_blocking(into, False)
    reading = bytearray()
    message = spec
    calls = 0
    while True:
        pending = memoryview(json.dumps(message, allow_nan=False).encode() + b"\n")
        while pending:
            check(deadline, cancelled)
            if select.select([], [into], [], 0.2)[1]:
                pending = pending[os.write(into, pending) :]
        while b"\n" not in reading:
            check(deadline, cancelled)
            if select.select([out], [], [], 0.2)[0]:
                chunk = os.read(out, 65536)
                if not chunk or len(reading) + len(chunk) > MAX_FRAME:
                    raise Stop("invalid_guest_response")
                reading.extend(chunk)
        line, _, reading = reading.partition(b"\n")
        frame = json.loads(line)
        if not isinstance(frame, dict) or len(frame) != 1 or reading:
            raise Stop("invalid_guest_response")
        if isinstance(frame.get("result"), dict):
            return frame["result"]
        if complete is None or not isinstance(frame.get("request"), dict):
            raise Stop("invalid_guest_request")
        check(deadline, cancelled)
        calls += 1
        if calls > 100:
            raise Stop("call_limit")
        message = {"reply": _reply(complete, frame["request"], deadline, cancelled)}


def invoke(spec, deadline, cancelled, complete=None):
    """No task-controlled environment, flags, commands, paths or mounts on the host."""
    name = "agi-eval-" + uuid.uuid4().hex
    phase = spec["phase"]
    check(deadline, cancelled)
    try:
        image = _image(phase if phase in ("agistack", "pi") else "")
        process = subprocess.Popen(
            _command(name, phase, image),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        with process:
            try:
                result = _exchange(process, spec, complete, deadline, cancelled)
                if process.wait(timeout=8):
                    raise Stop("guest_exit")
                return result
            finally:
                if process.poll() is None:
                    try:
                        _docker("rm", "--force", name)
                    finally:
                        process.kill()
    except (OSError, subprocess.SubprocessError) as exc:
        raise Stop("isolation_unavailable") from exc
    except (TypeError, ValueError, RecursionError) as exc:
        raise Stop("invalid_guest_response") from exc
