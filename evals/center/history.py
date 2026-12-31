"""One-time private import of operator-owned AGI Stack pilot reports, without billable work."""

import argparse
import json
import os
import time
from pathlib import Path

from agistack import report, suite

from .catalog import REGRESSION, digest, encode, require
from .storage import Store, uid


def load(root):
    rows = []
    for folder in ("workspace", "harbor"):
        parent = (root / folder).resolve()
        samples = report.load(parent / "trials.jsonl")
        report.summarize(samples)
        for t in samples:
            require(t["status"] in {"pass", "fail", "infra"})
            path = (parent / t["trajectory"]).resolve()
            require(path.is_relative_to(parent) and path.stat().st_size <= 4 * 1024 * 1024)
            trajectory = json.loads(path.read_bytes())
            require(
                trajectory["schema_version"] == "ATIF-v1.8" and trajectory["extra"]["redacted"] is True
            )
            evidence = {}
            if (
                t["case_id"] == "reconcile"
                and t["status"] == "fail"
                and path.with_name("diagnostic.json").exists()
            ):
                info = json.loads(path.with_name("diagnostic.json").read_bytes())
                case = next(c for c in suite.cases() if c.id == "reconcile")
                evidence.update(expected=encode(case.expected), actual=encode(info["order_ids"]))
            rows.append((t, trajectory, evidence))
    ids = REGRESSION + ["duration-fix", "orders-report"]
    require(
        len(rows) == 18
        and {(t["case_id"], t["attempt"]) for t, _, _ in rows}
        == {(i, k) for i in ids for k in (1, 2, 3)}
    )
    first = rows[0][0]
    for key in ("model", "price_id", "max_calls"):
        require(all(t[key] == first[key] for t, _, _ in rows))
    return rows, {
        "model": first["model"],
        "price_id": first["price_id"],
        "max_calls": first["max_calls"],
        "timeout_s": first["timeout_s"],
        "rounds": 3,
        "concurrency": 1,
        "agent_ids": ["agistack"],
        "versions": {"agistack": "0.2.0"},
        "kind": "workspace",
        "case_ids": ids,
        "profile": "curated",
        "suite_id": "regression",
        "version": "pilot-harbor-2x",
        "shared": False,
    }


def import_pilot(store, root, tenant, project, user):
    rows, spec = load(root)
    now = time.time()
    request_id = "import-" + digest(encode([r[0] for r in rows]).encode())
    with store.tx() as db:
        row = db(
            "SELECT id FROM eval_runs WHERE request_id=? AND tenant=? AND project=? AND owner_id=?",
            request_id,
            tenant,
            project,
            user,
        ).fetchone()
        if row:
            return row["id"]
        rid = uid()
        db(
            """INSERT INTO eval_runs(id,tenant,project,owner_id,shared,request_id,spec,suite_id,suite_name,status,created,coordinator,heartbeat)
              VALUES(?,?,?,?,0,?,?,'regression','DeepSeek · 3 rounds (import)','completed',?,'import',?)""",
            rid,
            tenant,
            project,
            user,
            request_id,
            encode(dict(spec, request_id=request_id)),
            now,
            now,
        )
        for i, (t, trajectory, evidence) in enumerate(rows):
            tid = uid()
            db(
                """INSERT INTO eval_trials(id,run_id,ordinal,case_id,agent_id,attempt,status,reason,elapsed_s,checks,evidence)
               VALUES(?,?,?,?,'agistack',?,?,?,?,?,?)""",
                tid,
                rid,
                i,
                t["case_id"],
                t["attempt"],
                t["status"],
                t["reason"],
                t["elapsed_s"],
                encode(t.get("checks", {})),
                encode(evidence),
            )
            db(
                """INSERT INTO eval_model_calls(id,trial_id,tenant,role,model,created,calls,input_tokens,cached_tokens,
                output_tokens,cost_usd,state) VALUES(?,?,?,'historical',?,?,?,?,?,?,?,'imported')""",
                uid(),
                tid,
                tenant,
                t["model"],
                now,
                t["calls"],
                t["input_tokens"],
                t["cached_tokens"],
                t["output_tokens"],
                t["cost_usd"],
            )
            key = store.put(encode(trajectory).encode())
            db("INSERT INTO eval_artifacts VALUES(?,?,?)", tid, key, now + 30 * 86400)
    return rid


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--local-dir", type=Path)
    for field in ("tenant", "project", "user"):
        parser.add_argument("--" + field, required=True)
    args = parser.parse_args()
    store = (
        Store(args.local_dir)
        if args.local_dir
        else Store(
            Path("."), os.environ["AGISTACK_EVALS_DATABASE_URL"], os.environ["AGISTACK_EVALS_BUCKET"]
        )
    )
    print(import_pilot(store, args.root, args.tenant, args.project, args.user))
