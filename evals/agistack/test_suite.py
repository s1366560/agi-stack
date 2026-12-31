"""Exercise the task contract without a Host, credentials, or model."""

import json
import tempfile
import unittest
from pathlib import Path

if __package__:
    from .suite import cases, prepare, verify
else:
    from suite import cases, prepare, verify


class SuiteTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.tasks = {case.id: case for case in cases()}

    def replay(self, key):
        case = self.tasks[key]
        ws = self.root / key
        prepare(case, ws)
        for act in case.actions:
            args = act["arguments"]
            path = ws / args["path"]
            if act["name"] == "read":
                self.assertTrue(path.read_text(encoding="utf-8"))
            else:
                self.assertEqual(act["name"], "write")
                path.write_text(args["content"], encoding="utf-8")
        return case, ws

    def test_offline_examples_and_empty_submission(self):
        self.assertEqual(len(self.tasks), len(cases()))
        for key in self.tasks:
            with self.subTest(case=key):
                case, ws = self.replay(key)
                result = verify(case, ws, case.final_text)
                self.assertTrue(result and all(result.values()), result)
                blank = self.root / ("untouched-" + key)
                prepare(case, blank)
                self.assertFalse(all(verify(case, blank, "").values()))
                (ws / "extra.txt").write_bytes(b"")
                self.assertFalse(all(verify(case, ws, case.final_text).values()))

    def test_only_requested_mutations(self):
        case, ws = self.replay("config")
        path = ws / "settings.json"
        expected = json.loads(path.read_text())
        path.write_text(json.dumps(expected, sort_keys=True, indent=4))
        self.assertTrue(all(verify(case, ws, case.final_text).values()))
        expected["production"]["retry_limit"] += 1
        path.write_text(json.dumps(expected))
        self.assertFalse(all(verify(case, ws, case.final_text).values()))

    def test_answer_cannot_substitute_for_file(self):
        case, ws = self.replay("invoice")
        path = ws / "invoice.json"
        answer = path.read_text()
        path.unlink()
        self.assertFalse(all(verify(case, ws, answer).values()))
        for invalid in (
            b"not json",
            b"\xff",
            b"[" * 2000,
            b"x" * 65537,
            ('{"total_cents":1,' + answer[1:]).encode(),
        ):
            path.write_bytes(invalid)
            self.assertFalse(all(verify(case, ws, case.final_text).values()))

    def test_read_only_requires_exact_answer_and_original_inputs(self):
        case, ws = self.replay("readonly")
        self.assertTrue(case.read_only)
        self.assertNotIn(case.final_text, case.prompt)
        self.assertTrue(all(verify(case, ws, case.final_text + "\n").values()))
        self.assertFalse(all(verify(case, ws, "wrong " + case.final_text).values()))
        (ws / "tickets.json").write_text("{}")
        self.assertFalse(all(verify(case, ws, case.final_text).values()))

    def test_links_and_preexisting_workspaces_are_rejected(self):
        case, ws = self.replay("invoice")
        path = ws / "invoice.json"
        outside = path.rename(self.root / "outside")
        path.symlink_to(outside)
        self.assertFalse(all(verify(case, ws, case.final_text).values()))
        with self.assertRaises(ValueError):
            prepare(case, ws)
        self.assertTrue(path.is_symlink())


if __name__ == "__main__":
    unittest.main()
