"""Paired industry runs in a private, resumable local evaluation center."""

import argparse
import fcntl
import json
import os
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from . import catalog
from .catalog import INDUSTRY_PROTOCOL, encode
from .service import Center, refresh
from .storage import Store, active_bindings, uid
from .worker import Worker

# Includes every role (e.g. user simulation and grading).
BUDGETS = {
    "bfcl": (10, 300),
    "tau": (60, 1800),
    "terminal": (40, 1200),
    "swe": (40, 1200),
}
TENANT = "local"


def _save(path, content):
    staged = path.with_suffix(path.suffix + ".partial")
    staged.write_text(content)
    staged.replace(path)


def _restore(center, rid, key):
    """Resume only queued jobs under an exclusive local lock.

    Never replay a claim whose external effects or billing may be unknown.
    No tenant service uses this local recovery path.
    """
    with center.store.tx() as db:
        row = db("SELECT status FROM eval_runs WHERE id=?", rid).fetchone()
        if row["status"] not in {"queued", "running", "preparing", "verifying"}:
            return
        db(
            """UPDATE eval_trials SET status='infra',reason='worker_lost',lease=NULL,lease_until=NULL
              WHERE run_id=? AND status IN ('running','verifying')""",
            rid,
        )
        db(
            "UPDATE eval_runs SET coordinator=?,heartbeat=? WHERE id=?",
            center.id,
            time.time(),
            rid,
        )
        if refresh(db, rid) == "running":
            center.credentials[rid] = {"deepseek": key}


class BatchWorker(Worker):
    """Leave room for both active trials before claiming more paid work."""

    def __init__(self, center):
        super().__init__(center)
        self.lock = threading.Lock()
        self.pause = threading.Event()

    def claim(self):
        with self.lock:
            while True:
                if self.pause.is_set():
                    return None
                limit = int(os.getenv("AGISTACK_EVALS_DAILY_CALLS", "10000"))
                with self.store.tx(False) as db:
                    pending = db(
                        """SELECT r.spec FROM eval_runs r JOIN eval_trials t ON r.id=t.run_id
                                  WHERE t.status='queued' AND r.coordinator=? LIMIT 1""",
                        self.center.id,
                    ).fetchone()
                    if not pending:
                        return None
                    need = json.loads(pending["spec"])["max_calls"]
                    if need > limit:
                        raise ValueError("Daily quota cannot cover one trial")
                    for active in db(
                        """SELECT r.spec, t.id FROM eval_trials t JOIN eval_runs r ON r.id=t.run_id
                                        WHERE t.status IN ('running','verifying') AND r.tenant=?""",
                        TENANT,
                    ):
                        count = db(
                            "SELECT count(*) AS n FROM eval_model_calls WHERE trial_id=?",
                            active["id"],
                        ).fetchone()["n"]
                        need += max(0, json.loads(active["spec"])["max_calls"] - count)
                    window = db(
                        """SELECT count(*) AS n,min(created) AS first FROM eval_model_calls
                                  WHERE tenant=? AND state<>'imported' AND created>?""",
                        TENANT,
                        time.time() - 86400,
                    ).fetchone()
                if window["n"] + need <= limit:
                    return super().claim()
                if need > limit:
                    return None  # the active worker will drain remaining jobs
                delay = min(300, max(1, window["first"] + 86401 - time.time()))
                print("Waiting for rolling quota", round(delay), "s", flush=True)
                time.sleep(delay)

    def finish(self, claim, result):
        saved = super().finish(claim, result)
        if saved:
            if result["status"] == "infra" and (
                result["reason"].startswith("provider_http_")
                or result["reason"]
                in {"agent_runtime_unavailable", "agent_version_changed"}
            ):
                self.pause.set()
            print(
                claim["spec"]["kind"],
                claim["ordinal"],
                claim["agent_id"],
                claim["case_id"],
                claim["attempt"],
                result["status"],
                result["reason"],
                result["elapsed_s"],
                flush=True,
            )
        return saved


def _export(api, rid, directory, agents):
    directory.mkdir(exist_ok=True)
    result = api("/runs/" + rid)
    _save(directory / "summary.json", encode(result))
    exports = api(f"/runs/{rid}/export")
    for suffix in ("csv", "jsonl"):
        _save(directory / f"trials.{suffix}", exports[suffix])
    traces = json.loads(exports["atif"])
    for trial in result["trials"]:
        tid = trial["id"]
        detail = api("/trials/" + tid)
        record = {k: detail[k] for k in ("trial", "checks", "evidence", "usage")}
        record["trajectory"] = traces.get(tid)
        _save(directory / f"{tid}.json", encode(record))
    if len(agents) == 2 and result["status"] == "completed":
        comparison = api(
            "/comparisons",
            {
                "baseline_id": rid,
                "candidate_id": rid,
                "baseline_agent_id": agents[0],
                "candidate_agent_id": agents[1],
            },
        )
        _save(directory / "comparison.json", encode(comparison))
    return result


