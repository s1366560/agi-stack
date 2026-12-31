"""Short, transactional claims with fencing. No replay of ambiguous paid work."""

import base64
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import isolation
from agistack.meter import serve

from .catalog import (
    CONCURRENCY,
    INDUSTRY_KINDS,
    INDUSTRY_PROTOCOL,
    Error,
    agent_versions,
    bundle_path,
    digest,
    encode,
)
from .diagnostics import diagnose
from .gateway import Gateway
from .reports import TERMINAL
from .service import refresh
from .storage import STORAGE_ERRORS, uid

LEASE = 150
WORKER_ERRORS = STORAGE_ERRORS + (
    ValueError,
    TypeError,
    RuntimeError,
    KeyError,
    subprocess.SubprocessError,
)


def worker_result(directory, returncode, stopped, gateway_error):
    """Keep redacted partial evidence when a budget stops the model mid-turn."""
    reason = "timeout" if stopped else gateway_error
    path = directory / "result.json"
    if reason:
        status = "fail" if reason in {"call_limit", "timeout"} else "infra"
        result = {"status": status, "reason": reason}
        if not returncode and path.is_file():
            partial = json.loads(path.read_text())
            if partial.get("evidence"):
                result["evidence"] = partial["evidence"]
            trace = partial.get("trajectory")
            if trace and trace.get("extra", {}).get("redacted") is True:
                trace["extra"].update(status=status, reason=reason)
                result["trajectory"] = trace
        return result
    if returncode:
        return {"status": "infra", "reason": "worker_error"}
    return json.loads(path.read_text())


