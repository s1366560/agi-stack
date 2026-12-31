"""Run an operator-owned local snapshot using the real Harbor CLI in a clean process."""

import json
import os
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import uuid
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace

from agistack.trajectory import Recorder

from . import _failure
from .runtime import PI_VERSION, Stop, _docker, _exchange, _image, check


def harbor_cli():
    return os.environ.get("AGISTACK_EVAL_HARBOR_BIN") or shutil.which("harbor")


def _archive(image, path):
    """Only read the immutable, operator-built runtime image. Never execute it here."""
    container = "agi-stage-" + uuid.uuid4().hex
    try:
        _docker(
            "create",
            "--name",
            container,
            "--network=none",
            "--runtime=runsc",
            "--pull=never",
            image,
            timeout=45,
        )
        with path.open("xb") as output:
            subprocess.run(
                ["docker", "cp", f"{container}:/opt/.", "-"],
                stdout=output,
                stderr=subprocess.DEVNULL,
                timeout=90,
                check=True,
            )
    finally:
        _docker("rm", "--force", container)


def _stage(task, folder, label):
    # Admin-curated snapshots use a single service. Exclude custom compose files
    # instead of merging unreviewed volumes, privileged mode or network directives.
    if (
        any(p.is_symlink() for p in task.rglob("*"))
        or (task / "environment/docker-compose.yaml").exists()
    ):
        raise Stop("benchmark_unavailable")
    snapshot = folder / task.name
    shutil.copytree(task, snapshot)
    (snapshot / "environment/docker-compose.yaml").write_text(
        "services:\n  main:\n    runtime: runsc\n    network_mode: none\n"
        "    security_opt: [no-new-privileges:true]\n    pids_limit: 256\n"
        f"    labels: [{label}]\n"
    )
    return snapshot


def _cleanup(label):
    """An interrupted Harbor CLI may leave its compose service behind."""
    ids = _docker("ps", "-aq", "--no-trunc", "--filter", f"label={label}").split()
    if ids and all(re.fullmatch(r"[0-9a-f]{64}", item) for item in ids):
        _docker("rm", "--force", *ids)


@contextmanager
def _job(command, env, child, cwd, label):
    process = subprocess.Popen(
        command,
        cwd=cwd,
        env=env,
        pass_fds=(child.fileno(),),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    child.close()
    try:
        yield process
    finally:
        interrupted = process.poll() is None
        if interrupted:
            process.terminate()
            try:
                process.wait(timeout=20)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
        if interrupted or process.returncode:
            _cleanup(label)


def _run(task, harness, model, recorder, deadline, cancelled, work):
    cli = harbor_cli()
    if not cli:
        raise Stop("benchmark_unavailable")
    env = {
        "HOME": str(work),
        "PATH": os.environ["PATH"],
        "PYTHONPATH": str(Path(__file__).parents[1]),
        "PYTHONDONTWRITEBYTECODE": "1",
        "LITELLM_LOCAL_MODEL_COST_MAP": "True",
        "LANG": "C.UTF-8",
        "AGI_BENCHMARK_HARNESS": harness,
        "AGI_BENCHMARK_ARCHIVE": str(work / "image.tar"),
    }
    version = subprocess.check_output(
        [cli, "--version"],
        cwd=work,
        env=env,
        stderr=subprocess.DEVNULL,
        text=True,
        timeout=20,
    )
    if "0.32.0" not in version.split():
        raise Stop("benchmark_unavailable")
    check(deadline, cancelled)
    label = "io.agistack.eval-job=" + uuid.uuid4().hex
    snapshot = _stage(task, work, label)
    _archive(_image(harness), work / "image.tar")
    check(deadline, cancelled)
    command = [
        cli,
        "run",
        "-p",
        str(snapshot),
        "-e",
        "isolation.industry_environment:GVisorEnvironment",
        "-a",
        "isolation.industry_agent:BenchmarkAgent",
        "-m",
        model,
        "--no-stream",
        "-k",
        "1",
        "-r",
        "0",
        "-n",
        "1",
        "-o",
        str(work / "jobs"),
    ]
    with _pair() as (parent, child):
        env["AGI_BRIDGE_FD"] = str(child.fileno())
        channel = SimpleNamespace(stdin=parent, stdout=parent)
        with _job(command, env, child, work, label) as process:
            turn = _exchange(
                channel,
                {"timeout": max(1, int(deadline - time.monotonic()))},
                recorder,
                deadline,
                cancelled,
            )
            while process.poll() is None:
                check(deadline, cancelled)
                time.sleep(0.2)
    records = list(work.glob("jobs/*/*/result.json"))
    if process.returncode or len(records) != 1 or not recorder.usage:
        raise Stop("benchmark_error")
    trial = json.loads(records[0].read_text())
    if trial.get("exception_info") or trial.get("reward_valid") is not True:
        raise Stop("benchmark_error")
    reward = trial["verifier_result"]["rewards"]["reward"]
    if type(reward) not in (int, float) or not 0 <= reward <= 1:
        raise Stop("invalid_reward")
    if turn.get("status") not in ("done", "fail"):
        raise Stop("benchmark_error")
    if [c["name"] for c in turn["tool_calls"]] != recorder.requested:
        raise Stop("invalid_trajectory")
    outcomes = [
        {"name": item["name"], "is_error": item["is_error"] is not False}
        for item in turn["tool_calls"]
    ]
    passed = reward == 1 and turn["status"] == "done"
    status, reason = ("pass", "verified") if passed else ("fail", "verification_failed")
    trajectory = recorder.export(outcomes, status, reason)
    if harness == "pi":
        trajectory["agent"].update(name="pi", version=PI_VERSION)
    return {
        "status": status,
        "reason": reason,
        "trajectory": trajectory,
        "reward": reward if turn["status"] == "done" else 0,
        "supervisor_calls": recorder.supervisor_calls,
    }


@contextmanager
def _pair():
    parent, child = socket.socketpair()
    with parent, child:
        yield parent, child


def run_benchmark(task, harness, model, complete, deadline, cancelled):
    if harness not in ("agistack", "pi"):
        raise ValueError("unsupported_harness")
    from .offline import offline_image, run_offline

    image = offline_image(task)
    if image:
        return run_offline(
            task, image, model, complete, deadline, cancelled, harness=harness
        )
    recorder = Recorder(model, complete, False)
    try:
        with tempfile.TemporaryDirectory(prefix="platform-bench-") as staging:
            return _run(
                task, harness, model, recorder, deadline, cancelled, Path(staging)
            )
    except (
        OSError,
        ValueError,
        KeyError,
        RuntimeError,
        TypeError,
        subprocess.SubprocessError,
    ) as exc:
        return _failure(
            recorder.error or (str(exc) if isinstance(exc, Stop) else "benchmark_error")
        )
