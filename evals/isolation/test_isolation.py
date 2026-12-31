"""All external model replies are synthetic. Real sandbox integration is opt-in."""

import io
import json
import os
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

from agistack.__main__ import Script, check
from agistack.suite import cases, prepare

import isolation
from isolation import benchmark, runtime
from isolation.archive import check_files


def archive(name="orders-report", changes=None):
    files = {
        str(p.relative_to(isolation.CURATED / name)): p.read_bytes()
        for p in (isolation.CURATED / name).rglob("*")
        if p.is_file()
    }
    files.update(changes or {})
    data = io.BytesIO()
    with zipfile.ZipFile(data, "w") as z:
        for path, content in files.items():
            z.writestr(path, content)
    return data.getvalue()


class SafetyTests(unittest.TestCase):
    def test_validate_never_runs_an_upload(self):
        with patch.object(runtime.subprocess, "Popen") as process:
            self.assertEqual(isolation.validate_upload(archive())["files"], 8)
            process.assert_not_called()

    def test_bad_config_and_paths(self):
        for path, body in [
            ("../bad", b""),
            ("/absolute", b""),
            ("tests/s", b"x" * 2097153),
            ("task.toml", 'artifacts=["/etc"]'),
            ("task.toml", '[verifier]\nenvironment_mode="shared"'),
            ("task.toml", '[agent]\nnetwork_mode="public"'),
            ("task.toml", '[solution.env]\nTOKEN="must-not-inject"'),
            ("task.toml", '[environment]\nmcp_servers=[{name="server"}]'),
            ("task.toml", 'version="99.0"'),
            (
                "environment/Dockerfile",
                "FROM python:3.12-slim-trixie\nWORKDIR /app\nRUN echo fail",
            ),
            (
                "environment/docker-compose.yaml",
                "services:\n  main:\n    privileged: true",
            ),
        ]:
            with self.subTest(path=path), self.assertRaises(ValueError):
                isolation.validate_upload(archive(changes={path: body}))
        link = zipfile.ZipInfo("tests/link")
        link.external_attr = 0o120777 << 16
        with self.assertRaises(ValueError):
            isolation.validate_upload(archive(changes={link: "answer"}))
        for data in (b"PK", b"", b"not an archive"):
            with self.assertRaises(ValueError):
                isolation.validate_upload(data)
        for files in ({"../file": ""}, {"ok": "!!!!"}, {"a": "", "a/b": ""}):
            with self.assertRaises(ValueError):
                check_files(files)

    def test_template_metadata_and_empty_options(self):
        task = archive(
            changes={
                "task.toml": (
                    'schema_version = "1.4"\nartifacts = []\n[task]\nname = "org/summary"\n'
                    "[environment]\ngpus = 0\nmcp_servers = []\n[solution.env]\n[verifier.env]"
                )
            }
        )
        self.assertEqual(isolation.parse(task).artifacts, ["/app"])

    def test_absent_or_unknown_runtime_is_not_a_fallback(self):
        with (
            patch.object(runtime, "_docker", return_value="/bin/runc"),
            patch.object(runtime.subprocess, "Popen") as start,
        ):
            self.assertFalse(isolation.available("agistack"))
            result = isolation.dry_run(archive())
            self.assertEqual(result["reason"], "isolation_unavailable")
            start.assert_not_called()
        command = runtime._command("name", "pi", "image")
        self.assertIn("--runtime=runsc", command)
        self.assertIn("--network=none", command)
        self.assertIn("--read-only", command)
        self.assertNotIn("--privileged", command)
        self.assertNotIn("--volume", command)

    def test_repeated_copy_cannot_expand_past_workspace_limits(self):
        prefix = "FROM python:3.12-slim-trixie\nWORKDIR /app\n"
        for count, size in [(257, 1), (5, 2 << 20)]:
            copies = "".join(f"COPY input file{i}\n" for i in range(count))
            task = archive(
                changes={
                    "environment/input": b"x" * size,
                    "environment/Dockerfile": prefix + copies,
                }
            )
            with self.assertRaisesRegex(ValueError, "workspace_size_limit"):
                isolation.validate_upload(task)

    def test_published_controls_need_both_outcomes(self):
        for oracle, nop, expected in [(1, 1, "fail"), (0, 0, "fail"), (1, 0, "pass")]:
            events = [
                {"status": "done", "files": {}},
                {"reward": oracle, "exit": 0},
                {"reward": nop, "exit": 0},
            ]
            with patch("isolation.invoke", side_effect=events) as run:
                self.assertEqual(isolation.dry_run(archive())["status"], expected)
                self.assertEqual(
                    [call.args[0]["phase"] for call in run.call_args_list],
                    ["oracle", "verify", "verify"],
                )
                self.assertNotIn("solution", run.call_args_list[-1].args[0])

    def test_rewards_reject_invalid_or_ambiguous_output(self):
        for reward, code in [(True, 0), (float("nan"), 0), (2, 0), (1, 1), (None, 1)]:
            stages = [{"status": "done", "files": {}}, {"reward": reward, "exit": code}]
            with patch("isolation.invoke", side_effect=stages):
                result = isolation.dry_run(archive())
                self.assertEqual(result["status"], "infra")

    def test_missing_reward_is_not_an_unsolved_task(self):
        stages = [
            {"status": "done", "files": {}},
            {"status": "infra", "reason": "missing_reward"},
        ]
        with patch("isolation.invoke", side_effect=stages):
            result = isolation.dry_run(archive())
            self.assertEqual(result["reason"], "missing_reward")
            self.assertIsNone(result["oracle"])

    def test_scoped_artifacts(self):
        custom = archive(changes={"task.toml": 'artifacts = ["/app/shipped.json"]'})
        stages = [
            {"status": "done", "files": {"shipped.json": "", "extra": ""}},
            {"reward": 1, "exit": 0},
            {"reward": 0, "exit": 0},
        ]
        with patch("isolation.invoke", side_effect=stages) as run:
            self.assertEqual(isolation.dry_run(custom)["status"], "pass")
        self.assertEqual(run.call_args_list[1].args[0]["inputs"], {"shipped.json": ""})
        self.assertEqual(run.call_args_list[2].args[0]["inputs"], {})

    def test_cancel_and_host_path_denial(self):
        result = isolation.dry_run(archive(), cancelled=lambda: True)
        self.assertEqual(result["reason"], "cancelled")
        with self.assertRaises(ValueError):
            isolation.run_task(
                task=Path("/tmp/other"), harness="pi", model="fake", complete=None
            )
        with patch.dict(os.environ, {"AGISTACK_EVAL_DATASETS": "/tmp"}):
            self.assertEqual(isolation.dataset_tasks("../other"), {})

    def test_benchmark_interruption_only_removes_job_containers(self):
        label = "io.agistack.eval-job=" + "a" * 32
        with patch.object(benchmark, "_docker", return_value="f" * 64) as docker:
            benchmark._cleanup(label)
            self.assertIn("label=" + label, docker.call_args_list[0].args)
            docker.assert_called_with("rm", "--force", "f" * 64)
        with patch.object(benchmark, "_docker", return_value="other") as docker:
            benchmark._cleanup(label)
            self.assertEqual(docker.call_count, 1)


