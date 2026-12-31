"""Convert one completed AGI Stack Harbor job to the local paired-report format."""

import argparse
import json
from collections import Counter
from datetime import datetime
from pathlib import Path


def read(path):
    return json.loads(path.read_text(encoding="utf-8"))


def classify(trial, agent):
    """Require an independent, valid reward as well as a completed Host turn."""
    exception = trial.get("exception_info") or {}
    if exception.get("exception_type") == "AgentTimeoutError":
        return "fail", "timeout"
    if agent.get("status") == "infra":
        return "infra", agent["reason"]
    if exception or trial.get("reward_valid") is not True:
        return "infra", "harbor_error"
    reward = ((trial.get("verifier_result") or {}).get("rewards") or {}).get("reward")
    if reward not in (0, 1) or not agent:
        return "infra", "missing_evidence"
    if agent.get("status") == "fail":
        return "fail", agent["reason"]
    if agent.get("status") != "done":
        return "infra", "missing_completion"
    return ("pass", "verified") if reward == 1 else ("fail", "verification_failed")


def rows(job):
    header = read(job / "result.json")
    trials = [(read(path), path.parent) for path in job.glob("*/result.json")]
    if not header.get("finished_at") or header["n_total_trials"] != len(trials) or not trials:
        raise ValueError("Expected a completed job with all per-trial results")
    attempts = Counter()
    for trial, directory in sorted(trials, key=lambda item: (item[0]["started_at"], item[1])):
        info = trial.get("agent_info") or {}
        if info.get("name") != "agistack":
            raise ValueError("Expected AGI Stack trial logs")
        task = trial["task_name"]
        attempts[task] += 1
        path = directory / "agent" / "result.json"
        agent = read(path) if path.is_file() else {}
        stats = (trial.get("agent_result") or {}).get("metadata") or {}
        status, reason = classify(trial, agent)
        config = trial["config"]
        timing = trial.get("agent_execution") or trial
        start = datetime.fromisoformat(timing["started_at"])
        end = datetime.fromisoformat(timing.get("finished_at") or trial["finished_at"])
        yield {
            "case_id": task,
            "attempt": attempts[task],
            "mode": "harbor",
            "model": stats.get("model") or config["agent"]["model_name"],
            "agent_version": info.get("version"),
            "status": status,
            "reason": reason,
            "elapsed_s": agent.get("elapsed_s", (end - start).total_seconds()),
            "agent_timeout_multiplier": (
                config.get("agent_timeout_multiplier") or config.get("timeout_multiplier", 1)
            ),
            "supervisor_calls": agent.get("supervisor_calls"),
            "trajectory": f"{directory.name}/agent/trajectory.json" if agent else None,
            **{
                key: stats.get(key)
                for key in (
                    "calls",
                    "input_tokens",
                    "cached_tokens",
                    "output_tokens",
                    "cost_usd",
                    "price_id",
                    "max_calls",
                )
            },
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("job", type=Path)
    args = parser.parse_args()
    try:
        records = list(rows(args.job))
    except (OSError, ValueError, KeyError, TypeError) as exc:
        parser.error(f"Invalid Harbor job ({type(exc).__name__})")
    for row in records:
        print(json.dumps(row, ensure_ascii=False, allow_nan=False))


if __name__ == "__main__":
    main()
