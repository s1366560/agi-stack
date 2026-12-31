"""SWE staging invariants. No Docker, network access or downloaded Python imports."""

import json
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from . import swe, swe_verify


class SWEPreparationTests(unittest.TestCase):
    def test_offline_inputs_must_be_cached_and_have_expected_digest(self):
        with tempfile.TemporaryDirectory() as temp:
            artifact = Path(temp) / "file"
            with self.assertRaises(FileNotFoundError):
                swe.fetch(artifact, None, "invalid", offline=True)
            artifact.write_text("modified")
            with self.assertRaisesRegex(ValueError, "Digest mismatch"):
                swe.fetch(artifact, None, "invalid", offline=True)

    def test_archive_cannot_escape_repository_after_stripping_root(self):
        def link(name, target):
            item = tarfile.TarInfo(name)
            item.type = tarfile.SYMTYPE
            item.linkname = target
            return item

        swe.validate_archive(
            [
                tarfile.TarInfo("django-abc/tests/test.py"),
                link("django-abc/docs/example", "../examples/page"),
            ],
            "abc",
        )
        for entry in (
            link("django-abc/docs/example", "../../etc"),
            link("django-abc/docs/example", "/etc"),
            link("django-abc/docs/example", "../../django-abc/test"),
            tarfile.TarInfo("django-abc//etc"),
            tarfile.TarInfo("django-abc/../tests/test.py"),
            tarfile.TarInfo("other/tests/test.py"),
        ):
            with self.subTest(path=entry.name), self.assertRaises(ValueError):
                swe.validate_archive([entry], "abc")

    def test_shared_task_keeps_oracle_out_of_workspace_and_verifier(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "input"
            task = root / "staged"
            archive = root / "abc.tar.gz"
            (source / "tests").mkdir(parents=True)
            (source / "instruction.md").write_text("Fix regression")
            (source / "task.toml").write_text("[environment]\n")
            (source / "tests/test.sh").write_text(
                "./tests/runtests.py --verbosity 2 --settings=test_sqlite --parallel 1 example || true\n"
            )
            with tarfile.open(archive, "w:gz") as tar:
                tar.addfile(tarfile.TarInfo("django-abc/tests/example.py"))
            datum = {
                "instance_id": "sample",
                "base_commit": "abc",
                "patch": "ORACLE_ONLY",
                "test_patch": "--- a/tests/example.py\n+++ b/tests/example.py\n",
                "FAIL_TO_PASS": '["test_regression"]',
                "PASS_TO_PASS": '["test_base"]',
            }
            with patch.object(swe, "grader"):
                swe.stage_task(source, task, archive, swe.RUNTIME, None, datum)
            self.assertEqual((task / "solution/gold.patch").read_text(), datum["patch"])
            self.assertEqual(
                (task / "environment/repo.tar.gz").read_bytes(), archive.read_bytes()
            )
            self.assertEqual((task / "instruction.md").read_text(), "Fix regression")
            for file in task.rglob("*"):
                if file.is_file() and "solution" not in file.parts:
                    self.assertNotIn(datum["patch"].encode(), file.read_bytes())
            config = json.loads((task / "tests/config.json").read_text())
            self.assertEqual(config["FAIL_TO_PASS"], ["test_regression"])
            self.assertEqual(config["PASS_TO_PASS"], ["test_base"])

    def test_broken_runner_and_broken_baseline_do_not_count_as_negative_controls(self):
        report = {
            "status": "unresolved",
            "FAIL_TO_PASS": {"passed": 0, "total": 1, "failed": 1},
            "PASS_TO_PASS": {"passed": 2, "total": 2, "failed": 0},
        }
        self.assertTrue(swe.valid_control(report, b"0", False))
        self.assertFalse(swe.valid_control(report, b"1", False))
        self.assertFalse(swe.valid_control(report, b"0", True))
        report["status"] = "test_runner_error"
        self.assertFalse(swe.valid_control(report, b"0", False))
        report["status"] = "unresolved"
        report["PASS_TO_PASS"]["passed"] = 1
        self.assertFalse(swe.valid_control(report, b"0", False))
        report["PASS_TO_PASS"]["passed"] = 2
        report["FAIL_TO_PASS"] = {"passed": 1, "total": 1, "failed": 0}
        report["status"] = "resolved"
        self.assertTrue(swe.valid_control(report, b"1", True))


class SWEVerifierTests(unittest.TestCase):
    def test_unittest_documentation_and_311_labels_keep_failure_and_skip(self):
        config = {
            "FAIL_TO_PASS": ["test_query (a.Queries.test_query)"],
            "PASS_TO_PASS": ["test_sort (a.Queries)", "test_doc (a.Read)"],
        }
        output = (
            "test_query (a.Queries)\nAn explanation. ... FAIL\n"
            "test_sort (a.Queries) ... skipped 'no database'\n"
            "test_doc (a.Read)\nA docstring. ... ok\n"
            "test_extra (a.Read) ... ok\n"
        )
        self.assertEqual(
            list(swe_verify.label_aliases(output, config)),
            [
                "test_query (a.Queries.test_query) ... FAIL",
                "test_sort (a.Queries) ... skipped 'no database'",
                "test_doc (a.Read) ... ok",
            ],
        )

    def test_diagnostics_are_valid_bounded_json_and_do_not_echo_output(self):
        with (
            tempfile.TemporaryDirectory() as temp,
            patch.object(swe_verify, "OUT", Path(temp)),
        ):
            swe_verify.save({"failed_tests": ["t" * 120] * 100}, False)
            details = (Path(temp) / "details.json").read_bytes()
            self.assertLessEqual(len(details), 8192)
            self.assertTrue(json.loads(details)["truncated"])
            self.assertEqual((Path(temp) / "reward.txt").read_text(), "0\n")
