"""Resolve benchmark snapshots and agent versions on the server."""

import hashlib
import json
import os
import re
import subprocess
import time
from functools import lru_cache
from pathlib import Path

import isolation
from agistack import suite
from agistack.meter import PRICE_ID, PRICES
from isolation import runtime
from isolation.build import BUNDLE as BUNDLE_FILES

from .storage import MAX_OBJECT, uid

BUNDLE = Path(__file__).resolve().parents[2] / "target/agistack-eval"
INDUSTRY = {"terminal": "terminal-bench@2.1", "swe": "swebench-verified@1.0"}
INDUSTRY_KINDS = {*INDUSTRY, "bfcl", "tau"}
INDUSTRY_PROTOCOL = "industry-pair-v1"
LEGACY_PROTOCOL = "legacy-v1"
AGENTS = [
    {
        "id": "agistack",
        "name": "AGI Stack",
        "version": "0.2.0",
        "tools": ["read", "write", "edit", "eval_*"],
    },
    {
        "id": "pi",
        "name": "Pi",
        "version": isolation.PI_VERSION,
        "tools": ["read", "write", "edit"],
    },
]
REGRESSION = [c.id for c in suite.cases()]
SAFE = re.compile(r"[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,99}")
MAX_CALLS = 100
CONCURRENCY = 2


class Error(Exception):
    def __init__(self, code="invalid_request", status=400):
        self.code, self.status = code, status
        super().__init__(code)


def require(ok, code="invalid_request", status=400):
    if not ok:
        raise Error(code, status)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def encode(obj):
    return json.dumps(
        obj, sort_keys=True, ensure_ascii=False, allow_nan=False, separators=(",", ":")
    )


def bundle_path():
    return Path(os.environ.get("AGISTACK_EVAL_BUNDLE", BUNDLE)).resolve()


@lru_cache(maxsize=32)
def _hash_file(path, identity):
    # Host executables can be hundreds of MiB. Reuse only unchanged file contents.
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def _build_files(directory, names):
    files = {}
    for name in names:
        path = directory / name
        stat = path.stat()
        identity = (
            stat.st_dev,
            stat.st_ino,
            stat.st_size,
            stat.st_mtime_ns,
            stat.st_ctime_ns,
        )
        files[name] = _hash_file(path, identity)
    return files


def agent_versions(ids, kind):
    """Bind industry runs to the actual signed Host bundle or isolated Pi build."""
    versions = {a["id"]: a["version"] for a in AGENTS if a["id"] in ids}
    if kind not in INDUSTRY_KINDS:
        return versions
    for agent in versions:
        try:
            if agent == "agistack":
                parts = _build_files(bundle_path(), BUNDLE_FILES)
            else:
                parts = _build_files(
                    Path(isolation.__file__).parent, ("pi/agent.mjs", "pi_agent.py")
                )
                parts["image"] = runtime._image("pi")
        except (runtime.Stop, OSError, subprocess.SubprocessError):
            raise Error("agent_runtime_unavailable", 409) from None
        versions[agent] += "+sha256." + digest(encode(parts).encode())
    return versions


def industry_version(dataset, ids, tasks):
    files = hashlib.sha256()
    for name in ids:
        for path in sorted(tasks[name].rglob("*")):
            if path.is_symlink():
                raise ValueError("unexpected_benchmark_symlink")
            if path.is_file():
                files.update(
                    encode([name, str(path.relative_to(tasks[name]))]).encode()
                )
                with path.open("rb") as f:
                    files.update(hashlib.file_digest(f, "sha256").digest())
    return dataset + "-" + files.hexdigest()[:16]


