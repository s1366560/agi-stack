"""Harbor adapter for operator-approved benchmark snapshots (never tenant uploads)."""

import asyncio
import json
import os
import shlex
import socket
import tempfile
from pathlib import Path
from uuid import uuid4

from agistack.harbor_agent import _checked, _respond
from harbor.agents.base import BaseAgent
from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.options import AgentOptions

BOOTSTRAP = """
import json, os, sys
from pathlib import Path
install = Path(sys.argv[1])
sys.path.insert(0, str(install))
from agistack.relay import relay
import guest

guest.NODE = str(install / "pi/node_modules/node-linux-x64/bin/node")
guest.PI = str(install / "pi/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js")
guest.model_call = lambda body: relay(install / "relay", body)
spec = json.loads((install / "spec").read_bytes())
if spec["harness"] == "agistack":
    from agistack.trial import execute
    result = execute(
        bundle=install / "bundle", workspace=Path.cwd(), output=install / "logs",
        model=spec["model"], complete=guest.model_call, prompt=spec["prompt"], timeout_s=spec["timeout"]
    )
else:
    os.environ["HOME"] = str(install)
    guest.TMP = install
    result = guest.pi(spec)
(install / "result").write_text(json.dumps({
    key: result[key] for key in ("status", "reason", "tool_calls")
}))
"""


class Channel:
    """Only the child worker has this private inherited socket, never the task."""

    def __init__(self):
        self.socket = socket.socket(fileno=int(os.environ.pop("AGI_BRIDGE_FD")))
        self.stream = self.socket.makefile("rb")
        self.harness = os.environ["AGI_BENCHMARK_HARNESS"]
        self.timeout = json.loads(self.stream.readline())["timeout"]

    def send(self, **body):
        self.socket.sendall(json.dumps(body).encode() + b"\n")

    def complete(self, body):
        self.send(request=body)
        return json.loads(self.stream.readline())["reply"]


class BenchmarkAgent(BaseAgent):
    options_model = AgentOptions
    capabilities = AgentCapabilities()

    @staticmethod
    def name():
        return "platform-agent"

    def version(self):
        return "1.10.0" if os.environ["AGI_BENCHMARK_HARNESS"] == "pi" else "0.2.0"

    async def setup(self, environment):
        self.channel = Channel()
        self.root = f"/opt/platform-{uuid4().hex}"
        self.workspace = await _checked(environment, "pwd -P")
        await _checked(environment, f"mkdir -m700 {self.root}")
        await environment.upload_file(
            Path(os.environ["AGI_BENCHMARK_ARCHIVE"]), f"{self.root}/image"
        )
        await _checked(
            environment,
            "tar xf image && mkdir relay && python3 -V",
            cwd=self.root,
        )
        await environment.upload_file(
            Path(__file__).with_name("guest.py"), f"{self.root}/guest.py"
        )
        await environment.upload_file(
            Path(__file__).parents[1] / "agistack/relay.py",
            f"{self.root}/agistack/relay.py",
        )

    async def run(self, instruction, environment, context):
        with tempfile.TemporaryDirectory() as staging:
            temp = Path(staging)
            spec = {
                "prompt": instruction,
                "harness": self.channel.harness,
                "model": self.model_name,
                "timeout": self.channel.timeout,
            }
            (temp / "spec").write_text(json.dumps(spec))
            await environment.upload_file(temp / "spec", f"{self.root}/spec")
            runner = asyncio.create_task(
                environment.exec(
                    command=shlex.join(["python3", "-IB", "-c", BOOTSTRAP, self.root]),
                    cwd=self.workspace,
                )
            )
            try:
                while not runner.done():
                    await _respond(
                        environment, self.root + "/relay", temp, self.channel
                    )
                if runner.result().return_code:
                    raise RuntimeError("benchmark turn failed")
                await environment.download_file(f"{self.root}/result", temp / "turn")
                self.channel.send(result=json.loads((temp / "turn").read_bytes()))
            finally:
                runner.cancel()
                await asyncio.gather(runner, return_exceptions=True)
                self.channel.stream.close()
                self.channel.socket.close()
