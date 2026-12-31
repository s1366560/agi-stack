import json
import tempfile
import unittest
from pathlib import Path

from .harbor_results import classify, rows


class HarborResultsTest(unittest.TestCase):
    def test_reward_alone_cannot_pass_and_missing_reward_is_not_a_zero(self):
        trial = {"reward_valid": True, "verifier_result": {"rewards": {"reward": 1}}}
        done = {"status": "done"}
        self.assertEqual(classify(trial, done)[0], "pass")
        self.assertEqual(classify(trial, {})[0], "infra")
        self.assertEqual(classify(trial, {"status": "fail", "reason": "paused"})[0], "fail")
        self.assertEqual(classify({"reward_valid": True}, done)[0], "infra")
        trial["verifier_result"]["rewards"]["reward"] = 0
        self.assertEqual(classify(trial, done)[0], "fail")
        trial["reward_valid"] = False
        self.assertEqual(classify(trial, done)[0], "infra")

    def test_unfinished_job_is_never_summarized(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            (path / "result.json").write_text(json.dumps({"finished_at": None}))
            with self.assertRaises(ValueError):
                list(rows(path))