def platform():
    from isolation.benchmark import harbor_cli
    from isolation.offline import installed, offline_image
    from isolation.pi_agent import available as pi_tools_available
    from isolation.prepare import SWE_TASKS, TERMINAL_TASKS

    from .benchmarks import bfcl, tau_cases

    pi_files = isolation.available("pi")
    pi_tools = pi_tools_available()
    agents = [a.copy() for a in AGENTS if a["id"] == "agistack" or pi_files or pi_tools]
    if pi_tools:
        agents[-1]["tools"] = [*(agents[-1]["tools"] if pi_files else []), "eval_*"]
    bundle = bundle_path()
    host = all((bundle / f).is_file() for f in BUNDLE_FILES)
    native = (["agistack"] if host else []) + (["pi"] if pi_files else [])
    isolated = (["agistack"] if isolation.available("agistack") else []) + (
        ["pi"] if pi_files else []
    )
    domain = (["agistack"] if host else []) + (["pi"] if pi_tools else [])
    suites = []

    def add(sid, name, kind, version, ids, count, compatible):
        available = len(ids) == count and bool(compatible)
        suites.append(
            {
                "id": sid,
                "name": name,
                "kind": kind,
                "version": version,
                "count": count,
                "profiles": ["adapted", "official"] if kind == "tau" else ["curated"],
                "agents": compatible,
                "owned": False,
                "status": "published" if available else "unavailable",
                "reason": None
                if available
                else "dataset_not_installed"
                if len(ids) != count
                else "agent_runtime_unavailable",
                "case_ids": ids,
            }
        )

    add("workspace", "AGI Stack Workspace", "workspace", "1", REGRESSION, 4, native)
    add(
        "regression",
        "AGI Stack Regression",
        "workspace",
        "1",
        REGRESSION + ["duration-fix", "orders-report"],
        6,
        isolated,
    )
    for kind, dataset in INDUSTRY.items():
        tasks = isolation.dataset_tasks(dataset)
        selected = TERMINAL_TASKS if kind == "terminal" else SWE_TASKS
        ids = [t for t in selected if t in tasks]
        images = {t: offline_image(tasks[t]) for t in ids}
        # Both agents must use the same task container and verifier. Legacy
        # Harbor file tasks keep their separate runtime capabilities.
        if any(images.values()):
            ready = installed({image for image in images.values() if image})
            ids = [t for t in ids if images[t] in ready]
            compatible = domain
        else:
            compatible = isolated if harbor_cli() else []
        title = {"terminal": "Terminal-Bench 2.1", "swe": "SWE-bench Verified"}[kind]
        version = industry_version(dataset, ids, tasks)
        add(
            kind,
            title,
            kind,
            version,
            ids,
            10,
            compatible,
        )
        if 0 < len(ids) < 10:
            add(
                kind + "-sample",
                title + " · sample",
                kind,
                version,
                ids,
                len(ids),
                compatible,
            )
    add(
        "bfcl",
        "BFCL V4 · Simple Python",
        "bfcl",
        "6ea57973c7",
        list(bfcl()),
        20,
        domain,
    )
    add("tau", "τ-bench 2.0 · text-v1 (en)", "tau", "2.0.0", tau_cases(), 15, domain)
    return agents, suites


def public(s):
    return {k: v for k, v in s.items() if k != "case_ids"}


def private(db, p, isolated):
    rows = db(
        """SELECT * FROM eval_suites WHERE tenant=? AND project=?
             AND (status='published' OR owner_id=? OR ?=1) ORDER BY created""",
        *p.scope,
        p.user,
        int(p.admin),
    )
    for row in rows:
        ids = [
            r["case_id"]
            for r in db(
                "SELECT case_id FROM eval_cases WHERE suite_id=? ORDER BY case_id",
                row["id"],
            )
        ]
        yield {
            "id": row["id"],
            "name": row["name"],
            "kind": row["kind"],
            "version": row["version"],
            "profiles": ["curated"],
            "status": row["status"],
            "reason": row["reason"],
            "agents": isolated,
            "owned": p.user == row["owner_id"],
            "case_ids": ids,
            "count": len(ids),
        }


def declarative(cases):
    require(isinstance(cases, list) and 0 < len(cases) <= 50)
    seen = set()
    for c in cases:
        require(
            isinstance(c, dict)
            and not set(c)
            - {
                "id",
                "prompt",
                "files",
                "expected_files",
                "expected_text",
                "expected_json",
                "required_reads",
                "forbid_writes",
            }
        )
        require(
            isinstance(c.get("id"), str)
            and SAFE.fullmatch(c["id"])
            and c["id"] not in seen
        )
        seen.add(c["id"])
        require(
            isinstance(c.get("prompt"), str)
            and c["prompt"].strip()
            and "\x00" not in c["prompt"]
            and len(c["prompt"].encode()) <= 16384
        )
        for k in ("files", "expected_files"):
            files = c.setdefault(k, {})
            require(isinstance(files, dict) and len(files) <= 20)
            for path, value in files.items():
                require(
                    SAFE.fullmatch(path)
                    and isinstance(value, str)
                    and len(value.encode()) <= 65536
                )
        reads = c.setdefault("required_reads", [])
        require(
            isinstance(reads, list)
            and all(isinstance(x, str) and x in c["files"] for x in reads)
        )
        require(
            type(c.setdefault("forbid_writes", False)) is bool
            and not (c["forbid_writes"] and c["expected_files"])
        )
        text, j = c.get("expected_text"), c.get("expected_json")
        require(
            text is None
            or isinstance(text, str)
            and text.strip()
            and len(text) <= 16384
        )
        require(j is None or isinstance(j, dict) and j and text is None)
        require(text or j or c["expected_files"] or reads or c["forbid_writes"])
    return cases


