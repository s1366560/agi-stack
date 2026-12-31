"""Synthetic aggregate checks. No external dependencies or model calls."""

import json
import tempfile
import unittest
from pathlib import Path

if __package__:
    from .report import compare, load, render, summarize
else:
    from report import compare, load, render, summarize


def rows(**cases):
    codes = {"1": "pass", "0": "fail", "-": "infra"}
    return [
        {
            "case_id": key,
            "attempt": i,
            "status": codes[s],
            "cost_usd": 0.25,
            "elapsed_s": i,
            "mode": "offline",
            "model": "fixture",
            "input_tokens": 20,
            "cached_tokens": 5,
            "output_tokens": 2,
            "calls": 1,
        }
        for key, runs in cases.items()
        for i, s in enumerate(runs, 1)
    ]


class ReportTest(unittest.TestCase):
    def test_task_weighting_excludes_infra_and_reports_denominators(self):
        data = rows(x="110", y="0--", z="---")
        data[-1]["elapsed_s"] = 999
        result = summarize(iter(data))
        self.assertEqual(result["n_cases"], 3)
        self.assertEqual(result["n_scored_cases"], 2)
        self.assertEqual(result["n_trials"], 9)
        self.assertEqual(result["n_infra"], 5)
        self.assertEqual(result["n_scored"], 4)
        self.assertEqual(result["n_pass"], 2)
        self.assertAlmostEqual(result["pass@1"], 1 / 3)
        self.assertEqual(result["n_cases3"], 1)
        self.assertEqual(result["pass@3"], 1)
        self.assertEqual(result["pass^3"], 0)
        self.assertEqual(result["cost_usd"], 2.25)
        self.assertEqual(result["cost_per_pass"], 0.5)
        self.assertEqual(result["p95_elapsed_s"], 3)
        self.assertEqual(result["input_tokens"], 80)
        self.assertEqual(result["cached_tokens"], 20)
        self.assertEqual(result["output_tokens"], 8)
        self.assertEqual(result["calls"], 4)
        self.assertIsNone(result["cases"]["z"]["pass@1"])

    def test_more_than_three_attempts_use_combinations(self):
        result = summarize(rows(x="1110", y="1000"))
        self.assertEqual(result["pass@1"], 0.5)
        self.assertEqual(result["pass@3"], 0.875)
        self.assertEqual(result["pass^3"], 0.125)

    def test_no_success_and_missing_usage_are_not_free_trials(self):
        self.assertIsNone(summarize(rows(x="0"))["cost_per_pass"])
        self.assertIsNone(summarize(rows(x="---"))["pass@1"])
        data = rows(x="10-")
        data[2]["cost_usd"] = None
        self.assertIsNone(summarize(data)["cost_usd"])
        self.assertEqual(summarize(data)["cost_per_pass"], 0.5)
        data[0]["cost_usd"] = None
        del data[1]["input_tokens"]
        result = summarize(data)
        for key in ["pass@3", "pass^3", "cost_per_pass", "input_tokens"]:
            self.assertIsNone(result[key])
        self.assertEqual(result["pass@1"], 0.5)
        self.assertIn("pass@3", render(result))

    def test_pair_by_task_and_attempt_preserving_infra_gaps(self):
        base = rows(a="100", b="11-", c="---")
        new = rows(a="11-", b="0-1", c="111")
        result = compare(base, new)
        self.assertEqual(result, compare(reversed(base), reversed(new)))
        self.assertEqual(result["n_paired"], 3)
        self.assertEqual(result["n_paired_cases"], 2)
        self.assertEqual(result["delta"], -0.25)
        self.assertEqual(result["ci95"], [-1, 0.5])
        self.assertEqual(result["regressions"], ["b"])
        self.assertIn("b", render(result))
        self.assertIsNone(compare(rows(x="-"), rows(x="0"))["delta"])
        self.assertIsNone(compare(rows(x="1"), rows(x="0"))["ci95"])

    def test_reject_incompatible_or_invalid_results(self):
        sample = rows(a="1")
        for key, value in [
            ("status", "skipped"),
            ("case_id", ""),
            ("attempt", 0),
            ("attempt", True),
            ("elapsed_s", -1),
            ("calls", 1.5),
            ("cost_usd", float("nan")),
        ]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                summarize([{**sample[0], key: value}])
        for invalid in (
            [],
            sample * 2,
            rows(a="1", b="1"),
            rows(a="11"),
            [{**sample[0], "model": "other"}],
            [{**sample[0], "mode": "live"}],
        ):
            with self.assertRaises(ValueError):
                compare(sample, invalid)
        with self.assertRaises(ValueError):
            summarize(sample + [{**sample[0], "model": "other", "case_id": "b"}])

    def test_budget_and_tariff_are_comparison_conditions(self):
        base = rows(a="1")
        for key, value in [("max_calls", 5), ("timeout_s", 30), ("price_id", "new")]:
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, key):
                compare(base, [{**base[0], key: value}])

    def test_load_jsonl_with_contextual_error(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "runs.jsonl"
            data = rows(a="110")
            path.write_text("\n".join(map(json.dumps, data)) + "\n")
            self.assertEqual(load(path), data)
            path.write_text(json.dumps(data[0]) + "\ninvalid\n")
            with self.assertRaisesRegex(ValueError, ":2"):
                load(path)


if __name__ == "__main__":
    unittest.main()
