"""Summarize a single JSONL run or compare matched trials with a baseline."""

import argparse
import json
import math
import random
import statistics
from collections import defaultdict
from collections.abc import Iterable
from pathlib import Path

COUNTERS = ("calls", "input_tokens", "cached_tokens", "output_tokens")
CONDITIONS = ("mode", "model", "max_calls", "timeout_s", "price_id", "agent_timeout_multiplier")
BOOTSTRAP_DRAWS = 2000
BOOTSTRAP_SEED = 20261020


def load(path: Path) -> list[dict]:
    rows = []
    with path.open(encoding="utf-8") as stream:
        for line_number, line in enumerate(stream, 1):
            if line.strip():
                try:
                    rows.append(json.loads(line))
                except ValueError:
                    raise ValueError(f"{path}:{line_number}: invalid JSON") from None
    return rows


def _validate(rows: list[dict]) -> None:
    if not rows:
        raise ValueError("no trials")
    seen = set()
    for i, row in enumerate(rows, 1):
        if not isinstance(row, dict):
            raise TypeError(f"trial {i}: expected an object")
        for field in ("case_id", "mode", "model"):
            if not isinstance(row.get(field), str) or not row[field].strip():
                raise ValueError(f"trial {i}: missing {field}")
        if any(row.get(key) != rows[0].get(key) for key in CONDITIONS):
            raise ValueError("mixed model, mode, budget or price table")
        if row.get("status") not in ("pass", "fail", "infra"):
            raise ValueError(f"trial {i}: invalid status")
        if type(row.get("attempt")) is not int or row["attempt"] < 1:
            raise ValueError(f"trial {i}: invalid attempt")
        key = row["case_id"], row["attempt"]
        if key in seen:
            raise ValueError(f"trial {i}: duplicate case and attempt")
        seen.add(key)
        for field in (*COUNTERS, "cost_usd", "elapsed_s"):
            value = row.get(field)
            if value is None and field != "elapsed_s":
                continue
            kinds = (int,) if field in COUNTERS else (float, int)
            if type(value) not in kinds or value < 0 or not math.isfinite(value):
                raise ValueError(f"trial {i}: invalid {field}")


def _sum(rows: list[dict], field: str) -> float | int | None:
    # Partial metering cannot establish a total. An explicit zero is valid.
    if not rows or any(row.get(field) is None for row in rows):
        return None
    return sum(row[field] for row in rows)


def _usage(rows: list[dict]) -> dict:
    scored = [r for r in rows if r["status"] != "infra"]
    n = len(scored)
    passed = sum(r["status"] == "pass" for r in scored)
    cost = _sum(scored, "cost_usd")
    times = sorted(r["elapsed_s"] for r in scored)
    return {
        "n_trials": len(rows),
        "n_scored": n,
        "n_infra": len(rows) - n,
        "n_pass": passed,
        "cost_usd": _sum(rows, "cost_usd"),
        "scored_cost_usd": cost,
        "n_cost_unknown": sum(r.get("cost_usd") is None for r in rows),
        "cost_per_trial": cost / n if cost is not None else None,
        "cost_per_pass": cost / passed if passed and cost is not None else None,
        "mean_elapsed_s": statistics.fmean(times) if times else None,
        "p50_elapsed_s": statistics.median(times) if times else None,
        "p95_elapsed_s": times[math.ceil(n * 0.95) - 1] if times else None,
        **{field: _sum(scored, field) for field in COUNTERS},
    }


def _case(rows: list[dict]) -> dict:
    result = _usage(rows)
    n, c = result["n_scored"], result["n_pass"]
    return {
        **result,
        "pass@1": c / n if n else None,
        "pass@3": 1 - math.comb(n - c, 3) / math.comb(n, 3) if n >= 3 else None,
        "pass^3": math.comb(c, 3) / math.comb(n, 3) if n >= 3 else None,
    }


def summarize(rows: Iterable[dict]) -> dict:
    """Each eligible task contributes once, regardless of its scored trial count."""
    rows = list(rows)
    _validate(rows)
    grouped = defaultdict(list)
    for row in rows:
        grouped[row["case_id"]].append(row)
    cases = {key: _case(grouped[key]) for key in sorted(grouped)}
    metrics = {}
    for metric in ("pass@1", "pass@3", "pass^3"):
        values = [c[metric] for c in cases.values() if c[metric] is not None]
        metrics[metric] = statistics.fmean(values) if values else None
    return {
        **{key: rows[0].get(key) for key in CONDITIONS},
        **_usage(rows),
        "n_cases": len(cases),
        "n_scored_cases": sum(c["n_scored"] > 0 for c in cases.values()),
        "n_cases3": sum(c["n_scored"] >= 3 for c in cases.values()),
        **metrics,
        "cases": cases,
    }


def _interval(diffs: list[float]) -> list[float] | None:
    if len(diffs) < 2:
        return None
    rng = random.Random(BOOTSTRAP_SEED)
    boot = [statistics.fmean(rng.choices(diffs, k=len(diffs))) for _ in range(BOOTSTRAP_DRAWS)]
    cutoffs = statistics.quantiles(boot, n=40, method="inclusive")
    return [cutoffs[0], cutoffs[-1]]


