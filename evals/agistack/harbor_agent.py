"""Harbor adapter for the bundled Linux AGI Stack Host in offline task containers."""

import asyncio
import json
import os
import re
import shlex
import tempfile
from pathlib import Path
from uuid import uuid4

from harbor.agents.base import BaseAgent
from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.options import AgentOptions
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

from .meter import LocalMeter, Meter

PACKAGE = Path(__file__).resolve().parent
BUNDLE_FILES = (
    "agistack-host",
    "trusted_publishers.json",
    "agistack.llm-router.agipkg",
    "agistack.agent-runtime.agipkg",
    "agistack.tools-workspace.agipkg",
)
TRIAL_FILES = ("__init__.py", "host.py", "meter.py", "relay.py", "trajectory.py", "trial.py")
STATUS = "/run/agistack-eval-status"


def _meter(model: str):
    """Select the endpoint on the Harbor host. The task controls neither URL nor key."""
    mode = os.environ.get("AGISTACK_EVAL_MODE", "")
    local = os.environ.get("AGISTACK_EVAL_LOCAL_URL")
    if local and mode in ("", "local"):
        return LocalMeter(model, local, max_calls=10)
    if mode != "deepseek" or local:
        raise ValueError(
            "Set AGISTACK_EVAL_LOCAL_URL for local runs, or explicitly select "
            "AGISTACK_EVAL_MODE=deepseek without a local URL for paid requests"
        )
    key = os.environ.get("DEEPSEEK_API_KEY")
    if not key:
        raise ValueError("Set DEEPSEEK_API_KEY on the Harbor host")
    return Meter(model, key, max_calls=10)


async def _checked(environment, command, **kwargs):
    result = await environment.exec(command=command, **kwargs)
    if result.return_code:
        raise RuntimeError(f"AGI Stack sandbox command failed (exit {result.return_code})")
    return (result.stdout or "").strip()


async def _respond(environment, directory: str, temp: Path, meter):
    # Never interpolate paths supplied by the task into host filenames or commands.
    # Atomically publish both directions so a large body cannot be read halfway.
    request = await _checked(
        environment,
        """
        for i in 1 2 3 4 5; do
            for f in *.request; do
                if [ -f "$f" ]; then
                    [ ! -L "$f" ] && [ "$(stat -c %s "$f")" -le 16777216 ] || exit 1
                    printf %s "$f"
                    exit 0
                fi
            done
            sleep 0.1
        done
    """,
        cwd=directory,
    )
    if not request:
        return
    if not re.fullmatch(r"[a-f0-9]{32}\.request", request):
        raise RuntimeError("Invalid request name from AGI Stack sandbox")
    identifier = request.split(".")[0]
    await environment.download_file(f"{directory}/{request}", temp / "request")
    body = json.loads((temp / "request").read_bytes())
    if not isinstance(body, dict):
        raise TypeError("Invalid metering request")
    try:
        reply = {"completion": await asyncio.to_thread(meter.complete, body)}
    except RuntimeError as exc:
        # Preserve outcome categories without forwarding any free-form upstream text.
        code = str(exc)
        if not re.fullmatch(
            r"provider_(?:http_[0-9]{3}|bad_reply|model_mismatch|unavailable)"
            r"|model_mismatch|call_limit|request_too_large",
            code,
        ):
            code = "provider_unavailable"
        reply = {"error": code}
    response = temp / "response"
    response.write_text(json.dumps(reply), encoding="utf-8")
    response.chmod(0o644)
    await environment.upload_file(response, f"{directory}/reply.tmp")
    await _checked(
        environment, f"rm {request} && mv reply.tmp {identifier}.response", cwd=directory
    )


class AGIStackAgent(BaseAgent):
    capabilities = AgentCapabilities(atif=True)
    options_model = AgentOptions
    _version = None

    @staticmethod
    def name() -> str:
        return "agistack"

    def version(self) -> str | None:
        return self._version

    async def setup(self, environment: BaseEnvironment) -> None:
        if self.extra_env:
            raise ValueError("Use host settings only. Agent environment overrides are unsupported")
        bundle = Path(
            os.environ.get("AGISTACK_EVAL_BUNDLE", PACKAGE.parents[1] / "target/agistack-eval")
        )
        uploads = [(bundle / f, f"bundle/{f}") for f in BUNDLE_FILES]
        uploads.extend((PACKAGE / f, f"agistack/{f}") for f in TRIAL_FILES)
        for file, _ in uploads:
            if file.is_symlink() or not file.is_file():
                raise ValueError(f"Expected a regular AGI Stack runtime file: {file.name}")
        self._root = f"/tmp/agistack-eval-{uuid4().hex}"
        self._workspace = await _checked(environment, "pwd -P")
        # The bundled verifiers require a completed turn even when a timed-out
        # or over-budget run happened to leave a correct file behind.
        await _checked(environment, f"echo started > {STATUS}", user="root")
        await _checked(
            environment,
            f"mkdir -m 700 {self._root} && cd {self._root} && mkdir bundle agistack relay",
        )
        for file, name in uploads:
            await environment.upload_file(file, f"{self._root}/{name}")
        version = await _checked(
            environment,
            "chmod 644 bundle/* agistack/*.py && "
            "chmod 755 bundle/agistack-host && bundle/agistack-host --version",
            cwd=self._root,
            user="root",
        )
        self._version = version.removeprefix("agistack-host ").split(" ", 1)[0]

    async def run(
        self, instruction: str, environment: BaseEnvironment, context: AgentContext
    ) -> None:
        model = self.model_name or "deepseek-flash"
        relay_dir = f"{self._root}/relay"
        arguments = [
            "python3",
            "-m",
            "agistack.trial",
            "--workspace",
            self._workspace,
            "--bundle",
            f"{self._root}/bundle",
            "--prompt-file",
            f"{self._root}/prompt",
            "--output",
            str(self.environment_logs_dir),
            "--model",
            model,
            "--relay-dir",
            relay_dir,
        ]
        with tempfile.TemporaryDirectory() as staging, _meter(model) as meter:
            if isinstance(meter, Meter):
                arguments.append("--priced")
            temp = Path(staging)
            prompt = temp / "prompt"
            prompt.write_text(instruction, encoding="utf-8")
            prompt.chmod(0o644)
            await environment.upload_file(prompt, f"{self._root}/prompt")
            runner = asyncio.create_task(
                environment.exec(command=shlex.join(arguments), cwd=self._root)
            )
            try:
                while not runner.done():
                    await _respond(environment, relay_dir, temp, meter)
                if runner.result().return_code:
                    raise RuntimeError("AGI Stack trial failed. See agent/result.json")
                await environment.download_file(
                    str(self.environment_logs_dir / "result.json"), temp / "trial"
                )
                status = json.loads((temp / "trial").read_bytes())["status"]
                if status == "done":
                    await _checked(environment, f"echo done > {STATUS}", user="root")
                elif status != "fail":
                    raise RuntimeError("Invalid AGI Stack trial status")
            finally:
                runner.cancel()
                await asyncio.gather(runner, return_exceptions=True)
                stats = meter.stats()
                context.n_input_tokens = stats["input_tokens"]
                context.n_cache_tokens = stats["cached_tokens"]
                context.n_output_tokens = stats["output_tokens"]
                context.cost_usd = stats["cost_usd"]
                context.metadata = stats
