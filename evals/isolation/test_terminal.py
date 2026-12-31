"""Offline unit checks for the pinned Terminal-Bench provisioner."""

import hashlib
import io
import re
import tarfile
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

from . import terminal, terminal_controls
from .prepare import TERMINAL_TASKS


class TerminalTests(unittest.TestCase):
    def test_pinned_subset_and_sources(self):
        self.assertEqual(set(terminal.PACKAGES), set(TERMINAL_TASKS))
        self.assertEqual(len(TERMINAL_TASKS), 10)
        for name in TERMINAL_TASKS:
            with self.subTest(name=name):
                sources = terminal.resources(name)
                for file in (
                    "solution/solve.sh",
                    "tests/test_outputs.py",
                    "instruction.md",
                    "task.toml",
                ):
                    self.assertIn(f"tasks/{name}/{file}", sources)
                for key, (url, digest) in sources.items():
                    self.assertTrue(url.startswith("https://"))
                    self.assertTrue(re.fullmatch("[0-9a-f]{64}", digest))
                    self.assertNotIn("..", Path(key).parts)
                    self.assertFalse(Path(key).is_absolute())
                self.assertRegex(
                    terminal.image_name(name),
                    "^agistack-terminal:" + name + "-[0-9a-f]{12}(-v2-[0-9a-f]{8})?$",
                )
        self.assertIn("--runtime=runsc", terminal.RUN)
        self.assertIn("--network=none", terminal.RUN)
        self.assertIn("--pull=never", terminal.RUN)
        self.assertNotIn("-v", terminal.RUN)

    def test_cython_display_dependencies_are_versioned_separately(self):
        assets = terminal.display_assets()
        for package in ("libgl1", "libfontconfig1", "libfreetype6"):
            self.assertIn(f"debs/{package}.deb", assets)
        self.assertTrue(any(path.startswith("wheels/kiwisolver-") for path in assets))
        self.assertIn("-v2-", terminal.image_name("build-cython-ext"))
        self.assertNotIn("-v2-", terminal.image_name("cancel-async-tasks"))
        self.assertIn("directory = /opt/pyknotid/.git", terminal.GIT_MIRROR)

    def test_offline_checksum_and_corrupt_files(self):
        name = "example"
        data = b"pinned"
        item = (name, ("https://example.invalid", hashlib.sha256(data).hexdigest()))
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(terminal, "CACHE", Path(tmp)),
            patch.object(terminal, "urlopen") as network,
        ):
            for invalid in (None, b"bad"):
                if invalid is not None:
                    (Path(tmp) / name).write_bytes(invalid)
                with self.assertRaises(ValueError):
                    terminal.download(item, offline=True)
            (Path(tmp) / name).write_bytes(data)
            terminal.download(item, offline=True)
            network.assert_not_called()

    def test_public_task_has_no_solution_or_extra_files(self):
        name = "cancel-async-tasks"
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp) / "inputs"
            root = Path(tmp) / "dataset"
            source = cache / "tasks" / name
            (source / "tests").mkdir(parents=True)
            (source / "tests" / "test.py").write_text("gold")
            (source / "tests" / "test_outputs.py").write_text("gold")
            (source / "tests" / "other.py").write_text("ignored")
            (source / "solution").mkdir()
            (source / "solution" / "solve.sh").write_text("not published")
            (source / "instruction.md").write_text("guide")
            (source / "task.toml").write_text(
                '[environment]\ndocker_image = "remote"\nallow_internet = true\n'
            )
            with (
                patch.object(terminal, "CACHE", cache),
                patch.object(terminal, "DATASET", root),
            ):
                tag = terminal.image_name(name)
                task = terminal.publish(name, tag)
                self.assertEqual(terminal.publish(name, tag), task)
                config = tomllib.loads((task / "task.toml").read_text())
                self.assertEqual(config["environment"], {"docker_image": tag})
                self.assertEqual((task / "instruction.md").read_text(), "guide")
                self.assertEqual((task / "tests/test.py").read_text(), "gold")
                self.assertEqual(
                    (task / "environment/Dockerfile").read_text(),
                    f"FROM {tag}\nWORKDIR /app\n",
                )
                self.assertFalse((task / "solution").exists())
                self.assertFalse((task / "tests/other.py").exists())

    def test_oracle_only_strips_online_installs(self):
        name = "test"
        path = f"tasks/{name}/solution/solve.sh"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / path).parent.mkdir(parents=True)
            data = b"apt-get update && apt-get install -y tool\npip install dependency\npip install -e .\nuv run document_processor.py\n"
            (root / path).write_bytes(data)
            sources = {
                path: ("https://example.invalid", hashlib.sha256(data).hexdigest())
            }
            with (
                patch.object(terminal, "CACHE", root),
                patch.object(terminal_controls, "CACHE", root),
                patch.object(terminal_controls, "resources", return_value=sources),
            ):
                output = terminal_controls.oracle(name)
                self.assertEqual(
                    output.strip(), b"pip install -e .\npython document_processor.py"
                )

    def test_archive_contains_only_regular_data(self):
        out = io.BytesIO()
        terminal.archive(out, {"a.txt": b"data"})
        out.seek(0)
        with tarfile.open(fileobj=out) as tar:
            self.assertEqual(tar.getnames(), ["a.txt"])
            self.assertTrue(tar.getmember("a.txt").isfile())
            self.assertEqual(tar.extractfile("a.txt").read(), b"data")
