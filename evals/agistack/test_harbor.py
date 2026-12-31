"""Check the offline transport and Harbor adapter without calling a model."""

import asyncio
import json
import os
import shutil
import tempfile
import unittest
from importlib.util import find_spec
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from .relay import relay

if find_spec("harbor"):
    from harbor.models.agent.context import AgentContext

    from . import harbor_agent as adapter


class RelayTest(unittest.TestCase):
    def test_timeout_is_identifiable(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch("time.monotonic", side_effect=[0, 181]),
            self.assertRaisesRegex(RuntimeError, "^relay_timeout$"),
        ):
            relay(Path(tmp), {"model": "mock"})


class LocalFiles:
    """Exercise the same file protocol as Docker with a temporary directory."""

    async def exec(self, command, cwd):
        process = await asyncio.create_subprocess_exec(
            "/bin/sh",
            "-c",
            command,
            cwd=cwd,
            stdout=asyncio.subprocess.PIPE,
        )
        stdout, _ = await process.communicate()
        return SimpleNamespace(stdout=stdout.decode(), return_code=process.returncode)

    async def download_file(self, source, destination):
        shutil.copyfile(source, destination)

    upload_file = download_file


@unittest.skipUnless(find_spec("harbor"), "install Harbor for the adapter tests")
class HarborTest(unittest.IsolatedAsyncioTestCase):
    def test_paid_meter_requires_opt_in(self):
        with patch.dict(os.environ, {"DEEPSEEK_API_KEY": "sentinel"}, clear=True):
            with self.assertRaisesRegex(ValueError, "AGISTACK_EVAL_MODE"):
                adapter._meter("deepseek-flash")
            os.environ["AGISTACK_EVAL_MODE"] = "deepseek"
            with adapter._meter("deepseek-flash") as meter:
                self.assertIsInstance(meter, adapter.Meter)
            os.environ["AGISTACK_EVAL_LOCAL_URL"] = "http://127.0.0.1:8111/v1"
            with self.assertRaises(ValueError):
                adapter._meter("deepseek-flash")
            del os.environ["AGISTACK_EVAL_MODE"]
            with adapter._meter("deepseek-flash") as meter:
                self.assertIsInstance(meter, adapter.LocalMeter)
                self.assertFalse(meter.price_id)

    async def test_round_trip_and_error_redaction(self):
        with tempfile.TemporaryDirectory() as tmp:
            remote = Path(tmp) / "container"
            remote.mkdir()
            meter = Mock()
            meter.complete.side_effect = [
                {"model": "mock"},
                RuntimeError("provider_http_402"),
                RuntimeError("call_limit"),
                RuntimeError("private upstream text"),
            ]
            for code in (None, "provider_http_402", "call_limit", "provider_unavailable"):
                worker = asyncio.create_task(asyncio.to_thread(relay, remote, {"model": "mock"}))
                await adapter._respond(LocalFiles(), str(remote), Path(tmp), meter)
                if code:
                    with self.assertRaisesRegex(RuntimeError, f"^{code}$"):
                        await worker
                else:
                    self.assertEqual(await worker, {"model": "mock"})
                self.assertFalse(list(remote.iterdir()))
            self.assertEqual(meter.complete.call_count, 4)

    async def test_setup_uploads_only_required_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            bundle = Path(tmp)
            for name in (*adapter.BUNDLE_FILES, ".env"):
                (bundle / name).touch()
            env = AsyncMock()
            env.exec.return_value = SimpleNamespace(stdout="mock", return_code=0)
            agent = adapter.AGIStackAgent(logs_dir=bundle)
            with patch.dict(os.environ, {"AGISTACK_EVAL_BUNDLE": tmp}):
                await agent.setup(env)
            names = {call.args[0].name for call in env.upload_file.await_args_list}
            self.assertEqual(names, set(adapter.BUNDLE_FILES + adapter.TRIAL_FILES))
            self.assertNotIn(".env", names)
            unsafe = adapter.AGIStackAgent(
                logs_dir=bundle, extra_env={"DEEPSEEK_API_KEY": "sentinel"}
            )
            with self.assertRaises(ValueError):
                await unsafe.setup(env)

    async def test_only_completed_turn_unlocks_grading(self):
        async def idle(*_):
            await asyncio.sleep(0)

        async def download(_source, destination):
            destination.write_text(json.dumps({"status": status}))

        with tempfile.TemporaryDirectory() as tmp:
            agent = adapter.AGIStackAgent(logs_dir=Path(tmp), model_name="deepseek-flash")
            agent._workspace, agent._root = "/app", "/tmp/mock"
            for status, paid in (("done", False), ("fail", True)):
                settings = (
                    {"AGISTACK_EVAL_MODE": "deepseek", "DEEPSEEK_API_KEY": "sentinel"}
                    if paid
                    else {
                        "AGISTACK_EVAL_LOCAL_URL": "http://127.0.0.1:8111/v1",
                    }
                )
                env = AsyncMock()
                env.exec.return_value = SimpleNamespace(stdout="", return_code=0)
                env.download_file.side_effect = download
                with (
                    patch.dict(os.environ, settings, clear=True),
                    patch.object(adapter, "_respond", idle),
                ):
                    await agent.run("a prompt with $shell syntax", env, AgentContext())
                commands = str(env.exec.await_args_list)
                self.assertEqual("--priced" in commands, paid)
                self.assertEqual("echo done" in commands, status == "done")
                self.assertNotIn("sentinel", commands)
                self.assertNotIn("$shell", commands)


if __name__ == "__main__":
    unittest.main()
