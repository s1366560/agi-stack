"""Scores exclude infrastructure failures. Spend includes every attempted provider call."""

import csv
import io
import json
from collections import defaultdict
from datetime import UTC, datetime
from statistics import fmean

from .catalog import LEGACY_PROTOCOL, encode, require

TERMINAL = {"completed", "cancelled", "infrastructure_error"}
FINISHED = {"pass", "fail", "infra", "cancelled"}


def total(rows, key):
    items = [r[key] for r in rows]
    return None if None in items else round(sum(items), 12)


def metrics(rows, k):
    groups = defaultdict(list)
    for r in rows:
        if r["status"] in ("pass", "fail"):
            groups[r["agent_id"], r["case_id"]].append(r["status"] == "pass")
    complete = [g for g in groups.values() if len(g) == k]
    return {
        "passed": sum(r["status"] == "pass" for r in rows),
        "failed": sum(r["status"] == "fail" for r in rows),
        "infra": sum(r["status"] == "infra" for r in rows),
        "pass_at_1": fmean(map(fmean, groups.values())) if groups else None,
        "pass_at_k": fmean(map(any, complete)) if complete else None,
        "pass_all": fmean(map(all, complete)) if complete else None,
        "calls": total(rows, "calls"),
        "cost_usd": total(rows, "cost_usd"),
    }


def run(db, p, rid):
    r = db(
        "SELECT * FROM eval_runs WHERE id=? AND tenant=? AND project=? AND (owner_id=? OR shared=1)",
        rid,
        *p.scope,
        p.user,
    ).fetchone()
    require(r, "run_not_found", 404)
    return r


def trials(db, rid):
    calls = defaultdict(list)
    for c in db(
        "SELECT c.* FROM eval_model_calls c JOIN eval_trials t ON t.id=c.trial_id WHERE t.run_id=?",
        rid,
    ):
        calls[c["trial_id"]].append(c)
    for t in db("SELECT * FROM eval_trials WHERE run_id=? ORDER BY ordinal", rid):
        row = {
            k: t[k]
            for k in (
                "id",
                "case_id",
                "agent_id",
                "attempt",
                "status",
                "reason",
                "elapsed_s",
            )
        }
        row.update(
            {
                k: total(calls[t["id"]], k)
                for k in ("calls", "cost_usd", "input_tokens", "output_tokens")
            }
        )
        yield row


def summary(db, p, r, detail=True):
    s = json.loads(r["spec"])
    rows = list(trials(db, r["id"]))
    result = {
        k: s[k]
        for k in (
            "suite_id",
            "agent_ids",
            "model",
            "profile",
            "rounds",
            "concurrency",
            "timeout_s",
            "max_calls",
        )
    }
    result.update(
        id=r["id"],
        suite_name=r["suite_name"],
        suite_version=s["version"],
        protocol_version=s.get("protocol_version", LEGACY_PROTOCOL),
        versions=s.get("versions", {}),
        price_id=s["price_id"],
        status=r["status"],
        shared=bool(r["shared"]),
        owned=p.user == r["owner_id"],
        created_at=datetime.fromtimestamp(r["created"], UTC).isoformat(),
        total=len(rows),
        finished=sum(t["status"] in FINISHED for t in rows),
        input_tokens=total(rows, "input_tokens"),
        output_tokens=total(rows, "output_tokens"),
        by_agent=[
            dict(
                agent_id=a,
                **metrics([t for t in rows if t["agent_id"] == a], s["rounds"]),
            )
            for a in s["agent_ids"]
        ],
        trials=rows if detail else [],
        **metrics(rows, s["rounds"]),
    )
    return result


def artifact(db, store, tid):
    a = db("SELECT artifact_key FROM eval_artifacts WHERE trial_id=?", tid).fetchone()
    return store.get(a["artifact_key"]).decode() if a else ""


def detail(db, store, p, tid):
    t = db("SELECT * FROM eval_trials WHERE id=?", tid).fetchone()
    require(t, "trial_not_found", 404)
    run(db, p, t["run_id"])
    calls = defaultdict(list)
    for c in db("SELECT * FROM eval_model_calls WHERE trial_id=?", tid):
        calls[c["role"]].append(c)
    return {
        "trial": next(r for r in trials(db, t["run_id"]) if r["id"] == tid),
        "checks": json.loads(t["checks"] or "{}"),
        "evidence": json.loads(t["evidence"] or "{}"),
        "usage": [
            {"role": k, "calls": total(v, "calls"), "cost_usd": total(v, "cost_usd")}
            for k, v in calls.items()
        ],
        "trajectory": artifact(db, store, tid),
    }