def create_suite(db, store, p, body, archive=None):
    name = body.get("name")
    require(isinstance(name, str) and 0 < len(name.strip()) <= 80)
    if archive is None:
        cases = declarative(body.get("cases"))
        raw = encode(cases).encode()
        require(len(raw) <= MAX_OBJECT, "suite_too_large", 413)
        kind, status, key = "declarative", "draft", None
    else:
        cases = [{"id": "harbor"}]
        raw = archive
        kind, status, key = "harbor", "validating", store.put(archive)
    sid = uid()
    db(
        """INSERT INTO eval_suites(id,tenant,project,owner_id,name,kind,version,status,archive_key,created)
          VALUES(?,?,?,?,?,?,?,?,?,?)""",
        sid,
        *p.scope,
        p.user,
        name.strip(),
        kind,
        digest(raw),
        status,
        key,
        time.time(),
    )
    for case in cases:
        db("INSERT INTO eval_cases VALUES(?,?,?)", sid, case["id"], encode(case))
    return sid


def plan(body, s, providers, agents):
    needed = {
        "request_id",
        "suite_id",
        "profile",
        "agent_ids",
        "model",
        "rounds",
        "concurrency",
        "max_calls",
        "timeout_s",
        "shared",
    }
    require(set(body) == needed)
    require(s["status"] == "published", "suite_not_available", 409)
    require(isinstance(body["request_id"], str) and SAFE.fullmatch(body["request_id"]))
    ids = body["agent_ids"]
    require(
        isinstance(ids, list)
        and ids
        and all(a in s["agents"] for a in ids)
        and len(set(ids)) == len(ids),
        "incompatible_agent",
    )
    require(body["profile"] in s["profiles"], "incompatible_profile")
    require(type(body["shared"]) is bool)
    for k, lo, hi in [
        ("rounds", 1, 10),
        ("concurrency", 1, CONCURRENCY),
        ("max_calls", 1, MAX_CALLS),
        ("timeout_s", 10, 3600),
    ]:
        require(type(body[k]) is int and lo <= body[k] <= hi, "invalid_" + k)
    require(isinstance(body["model"], str) and body["model"] in PRICES, "invalid_model")
    require(providers.get("deepseek"), "deepseek_not_configured", 422)
    if body["profile"] == "official":
        require(providers.get("openai"), "openai_not_configured", 422)
    return dict(
        body,
        diagnostics=os.getenv("AGISTACK_EVALS_DIAGNOSTICS") == "1",
        version=s["version"],
        price_id=PRICE_ID,
        kind=s["kind"],
        case_ids=s["case_ids"],
        protocol_version=INDUSTRY_PROTOCOL
        if s["kind"] in INDUSTRY_KINDS
        else "files-v1",
        versions=agent_versions([a["id"] for a in agents if a["id"] in ids], s["kind"]),
    )


def estimate(spec):
    n = len(spec["case_ids"]) * len(spec["agent_ids"]) * spec["rounds"]
    limit = n * spec["max_calls"]
    _, fresh, output = PRICES[spec["model"]]
    warnings = ["estimate_uses_1024_input_128_output_per_call"]
    if spec.get("diagnostics"):
        warnings.append("diagnostics_enabled")
    if spec["kind"] in {"terminal", "swe", "bfcl", "tau"}:
        warnings.append("subset_no_official_score")
    if spec["profile"] == "official":
        warnings.append("openai_price_unknown")
    return {
        "trials": n,
        "max_calls": limit,
        "cost_usd": None
        if spec["profile"] == "official"
        else round(limit * (1024 * fresh + 128 * output) / 1e6, 9),
        "warnings": warnings,
    }
