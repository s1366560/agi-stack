"""Authorization, validation and atomic run transitions behind the trusted Host port."""

import base64
import json
import re
import time

import isolation

from . import catalog, reports
from .catalog import CONCURRENCY, MAX_CALLS, PRICES, Error, encode, require
from .storage import MAX_OBJECT, active_bindings, uid


class Principal:
    def __init__(self, msg):
        self.scope = (msg["tenant_id"], msg["project_id"])
        self.user = msg["user_id"]
        self.role = msg["role"]
        self.admin = self.role in ("admin", "owner")
        require(
            all(isinstance(s, str) and s.strip() for s in (*self.scope, self.user))
            and self.role in ("viewer", "member", "admin", "owner", "superadmin"),
            "forbidden",
            403,
        )


def refresh(db, rid):
    r = db("SELECT status FROM eval_runs WHERE id=?", rid).fetchone()
    states = {
        t["status"]
        for t in db("SELECT DISTINCT status FROM eval_trials WHERE run_id=?", rid)
    }
    if states <= reports.FINISHED:
        if r["status"] == "cancelling" or "cancelled" in states:
            status = "cancelled"
        else:
            status = "infrastructure_error" if states == {"infra"} else "completed"
    elif r["status"] == "cancelling":
        status = "cancelling"
    elif "verifying" in states and "running" not in states:
        status = "verifying"
    else:
        status = "running"
    db("UPDATE eval_runs SET status=? WHERE id=?", status, rid)
    return status


def cancel(db, row):
    if row["status"] in reports.TERMINAL:
        return
    db("UPDATE eval_runs SET status='cancelling' WHERE id=?", row["id"])
    db(
        "UPDATE eval_trials SET status='cancelled',reason='cancelled' WHERE run_id=? AND status='queued'",
        row["id"],
    )
    refresh(db, row["id"])


