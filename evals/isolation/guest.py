"""Trusted bootstrap passed on the command line to Python inside runsc only."""

import base64
import json
import os
import stat
import subprocess
import sys
from pathlib import Path

ROOT = Path("/app")
TMP = Path("/tmp")
NODE = "/opt/pi/node_modules/node-linux-x64/bin/node"
PI = "/opt/pi/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js"


def install(directory, files):
    for name, encoded in files.items():
        target = directory / name
        target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        with target.open("xb") as stream:
            stream.write(base64.b64decode(encoded, validate=True))


def snapshot():
    files = {}
    total = 0
    for index, item in enumerate(ROOT.rglob("*")):
        mode = item.lstat().st_mode
        if index >= 256:
            raise ValueError("file_count")
        if stat.S_ISDIR(mode):
            continue
        if not stat.S_ISREG(mode) or item.stat().st_nlink != 1:
            raise ValueError("file_type")
        with item.open("rb") as stream:
            data = stream.read(2 * 1024 * 1024 + 1)
        total += len(data)
        if total > 8 * 1024 * 1024 or len(data) > 2 * 1024 * 1024:
            raise ValueError("file_size")
        files[item.relative_to(ROOT).as_posix()] = base64.b64encode(data).decode()
    return files


def model_call(body):
    print(json.dumps({"request": body}), flush=True)
    result = json.loads(sys.stdin.readline())
    if "error" in result:
        raise RuntimeError(result["error"])
    return result["reply"]


def agistack(spec):
    from agistack.host import TurnStopped, run_host
    from agistack.meter import serve
    from agistack.trajectory import Recorder

    try:
        with serve(Recorder(spec["model"], model_call, False)) as (url, token):
            result = run_host(
                bundle=Path("/opt/bundle"),
                workspace=ROOT,
                model=spec["model"],
                prompt=spec["prompt"],
                timeout_s=spec["timeout"],
                base_url=url,
                token=token,
            )
    except TurnStopped:
        return {"status": "fail", "reason": "turn_stopped"}
    except TimeoutError:
        return {"status": "fail", "reason": "timeout"}
    return {
        "status": "done",
        "reason": "completed",
        "content": result["final_text"],
        "tool_calls": result["tool_calls"],
    }


def pi(spec):
    from agistack.meter import serve

    if (
        subprocess.check_output([NODE, PI, "--version"], text=True, timeout=45).strip()
        != "1.10.0"
    ):
        raise RuntimeError("unexpected_pi")
    settings = TMP / "pi-config"
    settings.mkdir(mode=0o700)
    command = [
        NODE,
        PI,
        "--print",
        "--mode",
        "json",
        "--no-session",
        "--no-extensions",
        "--no-approve",
        "--no-context-files",
        "--no-mcp",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--tools",
        "read,write,edit",
        "--provider",
        "platform",
        "--model",
        spec["model"],
        "--thinking",
        "off",
    ]
    events = TMP / "events"
    with serve(model_call) as (address, token):
        provider = {
            "api": "openai-completions",
            "baseUrl": address,
            "apiKey": "$EVAL_RELAY_TOKEN",
            "models": [
                {
                    "id": spec["model"],
                    "input": ["text"],
                    "reasoning": False,
                    "contextWindow": 128000,
                    "maxTokens": 2048,
                    "compat": {"supportsDeveloperRole": False},
                }
            ],
        }
        (settings / "models.json").write_text(
            json.dumps({"providers": {"platform": provider}})
        )
        env = dict(
            os.environ, PI_CODING_AGENT_DIR=str(settings), EVAL_RELAY_TOKEN=token
        )
        with events.open("xb") as stream:
            done = subprocess.run(
                command,
                check=False,
                input=spec["prompt"].encode(),
                env=env,
                stdout=stream,
                stderr=subprocess.DEVNULL,
                timeout=spec["timeout"],
            )
    calls = []
    final = None
    with events.open("rb") as stream:
        for line in stream:
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if event.get("type") == "tool_execution_end":
                calls.append(
                    {
                        "name": event["toolName"],
                        "step": len(calls) + 1,
                        "is_error": event.get("isError") is not False,
                    }
                )
            if event.get("type") == "message_end":
                msg = event["message"]
                if msg.get("role") == "assistant":
                    final = None
                    if msg.get("stopReason") == "stop":
                        final = "".join(
                            c["text"] for c in msg["content"] if c["type"] == "text"
                        )
    ok = done.returncode == 0 and final is not None
    return {
        "status": "done" if ok else "fail",
        "reason": "completed" if ok else "pi_stopped",
        "tool_calls": calls,
        "content": final or "",
    }


def pi_sdk():
    """Warm SDK, fresh session per request. No mounts, extensions or external credentials."""
    from agistack.meter import serve

    with serve(model_call) as (address, token):
        env = {
            "HOME": str(TMP),
            "PI_CODING_AGENT_DIR": str(TMP / "pi-agent"),
            "EVAL_RELAY_URL": address,
            "EVAL_RELAY_TOKEN": token,
        }
        with subprocess.Popen(
            [NODE, "--input-type=module", "--eval", sys.argv[1]],
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        ) as sdk:
            for line in sys.stdin.buffer:
                sdk.stdin.write(line)
                sdk.stdin.flush()
                reply = json.loads(sdk.stdout.readline(16 * 1024 * 1024))
                print(json.dumps({"result": reply}), flush=True)


def script(spec):
    verify = spec["phase"] == "verify"
    folder = Path("/tests" if verify else "/solution")
    install(folder, spec["scripts"])
    if verify:
        Path("/logs/verifier").mkdir()
    path = folder / ("test.sh" if verify else "solve.sh")
    completed = subprocess.run(
        ["/bin/bash", str(path)],
        check=False,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=spec["timeout"],
    )
    if not verify:
        return {
            "status": "done" if not completed.returncode else "infra",
            "reason": "oracle_exit",
        }
    for extension in ("txt", "json"):
        reward = Path(f"/logs/verifier/reward.{extension}")
        if (
            reward.is_file()
            and not reward.is_symlink()
            and reward.stat().st_size <= 16384
        ):
            raw = reward.read_text()
            value = float(raw) if extension == "txt" else json.loads(raw)["reward"]
            return {"reward": value, "exit": completed.returncode}
    return {"status": "infra", "reason": "missing_reward"}


def main():
    sys.path.insert(0, "/opt")
    os.chdir(ROOT)
    spec = json.loads(sys.stdin.readline())
    install(ROOT, spec["inputs"])
    phase = spec["phase"]
    if phase in ("verify", "oracle"):
        result = script(spec)
    else:
        result = (pi if phase == "pi" else agistack)(spec)
    if len(result.get("content", "").encode()) > 65536:
        return {"status": "fail", "reason": "answer_too_large"}
    if phase != "verify" and result["status"] == "done":
        result["files"] = snapshot()
    return result


if __name__ == "__main__":
    if len(sys.argv) == 2:
        sys.path.insert(0, "/opt")
        pi_sdk()
        sys.exit(0)
    try:
        response = main()
    except subprocess.TimeoutExpired:
        response = {"status": "fail", "reason": "timeout"}
    except (ValueError, OSError, RuntimeError, TypeError, LookupError):
        response = {"status": "infra", "reason": "guest_error"}
    print(json.dumps({"result": response}), flush=True)