def paired(left, right, *, by_agent=False, allow_missing=False):
    """Use the same scored task/attempt pairs on both sides, weighting each task equally."""

    def indexed(rows):
        index = {}
        for t in rows:
            key = (t["agent_id"] if by_agent else "", t["case_id"], t["attempt"])
            require(key not in index, "incompatible_trials", 409)
            index[key] = t
        return index

    a, b = indexed(left), indexed(right)
    require(allow_missing or a.keys() == b.keys(), "incompatible_trials", 409)
    rows = []
    groups = defaultdict(list)
    counts = {
        "baseline_only": 0,
        "candidate_only": 0,
        "both_passed": 0,
        "both_failed": 0,
    }
    for key in sorted(a.keys() | b.keys()):
        agent, cid, attempt = key
        row = {"case_id": cid, "attempt": attempt}
        for side, item in (("baseline", a.get(key, {})), ("candidate", b.get(key, {}))):
            row[side + "_trial_id"] = item.get("id")
            row[side + "_agent_id"] = item.get("agent_id")
            row[side + "_status"] = item.get("status")
            row[side + "_reason"] = item.get("reason")
        rows.append(row)
        l, r = row["baseline_status"], row["candidate_status"]
        if l not in ("pass", "fail") or r not in ("pass", "fail"):
            continue
        if l == r:
            counts["both_passed" if l == "pass" else "both_failed"] += 1
        else:
            counts["candidate_only" if r == "pass" else "baseline_only"] += 1
        groups[f"{agent}/{cid}" if by_agent else cid].append(
            (int(l == "pass"), int(r == "pass"))
        )

    deltas = {k: fmean(r - l for l, r in pairs) for k, pairs in groups.items()}
    count = sum(counts.values())

    def rate(side):
        return (
            fmean(fmean(p[side] for p in g) for g in groups.values())
            if groups
            else None
        )

    return {
        **counts,
        "pairs": rows,
        "paired": count,
        "excluded": len(rows) - count,
        "baseline_pass_at_1": rate(0),
        "candidate_pass_at_1": rate(1),
        "delta": fmean(deltas.values()) if groups else None,
        "regressions": [k for k, v in deltas.items() if v < 0],
        "improvements": [k for k, v in deltas.items() if v > 0],
        "warnings": ["unscored_pairs_excluded"] if len(rows) != count else [],
    }


def compare(db, p, body):
    require(
        not set(body)
        - {"baseline_id", "candidate_id", "baseline_agent_id", "candidate_agent_id"}
    )
    a, b = [run(db, p, body.get(k)) for k in ("baseline_id", "candidate_id")]
    require(a["status"] == b["status"] == "completed", "incomplete_run", 409)
    x, y = [json.loads(r["spec"]) for r in (a, b)]
    require(
        x.get("protocol_version", LEGACY_PROTOCOL)
        == y.get("protocol_version", LEGACY_PROTOCOL),
        "incompatible_protocol_version",
        409,
    )
    for k in (
        "suite_id",
        "version",
        "model",
        "profile",
        "rounds",
        "max_calls",
        "timeout_s",
        "price_id",
        "case_ids",
    ):
        require(x[k] == y[k], "incompatible_" + k, 409)

    def select(spec, side):
        agent = body.get(side + "_agent_id")
        if agent is None:
            return set(spec["agent_ids"])
        require(
            isinstance(agent, str) and agent in spec["agent_ids"],
            "incompatible_agents",
            409,
        )
        return {agent}

    left, right = select(x, "baseline"), select(y, "candidate")
    same = a["id"] == b["id"]
    single = len(left) == len(right) == 1
    require(
        (single and left != right) if same else (single or left == right),
        "incompatible_agents",
        409,
    )
    baseline = list(trials(db, a["id"]))
    candidate = baseline if same else trials(db, b["id"])
    result = paired(
        (t for t in baseline if t["agent_id"] in left),
        (t for t in candidate if t["agent_id"] in right),
        by_agent=not single,
        allow_missing=same and bool(x.get("retry_of")),
    )
    if left != right or any(
        x.get("versions", {}).get(k) != y.get("versions", {}).get(k) for k in left
    ):
        result["warnings"].append("different_agents")
    if x["concurrency"] != y["concurrency"]:
        result["warnings"].append("different_concurrency")
    return result


def export(db, store, r):
    spec = json.loads(r["spec"])
    rows = []
    atif = {}
    size = 0
    for t in trials(db, r["id"]):
        rows.append(
            dict(
                t,
                suite_id=r["suite_id"],
                suite_version=spec["version"],
                profile=spec["profile"],
                model=spec["model"],
                agent_version=spec.get("versions", {}).get(t["agent_id"]),
                protocol_version=spec.get("protocol_version", LEGACY_PROTOCOL),
                rounds=spec["rounds"],
                max_calls=spec["max_calls"],
                timeout_s=spec["timeout_s"],
                concurrency=spec["concurrency"],
                price_id=spec["price_id"],
            )
        )
        trajectory = artifact(db, store, t["id"])
        if trajectory:
            size += len(trajectory.encode())
            require(size < 5 * 1024 * 1024, "export_too_large", 413)
            atif[t["id"]] = json.loads(trajectory)
    buf = io.StringIO()
    writer = csv.DictWriter(buf, fieldnames=list(rows[0]))
    writer.writeheader()
    writer.writerows(rows)
    return {
        "csv": buf.getvalue(),
        "jsonl": "".join(encode(t) + "\n" for t in rows),
        "atif": encode(atif),
    }