class Worker:
    def __init__(self, center):
        self.center = center
        self.store = center.store

    def recover(self, db, now):
        db(
            "UPDATE eval_runs SET heartbeat=? WHERE coordinator=? AND status='queued'",
            now,
            self.center.id,
        )
        expired = db(
            """SELECT DISTINCT t.run_id FROM eval_trials t JOIN eval_runs r ON r.id=t.run_id WHERE
                  (t.status IN ('running','verifying') AND t.lease_until<?) OR
                  (t.status='queued' AND r.heartbeat<? AND r.coordinator<>?)""",
            now,
            now - LEASE,
            self.center.id,
        ).fetchall()
        for r in expired:
            rid = r["run_id"]
            db(
                """UPDATE eval_trials SET status='infra',reason='worker_lost',lease=NULL,lease_until=NULL
                  WHERE run_id=? AND status IN ('running','verifying') AND lease_until<?""",
                rid,
                now,
            )
            db(
                """UPDATE eval_trials SET status='infra',reason='binding_lost' WHERE run_id=? AND status='queued'
                  AND run_id IN (SELECT id FROM eval_runs WHERE heartbeat<? AND coordinator<>?)""",
                rid,
                now - LEASE,
                self.center.id,
            )
            refresh(db, rid)
        db(
            "UPDATE eval_suites SET status='rejected',reason='validation_interrupted',lease=NULL WHERE status='validating' AND lease_until<?",
            now,
        )
        for rid in list(self.center.credentials):
            row = db("SELECT status FROM eval_runs WHERE id=?", rid).fetchone()
            if not row or row["status"] in TERMINAL:
                self.center.credentials.pop(rid, None)

    def claim(self):
        with self.store.tx() as db:
            now = time.time()
            self.recover(db, now)
            active = {}
            tenants = {}
            for t in db("""SELECT r.tenant,r.id FROM eval_runs r JOIN eval_trials t ON t.run_id=r.id
                       WHERE t.status IN ('running','verifying')"""):
                active[t["id"]] = active.get(t["id"], 0) + 1
                tenants[t["tenant"]] = tenants.get(t["tenant"], 0) + 1
            for row in db(
                "SELECT tenant FROM eval_suites WHERE status='validating' AND lease IS NOT NULL"
            ):
                tenants[row["tenant"]] = tenants.get(row["tenant"], 0) + 1
            for r in db(
                """SELECT * FROM eval_runs WHERE coordinator=? AND status IN ('queued','running','verifying','preparing')
                         AND EXISTS(SELECT 1 FROM eval_trials WHERE run_id=eval_runs.id AND status='queued') ORDER BY created""",
                self.center.id,
            ):
                spec = json.loads(r["spec"])
                if (
                    active.get(r["id"], 0) >= spec["concurrency"]
                    or tenants.get(r["tenant"], 0) >= CONCURRENCY
                ):
                    continue
                row = db(
                    "SELECT * FROM eval_trials WHERE run_id=? AND status='queued' ORDER BY ordinal LIMIT 1",
                    r["id"],
                ).fetchone()
                lease = uid()
                db(
                    "UPDATE eval_trials SET status='running',lease=?,lease_until=? WHERE id=?",
                    lease,
                    now + LEASE,
                    row["id"],
                )
                db(
                    "UPDATE eval_runs SET status='running',heartbeat=? WHERE id=?",
                    now,
                    r["id"],
                )
                c = dict(row)
                c.update(
                    lease=lease, tenant=r["tenant"], owner_id=r["owner_id"], spec=spec
                )
                return c
            for s in db(
                "SELECT * FROM eval_suites WHERE status='validating' AND lease IS NULL ORDER BY created"
            ):
                if tenants.get(s["tenant"], 0) >= CONCURRENCY:
                    continue
                lease = uid()
                db(
                    "UPDATE eval_suites SET lease=?,lease_until=? WHERE id=?",
                    lease,
                    now + 300,
                    s["id"],
                )
                return dict(s, lease=lease)
        return None

    def cancelled(self, c):
        with self.store.tx(False) as db:
            if "archive_key" in c:
                return not db(
                    "SELECT id FROM eval_suites WHERE id=? AND lease=? AND status='validating'",
                    c["id"],
                    c["lease"],
                ).fetchone()
            return not db(
                """SELECT t.id FROM eval_trials t JOIN eval_runs r ON t.run_id=r.id
                    WHERE t.id=? AND t.lease=? AND t.lease_until>? AND r.status<>'cancelling'""",
                c["id"],
                c["lease"],
                time.time(),
            ).fetchone()

    def heartbeat(self, c):
        now = time.time()
        with self.store.tx() as db:
            db(
                "UPDATE eval_runs SET heartbeat=? WHERE coordinator=? AND status IN ('queued','running','verifying')",
                now,
                self.center.id,
            )
            db(
                "UPDATE eval_trials SET lease_until=? WHERE id=? AND lease=? AND lease_until>?",
                now + LEASE,
                c["id"],
                c["lease"],
                now,
            )

    def validate(self, c):
        try:
            data = self.store.get(c["archive_key"])
            if digest(data) != c["version"]:
                raise ValueError()
            r = isolation.dry_run(data, cancelled=lambda: self.cancelled(c))
            passed = r["status"] == "pass" and r["oracle"] == 1 and r["nop"] == 0
            state, reason = ("draft", None) if passed else ("rejected", r["reason"])
        except WORKER_ERRORS:
            state, reason = "rejected", "validation_error"
        with self.store.tx() as db:
            db(
                "UPDATE eval_suites SET status=?,reason=?,lease=NULL,lease_until=NULL WHERE id=? AND lease=? AND lease_until>?",
                state,
                reason,
                c["id"],
                c["lease"],
                time.time(),
            )

    def finish(self, c, result):
        payload = result.get("trajectory")
        key = self.store.put(encode(payload).encode()) if payload else None
        with self.store.tx() as db:
            rid = c["run_id"]
            row = db("SELECT status FROM eval_runs WHERE id=?", rid).fetchone()
            status, reason = result["status"], result["reason"]
            if row and row["status"] == "cancelling":
                status = reason = "cancelled"
            changed = db(
                """UPDATE eval_trials SET status=?,reason=?,checks=?,evidence=?,elapsed_s=?,lease=NULL,lease_until=NULL
                        WHERE id=? AND lease=? AND lease_until>? AND status IN ('running','verifying')""",
                status,
                reason,
                encode(result.get("checks", {})),
                encode(result.get("evidence", {})),
                result.get("elapsed_s"),
                c["id"],
                c["lease"],
                time.time(),
            ).rowcount
            if changed:
                if status == "infra" and reason in {
                    "token_quota_exceeded",
                    "daily_quota_exceeded",
                    "tenant_inactive",
                    "provider_http_401",
                    "provider_http_402",
                    "binding_changed",
                }:
                    db(
                        """UPDATE eval_trials SET status='infra',reason=?
                       WHERE run_id=? AND status='queued'""",
                        reason,
                        rid,
                    )
                if key:
                    db(
                        "INSERT INTO eval_artifacts VALUES(?,?,?)",
                        c["id"],
                        key,
                        time.time() + 30 * 86400,
                    )
                if refresh(db, rid) in TERMINAL:
                    self.center.credentials.pop(rid, None)
                return True
        if key:
            self.store.delete(key)
        return False

    def payload(self, c):
        data = {k: c[k] for k in ("case_id", "agent_id", "attempt")}
        data["spec"] = {
            k: v for k, v in c["spec"].items() if k not in ("bindings", "request_id")
        }
        spec = c["spec"]
        with self.store.tx(False) as db:
            if spec["kind"] == "harbor":
                row = db(
                    "SELECT archive_key FROM eval_suites WHERE id=? AND status='published'",
                    spec["suite_id"],
                ).fetchone()
                raw = self.store.get(row["archive_key"])
                if digest(raw) != spec["version"]:
                    raise ValueError()
                data["archive"] = base64.b64encode(raw).decode()
            if spec["kind"] == "declarative":
                row = db(
                    "SELECT definition FROM eval_cases WHERE suite_id=? AND case_id=?",
                    spec["suite_id"],
                    c["case_id"],
                ).fetchone()
                data["case"] = json.loads(row["definition"])
        return data

    def execute(self, c):
        industry = c["spec"]["kind"] in INDUSTRY_KINDS
        if industry:
            agent = c["agent_id"]
            try:
                current = agent_versions([agent], c["spec"]["kind"])
            except Error:
                return {"status": "infra", "reason": "agent_runtime_unavailable"}
            if (
                agent not in current
                or current[agent] != c["spec"]["versions"].get(agent)
                or c["spec"].get("protocol_version") != INDUSTRY_PROTOCOL
            ):
                return {"status": "infra", "reason": "agent_version_changed"}
        gw = Gateway(self.center, c)

        def callback(body):
            return gw.complete(body, body.pop("eval_role", "agent"))

        job = self.payload(c)
        env = {
            k: os.environ[k]
            for k in (
                "PATH",
                "TAU2_DATA_DIR",
                "AGISTACK_EVAL_DATASETS",
                "AGISTACK_HEADLESS_WASM_CACHE",
                "AGISTACK_EVAL_HARBOR_BIN",
                "DOCKER_HOST",
            )
            if k in os.environ
        }
        env.update(
            PYTHONPATH=str(Path(__file__).resolve().parents[1]),
            AGISTACK_EVAL_BUNDLE=str(bundle_path()),
            LITELLM_LOCAL_MODEL_COST_MAP="True",
            LITELLM_TELEMETRY="False",
            OPENBLAS_NUM_THREADS="1",
            OMP_NUM_THREADS="1",
            TOKIO_WORKER_THREADS="2",
            RAYON_NUM_THREADS="1",
        )
        deadline = gw.deadline
        with (
            tempfile.TemporaryDirectory(prefix="evaluation-") as tmp,
            serve(callback) as (url, token),
        ):
            env.update(HOME=tmp, TMPDIR=tmp)
            directory = Path(tmp)
            job.update(url=url, token=token)
            last = 0
            stop = None
            with subprocess.Popen(
                [sys.executable, "-B", "-m", "center.runner"],
                cwd=tmp,
                env=env,
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            ) as process:
                try:
                    process.stdin.write(encode(job).encode())
                    process.stdin.close()
                    while process.poll() is None:
                        now = time.monotonic()
                        if now - last > 10:
                            self.heartbeat(c)
                            last = now
                        if stop is None and (now >= deadline or self.cancelled(c)):
                            stop = now
                            (directory / "cancel").touch()
                        if stop and now - stop > 100:
                            process.kill()
                            break
                        time.sleep(0.25)
                finally:
                    if process.poll() is None:
                        process.kill()
            result = worker_result(directory, process.returncode, stop, gw.error)
            if industry:
                gw.observations.attach(result, c)
            if stop or gw.error or process.returncode:
                return result
            if c["spec"].get("diagnostics") and time.monotonic() < deadline:
                # A failed explanation must never erase the verified outcome.
                try:
                    diagnose(gw, result)
                except WORKER_ERRORS:
                    result.setdefault("evidence", {})["diagnostic_status"] = (
                        "unavailable"
                    )
            return result

    def tick(self):
        c = self.claim()
        if not c:
            return False
        if "archive_key" in c:
            self.validate(c)
        else:
            start = time.monotonic()
            try:
                result = self.execute(c)
            except WORKER_ERRORS:
                result = {"status": "infra", "reason": "worker_error"}
            result["elapsed_s"] = round(time.monotonic() - start, 3)
            with self.store.tx() as db:
                if db(
                    "UPDATE eval_trials SET status='verifying' WHERE id=? AND lease=?",
                    c["id"],
                    c["lease"],
                ).rowcount:
                    refresh(db, c["run_id"])
            self.finish(c, result)
        return True