def run(
    suites,
    output,
    key,
    rounds=3,
    agents=None,
    *,
    resume=False,
    control_dir=None,
    workers=2,
):
    if workers not in (1, 2):
        raise ValueError("Use one or two local workers")
    if not key or not key.strip():
        raise ValueError("DEEPSEEK_API_KEY is required for a paid run")
    agents = agents or ["agistack"]
    state = control_dir or output / ".control"
    private_state = state.resolve().is_relative_to(output.resolve())
    if not resume and private_state:
        output.mkdir(mode=0o700, parents=True, exist_ok=False)
    if resume and not (state / "evals.db").is_file():
        raise ValueError("Missing local control store")
    state.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (state / "operator.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        center = Center(Store(state))
        worker = BatchWorker(center)
        path = output / "checkpoint.json"
        manifest = json.loads(path.read_text()) if resume else None
        recovering = set(manifest["requests"].values()) if resume else set()
        with center.store.tx(False) as db:
            # A different coordinator's stale heartbeat would otherwise cause
            # Worker.recover() to invalidate its remaining queued trials.
            pending = db(
                """SELECT DISTINCT r.request_id FROM eval_runs r
                   JOIN eval_trials t ON r.id=t.run_id WHERE r.tenant=?
                   AND t.status IN ('queued','running','verifying')""",
                TENANT,
            )
            if any(row["request_id"] not in recovering for row in pending):
                raise ValueError("Use --resume on the unfinished local batch first")
            active = active_bindings(db, TENANT).get("deepseek")
        if not resume and not private_state:
            output.mkdir(mode=0o700, parents=True, exist_ok=False)
        binding = active or uid()

        def api(path, body=None):
            return center.dispatch(
                {
                    "tenant_id": TENANT,
                    "project_id": "industry",
                    "user_id": "operator",
                    "role": "owner",
                    "method": "POST" if body is not None else "GET",
                    "path": path,
                    "body": body,
                },
                {"deepseek": key},
                {"deepseek": binding},
            )

        if not active:
            api(
                "/credentials/activate",
                {"provider": "deepseek", "binding": binding, "previous": None},
            )
        selection = {
            "agents": agents,
            "rounds": rounds,
            "suites": suites,
            "protocol": INDUSTRY_PROTOCOL,
            "versions": catalog.agent_versions(agents, suites[0]),
            "datasets": {
                s["id"]: s["version"] for s in center.builtin if s["id"] in suites
            },
            "binding": binding,
        }
        if resume:
            if selection != manifest["selection"]:
                raise ValueError("Run options, builds, binding or datasets changed")
        else:
            manifest = {"selection": selection, "requests": {s: uid() for s in suites}}
            _save(path, encode(manifest))

        requests = {}
        for name in suites:
            calls, seconds = BUDGETS[name]
            spec = {
                "request_id": manifest["requests"][name],
                "agent_ids": agents,
                "suite_id": name,
                "profile": "adapted" if name == "tau" else "curated",
                "model": "deepseek-flash",
                "rounds": rounds,
                "max_calls": calls,
                "timeout_s": seconds,
                "concurrency": 2,
                "shared": False,
            }
            estimate = api("/runs/estimate", spec)
            print(
                name,
                "trials",
                estimate["trials"],
                "max calls",
                estimate["max_calls"],
                flush=True,
            )
            requests[name] = spec

        def drain(_):
            while worker.tick():
                pass

        success = True
        for name, request in requests.items():
            rid = api("/runs", request)["id"]
            if resume:
                _restore(center, rid, key)
            # Fewer local workers may drain an existing queue on a smaller
            # machine. Keep the signed-off run configuration and quota intact.
            print(name, "local workers", workers, flush=True)
            with ThreadPoolExecutor(workers) as pool:
                list(pool.map(drain, range(workers)))
            result = _export(api, rid, output / name, agents)
            print(
                name,
                result["status"],
                result["passed"],
                "/",
                result["total"],
                flush=True,
            )
            if result["infra"] or result["finished"] != result["total"]:
                success = False
            if worker.pause.is_set() or any(
                t["reason"]
                in {
                    "provider_http_401",
                    "provider_http_402",
                    "provider_http_403",
                    "binding_changed",
                    "agent_version_changed",
                }
                for t in result["trials"]
            ):
                break
        return success


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output", required=True, type=Path, help="Private output directory"
    )
    parser.add_argument(
        "--control-dir", type=Path, help="Reuse local quota and history across batches"
    )
    parser.add_argument(
        "--suite", choices=BUDGETS, action="append", help="Repeat to select subsets"
    )
    parser.add_argument(
        "--agent", choices=["agistack", "pi"], action="append", help="Repeat for a pair"
    )
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=3)
    parser.add_argument(
        "--workers",
        type=int,
        choices=(1, 2),
        default=2,
        help="Local workers, independent of the run's concurrency ceiling (2)",
    )
    parser.add_argument(
        "--resume", action="store_true", help="Resume queued trials only"
    )
    parser.add_argument(
        "--execute", action="store_true", help="Send paid DeepSeek requests"
    )
    args = parser.parse_args()
    suites = list(dict.fromkeys(args.suite or BUDGETS))
    agents = list(dict.fromkeys(args.agent or ["agistack"]))
    if not args.execute:
        from .catalog import platform

        for item in platform()[1]:
            name = item["id"]
            if name in suites:
                count = len(item["case_ids"])
                missing = set(agents).difference(item["agents"])
                trials = count * len(agents) * args.rounds
                print(
                    name,
                    item["status"],
                    count,
                    "/",
                    item["count"],
                    "unavailable",
                    sorted(missing),
                    "trials",
                    trials,
                    "max calls",
                    trials * BUDGETS[name][0],
                )
        print("Dry run. Add --execute to make paid requests.")
        return
    os.environ.pop("AGISTACK_EVALS_DIAGNOSTICS", None)
    key = os.environ.pop("DEEPSEEK_API_KEY", "")
    if not run(
        suites,
        args.output,
        key,
        args.rounds,
        agents,
        resume=args.resume,
        control_dir=args.control_dir,
        workers=args.workers,
    ):
        raise SystemExit(
            "Some trials could not be scored. Results retained without automatic retries."
        )


if __name__ == "__main__":
    main()