class Center:
    def __init__(self, store):
        self.store = store
        self.id = uid()
        self.credentials = {}
        self.agents, self.builtin = catalog.platform()

    def suites(self, db, p):
        return [
            *self.builtin,
            *catalog.private(db, p, self.builtin[1]["agents"]),
        ]

    def find(self, db, p, sid):
        s = next((s for s in self.suites(db, p) if s["id"] == sid), None)
        require(s, "suite_not_found", 404)
        return s

    def dispatch(self, msg, providers, bindings=None):
        p = Principal(msg)
        method, path, body = msg["method"], msg["path"], msg.get("body")
        if method == "POST" and path != "/comparisons":
            require(p.role != "viewer", "forbidden", 403)
        require(method in ("GET", "POST") and isinstance(path, str))
        if body is None:
            body = {}
        require(isinstance(body, dict))
        archive = None
        if method == "POST" and path == "/suites/import":
            try:
                archive = base64.b64decode(body["archive"], validate=True)
                require(len(archive) <= MAX_OBJECT, "archive_too_large", 413)
                isolation.validate_upload(archive)
            except (KeyError, TypeError, ValueError):
                raise Error("invalid_harbor_archive", 422) from None
        with self.store.tx(
            method == "POST" and path not in ("/comparisons", "/runs/estimate")
        ) as db:
            if (
                self.store.dsn
                and method == "POST"
                and path != "/comparisons"
                and not (
                    path == "/credentials/activate" and body.get("binding") is None
                )
            ):
                active = db(
                    "SELECT status FROM tenants WHERE id=?", p.scope[0]
                ).fetchone()
                require(active and active["status"] == "active", "tenant_inactive", 403)
            if path in ("/runs", "/runs/estimate", "/catalog") or path.endswith(
                "/retry"
            ):
                current = active_bindings(db, p.scope[0])
                for provider in providers:
                    require(
                        current.get(provider)
                        and current[provider] == (bindings or {}).get(provider),
                        "binding_changed",
                        409,
                    )
            match method, path.split("/")[1:]:
                case "GET", ["credentials", "active"]:
                    return active_bindings(db, p.scope[0])
                case "POST", ["credentials", "activate"]:
                    return self.activate(db, p, body)
                case "GET", ["catalog"]:
                    return {
                        "agents": self.agents,
                        "models": [
                            {
                                "id": m,
                                "provider": "deepseek",
                                "configured": "deepseek" in providers,
                            }
                            for m in PRICES
                        ],
                        "suites": [catalog.public(s) for s in self.suites(db, p)],
                        "providers": sorted(providers),
                        "role": p.role,
                        "max_concurrency": CONCURRENCY,
                        "max_calls": MAX_CALLS,
                        "can_publish": p.role != "viewer",
                    }
                case "GET", ["runs"]:
                    rows = db(
                        """SELECT * FROM eval_runs WHERE tenant=? AND project=? AND (owner_id=? OR shared=1)
                             ORDER BY created DESC LIMIT 100""",
                        *p.scope,
                        p.user,
                    )
                    return {"runs": [reports.summary(db, p, r, False) for r in rows]}
                case "GET", ["runs", rid]:
                    return reports.summary(db, p, reports.run(db, p, rid))
                case "GET", ["runs", rid, "export"]:
                    return reports.export(db, self.store, reports.run(db, p, rid))
                case "GET", ["trials", tid]:
                    return reports.detail(db, self.store, p, tid)
                case "POST", ["comparisons"]:
                    return reports.compare(db, p, body)
                case "POST", ["suites"] | ["suites", "import"]:
                    sid = catalog.create_suite(db, self.store, p, body, archive)
                    return catalog.public(self.find(db, p, sid))
                case "POST", ["suites", sid, action] if action in ("publish", "revoke"):
                    return self.publish(db, p, sid, action)
                case "POST", ["runs"] | ["runs", "estimate"]:
                    s = self.find(db, p, body.get("suite_id"))
                    spec = catalog.plan(body, s, providers, self.agents)
                    if path == "/runs/estimate":
                        return catalog.estimate(spec)
                    return self.new(db, p, s, spec, providers)
                case "POST", ["runs", rid, action] if action in ("cancel", "retry"):
                    row = reports.run(db, p, rid)
                    require(row["owner_id"] == p.user or p.admin, "forbidden", 403)
                    if action == "cancel":
                        cancel(db, row)
                        return reports.summary(db, p, reports.run(db, p, rid))
                    require(row["status"] in reports.TERMINAL, "still_running", 409)
                    spec = json.loads(row["spec"])
                    s = self.find(db, p, row["suite_id"])
                    config = {
                        k: v
                        for k, v in spec.items()
                        if k
                        not in {
                            "case_ids",
                            "price_id",
                            "kind",
                            "version",
                            "versions",
                            "protocol_version",
                            "retry_of",
                            "diagnostics",
                            "bindings",
                        }
                    }
                    config.update(request_id=body.get("request_id"))
                    revised = catalog.plan(config, s, providers, self.agents)
                    for key in (
                        "version",
                        "versions",
                        "price_id",
                        "case_ids",
                        "protocol_version",
                    ):
                        require(spec.get(key) == revised[key], "version_changed", 409)
                    return self.new(db, p, s, dict(revised, retry_of=rid), providers)
                case _:
                    raise Error("unknown_route", 404)

    def activate(self, db, p, body):
        require(p.admin or p.role == "superadmin", "forbidden", 403)
        require(set(body) == {"provider", "previous", "binding"})
        provider, binding = body["provider"], body["binding"]
        require(provider in ("deepseek", "openai"))
        require(
            binding is None
            or isinstance(binding, str)
            and re.fullmatch("[0-9a-f]{32}", binding)
        )
        tenant = p.scope[0]
        current = active_bindings(db, tenant)
        require(current[provider] == body["previous"], "binding_changed", 409)
        if current[provider] != binding:
            db(
                """INSERT INTO eval_bindings(tenant,provider,binding,changed_by,changed_at)
                VALUES(?,?,?,?,?) ON CONFLICT(tenant,provider) DO UPDATE SET binding=excluded.binding,
                changed_by=excluded.changed_by,changed_at=excluded.changed_at""",
                tenant,
                provider,
                binding,
                p.user,
                time.time(),
            )
            for row in db(
                """SELECT * FROM eval_runs WHERE tenant=? AND status NOT IN
                       ('completed','cancelled','infrastructure_error')""",
                tenant,
            ):
                if (
                    provider == "deepseek"
                    or json.loads(row["spec"])["profile"] == "official"
                ):
                    cancel(db, row)
            current[provider] = binding
        return current

    def publish(self, db, p, sid, action):
        row = db(
            "SELECT * FROM eval_suites WHERE tenant=? AND project=? AND id=?",
            *p.scope,
            sid,
        ).fetchone()
        require(row, "suite_not_found", 404)
        require(
            row["owner_id"] == p.user
            or p.admin
            or (action == "revoke" and p.role == "superadmin"),
            "forbidden",
            403,
        )
        if action == "publish":
            require(row["status"] == "draft", "suite_not_ready", 409)
            state = "published"
        else:
            state = "revoked"
            for r in db("SELECT * FROM eval_runs WHERE suite_id=?", sid):
                cancel(db, r)
        db(
            "UPDATE eval_suites SET status=?,lease=NULL,lease_until=NULL WHERE id=?",
            state,
            sid,
        )
        db(
            "INSERT INTO eval_publications VALUES(?,?,?,?,?)",
            uid(),
            sid,
            p.user,
            action,
            time.time(),
        )
        if p.role == "superadmin" and p.user != row["owner_id"]:
            return {"status": state}
        return catalog.public(self.find(db, p, sid))

    def new(self, db, p, s, spec, providers):
        current = active_bindings(db, p.scope[0])
        spec["bindings"] = {
            k: v
            for k, v in current.items()
            if k == "deepseek" or spec["profile"] == "official"
        }
        existing = db(
            "SELECT * FROM eval_runs WHERE tenant=? AND project=? AND owner_id=? AND request_id=?",
            *p.scope,
            p.user,
            spec["request_id"],
        ).fetchone()
        if existing:
            require(json.loads(existing["spec"]) == spec, "idempotency_conflict", 409)
            return reports.summary(db, p, existing)
        if spec.get("retry_of"):
            jobs = [
                (t["case_id"], t["agent_id"], t["attempt"])
                for t in reports.trials(db, spec["retry_of"])
                if t["status"] in ("fail", "infra")
            ]
            require(jobs, "nothing_to_retry", 409)
        else:
            # Keep each pair adjacent and alternate the first agent across
            # both tasks and attempts, including for single-worker runs.
            agents = spec["agent_ids"]
            jobs = []
            for attempt in range(1, spec["rounds"] + 1):
                for index, cid in enumerate(spec["case_ids"]):
                    start = (attempt - 1 + index) % len(agents)
                    jobs.extend(
                        (cid, a, attempt) for a in agents[start:] + agents[:start]
                    )
        count = db(
            """SELECT COUNT(*) AS n FROM eval_trials t JOIN eval_runs r ON r.id=t.run_id
                     WHERE r.tenant=? AND t.status='queued'""",
            p.scope[0],
        ).fetchone()["n"]
        require(count + len(jobs) <= 2000, "queue_full", 429)
        rid = uid()
        now = time.time()
        db(
            """INSERT INTO eval_runs(id,tenant,project,owner_id,shared,request_id,spec,suite_id,suite_name,status,created,coordinator,heartbeat)
                VALUES(?,?,?,?,?,?,?,?,?,'queued',?,?,?)""",
            rid,
            *p.scope,
            p.user,
            int(spec["shared"]),
            spec["request_id"],
            encode(spec),
            s["id"],
            s["name"],
            now,
            self.id,
            now,
        )
        for n, (cid, a, i) in enumerate(jobs):
            db(
                "INSERT INTO eval_trials(id,run_id,ordinal,case_id,agent_id,attempt,status) VALUES(?,?,?,?,?,?,'queued')",
                uid(),
                rid,
                n,
                cid,
                a,
                i,
            )
        self.credentials[rid] = {
            k: v
            for k, v in providers.items()
            if k == "deepseek" or spec["profile"] == "official"
        }
        return reports.summary(db, p, reports.run(db, p, rid))