def compare(baseline_rows: Iterable[dict], candidate_rows: Iterable[dict]) -> dict:
    """Pair by task and attempt, then resample whole tasks for the pass@1 delta."""
    left, right = list(baseline_rows), list(candidate_rows)
    baseline, candidate = summarize(left), summarize(right)
    for key in CONDITIONS:
        if baseline[key] != candidate[key]:
            raise ValueError(f"incompatible {key}")
    a = {(r["case_id"], r["attempt"]): r["status"] for r in left}
    b = {(r["case_id"], r["attempt"]): r["status"] for r in right}
    if a.keys() != b.keys():
        raise ValueError("mismatched case IDs or attempt numbers")
    pairs = defaultdict(list)
    for key in sorted(a):
        if "infra" not in (a[key], b[key]):
            pairs[key[0]].append((b[key] == "pass") - (a[key] == "pass"))
    by_case = {key: statistics.fmean(items) for key, items in pairs.items()}
    diffs = list(by_case.values())
    return {
        "baseline": baseline,
        "candidate": candidate,
        "n_paired": sum(map(len, pairs.values())),
        "n_paired_cases": len(diffs),
        "case_deltas": by_case,
        "regressions": [key for key, delta in by_case.items() if delta < 0],
        "improvements": [key for key, delta in by_case.items() if delta > 0],
        "delta": statistics.fmean(diffs) if diffs else None,
        "ci95": _interval(diffs),
        "bootstrap_draws": BOOTSTRAP_DRAWS,
        "bootstrap_seed": BOOTSTRAP_SEED,
    }


def _fmt(v: float | None, spec: str = "") -> str:
    return format(v, spec) if v is not None else "—"


def _table(s: dict) -> str:
    lines = [
        f"模式 {s['mode']} · 模型 {s['model']}",
        (
            f"共 {s['n_trials']} 次，计分 {s['n_scored']}，通过 {s['n_pass']}，"
            f"基础设施异常 {s['n_infra']}。有效题 {s['n_scored_cases']}/{s['n_cases']}，"
            f"至少三次有效的题 {s['n_cases3']}/{s['n_cases']}。"
        ),
        "",
        "| 任务 | 通过/计分 | 排除 | pass@1 | pass@3 | pass^3 | 每次成功 USD | 耗时 P50/P95 秒 |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for key, row in [*s["cases"].items(), ("汇总", s)]:
        lines.append(
            f"| {key} | {row['n_pass']}/{row['n_scored']} | {row['n_infra']} "
            f"| {_fmt(row['pass@1'], '.1%')} | {_fmt(row['pass@3'], '.1%')} "
            f"| {_fmt(row['pass^3'], '.1%')} | {_fmt(row['cost_per_pass'], '.6f')} "
            f"| {_fmt(row['p50_elapsed_s'], '.2f')}/{_fmt(row['p95_elapsed_s'], '.2f')} |"
        )
    lines += [
        "",
        (
            f"总费用 {_fmt(s['cost_usd'], '.6f')} USD，费用未知 {s['n_cost_unknown']} 次。"
            f"计分试次平均费用 {_fmt(s['cost_per_trial'], '.6f')} USD，"
            f"平均耗时 {_fmt(s['mean_elapsed_s'], '.2f')} 秒。"
        ),
        (
            f"计分试次共调用 {_fmt(s['calls'])} 次，输入 {_fmt(s['input_tokens'])} tokens，"
            f"其中缓存 {_fmt(s['cached_tokens'])}，输出 {_fmt(s['output_tokens'])} tokens。"
        ),
    ]
    return "\n".join(lines)


def render(summary: dict) -> str:
    notes = (
        "成功率按题等权。每次成功费用包含计分失败的费用。"
        "总费用含基础设施异常，其余用量及耗时仅统计计分试次。— 表示无可用估计。"
    )
    if "candidate" not in summary:
        return f"{_table(summary)}\n\n{notes}"
    ci = summary["ci95"]
    delta = summary["delta"]
    difference = "—" if delta is None else f"{delta * 100:+.2f}"
    bounds = "—" if ci is None else f"[{ci[0] * 100:+.2f}, {ci[1] * 100:+.2f}]"
    return "\n\n".join(
        [
            "## 基线",
            _table(summary["baseline"]),
            "## 候选",
            _table(summary["candidate"]),
            notes,
            "## 同题配对比较",
            (
                f"两侧均计分 {summary['n_paired']} 对，覆盖 {summary['n_paired_cases']} 题。"
                f"候选减基线的 pass@1 差为 {difference} 个百分点，"
                f"按题重采样的 95% 区间为 {bounds} 个百分点。少量合成题仅供诊断。"
            ),
            "改善题 " + (", ".join(summary["improvements"]) or "无") + "。"
            "退化题 " + (", ".join(summary["regressions"]) or "无") + "。",
        ]
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--json", action="store_true", help="print JSON instead of Markdown")
    args = parser.parse_args()
    try:
        rows = load(args.candidate)
        result = compare(load(args.baseline), rows) if args.baseline else summarize(rows)
        print(
            json.dumps(result, indent=2, ensure_ascii=False, allow_nan=False)
            if args.json
            else render(result)
        )
    except (OSError, ValueError, TypeError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