@unittest.skipUnless(
    os.environ.get("AGISTACK_TEST_HARBOR") == "1", "needs Harbor and the offline sample"
)
class IndustryIntegration(unittest.TestCase):
    def test_terminal_noop(self):
        task = isolation.dataset_tasks("terminal-bench@2.1")["cancel-async-tasks"]

        def noop(body):
            return {
                "model": body["model"],
                "choices": [
                    {
                        "finish_reason": "stop",
                        "message": {"role": "assistant", "content": "ok"},
                    }
                ],
            }

        result = isolation.run_task(
            task=task,
            harness="agistack",
            model="mock",
            complete=noop,
            timeout_s=360,
        )
        self.assertEqual((result["status"], result["reward"]), ("fail", 0))


@unittest.skipUnless(
    os.environ.get("AGISTACK_TEST_RUNSC") == "1", "needs prebuilt runsc images"
)
class OfflineIntegration(unittest.TestCase):
    def test_file_agistack(self):
        case = cases()[2]
        with tempfile.TemporaryDirectory() as tmp:
            workspace = Path(tmp)
            prepare(case, workspace)
            result = isolation.run_workspace(
                harness="agistack",
                workspace=workspace,
                prompt=case.prompt,
                model="mock",
                complete=Script(case, 10).complete,
                timeout_s=180,
                cancelled=lambda: False,
            )
            self.assertEqual(result["status"], "done")
            self.assertEqual(result["reply"]["final_text"], case.final_text)
            self.assertEqual(result["paths"], ["tickets.json"])
            self.assertNotIn(case.final_text, json.dumps(result["trajectory"]))

    def test_controls(self):
        for case in ("orders-report", "duration-fix"):
            with self.subTest(case=case):
                self.assertEqual(
                    isolation.dry_run(archive(case)),
                    {
                        "status": "pass",
                        "reason": "verified",
                        "oracle": 1,
                        "nop": 0,
                    },
                )

    def test_file_pi(self):
        case = cases()[0]
        with tempfile.TemporaryDirectory() as tmp:
            workspace = Path(tmp)
            prepare(case, workspace)
            result = isolation.run_pi(
                workspace=workspace,
                prompt=case.prompt,
                model="mock",
                complete=Script(case, 10).complete,
                timeout_s=180,
                cancelled=lambda: False,
            )
            self.assertEqual(result["status"], "done")
            self.assertTrue(
                all(
                    check(
                        case,
                        workspace,
                        result["reply"],
                        result["requested"],
                        result["paths"],
                    ).values()
                )
            )
            self.assertNotIn("invoice.json", json.dumps(result["trajectory"]))

    def test_agent_and_verifier(self):
        expected = {"Oslo": 11, "Paris, TX": 9, "Tokyo": 1}

        def mock(body):
            self.assertEqual(
                {t["function"]["name"] for t in body["tools"]},
                {"read", "write", "edit"},
            )
            done = any(message.get("role") == "tool" for message in body["messages"])
            message = {"role": "assistant", "content": "ok"}
            if not done:
                message["tool_calls"] = [
                    {
                        "type": "function",
                        "id": "fake",
                        "function": {
                            "name": "write",
                            "arguments": json.dumps(
                                {
                                    "path": "shipped.json",
                                    "content": json.dumps(expected),
                                }
                            ),
                        },
                    }
                ]
            return {
                "model": body["model"],
                "choices": [
                    {
                        "finish_reason": "stop" if done else "tool_calls",
                        "message": message,
                    }
                ],
            }

        for harness in ("pi", "agistack"):
            with self.subTest(harness=harness):
                result = isolation.run_task(
                    task=archive(),
                    harness=harness,
                    model="fake",
                    complete=mock,
                    timeout_s=180,
                )
                self.assertEqual(
                    (result["status"], result["reward"]), ("pass", 1), result["reason"]
                )
