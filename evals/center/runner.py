"""One disposable worker per trial. Only a short-lived trial gateway token on stdin."""

import base64
import json
import sys
import time
from http.client import HTTPConnection
from pathlib import Path
from urllib.parse import urlsplit

import isolation
from agistack import suite
from agistack.host import TurnStopped, run_host
from agistack.meter import MAX_BYTES, serve
from agistack.trajectory import VERDICT, Recorder

from .catalog import INDUSTRY, REGRESSION, bundle_path, encode, industry_version


def cancelled():
    return Path("cancel").exists()


def relay(job):
    url = urlsplit(job["url"])

    def complete(body, role="agent"):
        if cancelled():
            raise RuntimeError("cancelled")
        if [t["function"]["name"] for t in body.get("tools") or []] == [VERDICT]:
            role = "supervisor"
        conn = HTTPConnection("127.0.0.1", url.port, timeout=100)
        try:
            conn.request(
                "POST",
                "/v1/chat/completions",
                encode(dict(body, eval_role=role, stream=False)).encode(),
                {"Authorization": "Bearer " + job["token"], "Content-Type": "application/json"},
            )
            response = conn.getresponse()
            if response.status != 200:
                raise RuntimeError("gateway_error")
            return json.loads(response.read(MAX_BYTES))
        finally:
            conn.close()

    return complete


def declarative(case, workspace, final, reads, requested):
    expected = case["expected_files"]
    protected = {k: v for k, v in case["files"].items() if k not in expected}
    checks = {
        "files": {p.name for p in workspace.iterdir()} == set(protected) | set(expected),
        "protected_inputs": all(suite._read(workspace / k) == v.encode() for k, v in protected.items()),
        "required_reads": set(case["required_reads"]) <= set(reads),
    }
    for k, v in expected.items():
        checks["file/" + k] = suite._read(workspace / k) == v.encode()
    if case["forbid_writes"]:
        checks["no_write_attempt"] = not set(requested) & {"write", "edit"}
    if case.get("expected_text"):
        checks["answer"] = final.strip() == case["expected_text"].strip()
    if case.get("expected_json"):
        try:
            obj = json.loads(final, object_pairs_hook=suite._unique_keys)
            for k, value in case["expected_json"].items():
                checks["json/" + k] = (
                    isinstance(obj, dict) and k in obj and encode(obj[k]) == encode(value)
                )
        except (ValueError, RecursionError):
            checks["valid_json"] = False
    return checks


def workspace(job, complete):
    cid = job["case_id"]
    spec = job["spec"]
    path = Path("workspace").resolve()
    builtin = (
        next((c for c in suite.cases() if c.id == cid), None) if spec["kind"] == "workspace" else None
    )
    if builtin:
        suite.prepare(builtin, path)
        prompt = builtin.prompt
    else:
        case = job["case"]
        path.mkdir()
        for name, value in case["files"].items():
            (path / name).write_bytes(value.encode())
        prompt = case["prompt"]
    common = {
        "workspace": path,
        "prompt": prompt,
        "model": spec["model"],
        "timeout_s": spec["timeout_s"],
        "cancelled": cancelled,
    }
    if job["agent_id"] == "pi" or spec["kind"] == "declarative":
        result = isolation.run_workspace(harness=job["agent_id"], **common, complete=complete)
        if result["status"] != "done":
            return {k: result.get(k) for k in ("status", "reason", "trajectory")}
        final = result["reply"]["final_text"]
        requested, reads = result["requested"], result["paths"]
        trace = result["trajectory"]
    else:
        rec = Recorder(spec["model"], complete, True)
        try:
            with serve(rec) as (url, token):
                reply = run_host(**common, bundle=bundle_path(), base_url=url, token=token)
        except (RuntimeError, TimeoutError) as exc:
            reason = rec.error or (
                exc.reason
                if isinstance(exc, TurnStopped)
                else "timeout"
                if isinstance(exc, TimeoutError)
                else "host_error"
            )
            status = (
                "fail"
                if reason in ("disallowed_tool", "invalid_tool_arguments", "disallowed_path", "timeout")
                or isinstance(exc, TurnStopped)
                else "infra"
            )
            return {
                "status": status,
                "reason": reason,
                "trajectory": rec.export(getattr(exc, "tool_calls", []), status, reason),
            }
        calls = reply["tool_calls"]
        requested = rec.requested
        if not rec.usage or rec.error or requested != [c["name"] for c in calls]:
            return {"status": "infra", "reason": rec.error or "incomplete_trajectory"}
        reads = [
            name
            for call, name in zip(calls, rec.paths)
            if call["name"] == "read" and call["is_error"] is False
        ]
        final = reply["final_text"]
        trace = rec.export(calls, "done", "completed")
    evidence = {"read_files": encode(reads), "tool_sequence": encode(requested)}
    if builtin:
        checks = suite.verify(builtin, path, final)
        checks["read_inputs"] = set(builtin.inputs) <= set(reads)
        if builtin.read_only:
            checks["no_write_attempt"] = not set(requested) & {"write", "edit"}
        if not checks.get("artifact", True):
            raw = suite._read(path / builtin.output)
            evidence.update(
                expected=encode(builtin.expected),
                actual=raw[:1024].decode(errors="replace") if raw else "[missing]",
            )
    else:
        checks = declarative(case, path, final, reads, requested)
    passed = all(checks.values())
    status, reason = ("pass", "verified") if passed else ("fail", "verification_failed")
    trace["extra"].update(status=status, reason=reason)
    return {
        "status": status,
        "reason": reason,
        "checks": checks,
        "evidence": evidence,
        "trajectory": trace,
    }


def execute(job):
    spec = job["spec"]
    if job["agent_id"] not in ("agistack", "pi"):
        return {"status": "infra", "reason": "unsupported_agent"}
    kind = spec["kind"]
    cid = job["case_id"]
    complete = relay(job)
    if kind == "declarative" or kind == "workspace" and cid in REGRESSION:
        return workspace(job, complete)
    if kind in ("bfcl", "tau"):
        from .domain import simulate

        return simulate(job, complete, cancelled)
    if kind == "harbor":
        task = base64.b64decode(job["archive"], validate=True)
    elif kind == "workspace":
        task = Path(__file__).resolve().parents[1] / "tasks" / cid
    else:
        tasks = isolation.dataset_tasks(INDUSTRY[kind])
        if industry_version(INDUSTRY[kind], spec["case_ids"], tasks) != spec["version"]:
            return {"status": "infra", "reason": "dataset_changed"}
        task = tasks[cid]
    result = isolation.run_task(
        task=task,
        harness=job["agent_id"],
        model=spec["model"],
        complete=complete,
        cancelled=cancelled,
        timeout_s=spec["timeout_s"],
    )
    if result.get("reward") is not None:
        result.update(
            checks={"reward": result["reward"] == 1},
            evidence={**result.get("evidence", {}), "reward": str(result["reward"])},
        )
    return result


def main():
    job = json.load(sys.stdin)
    start = time.monotonic()
    result = execute(job)
    result["elapsed_s"] = time.monotonic() - start
    Path("result.json").write_text(encode(result))


if __name__ == "__main__":
    main()
