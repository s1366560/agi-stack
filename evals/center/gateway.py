"""Provider credentials terminate here, outside the trial and verifier processes."""

import json
import os
import time
from http.client import HTTPException
from urllib.error import HTTPError
from urllib.request import Request, build_opener

from agistack.meter import MAX_BYTES, MAX_TOKENS, Meter, _NoRedirect, usage_metrics

from .catalog import encode
from .observations import Observations
from .storage import active_bindings, uid

MONTH = 30 * 86400
DIM = "monthly_model_tokens"
OFFICIAL = {"gpt-5.5", "gpt-5.4-mini-2026-03-17"}


def reserve(db, claim, call_id, amount):
    """Use the same tenant lock, quota, units and window as PgQuotaLedger."""
    now = int(time.time() * 1000)
    tenant = claim["tenant"]
    db("SELECT pg_advisory_xact_lock(hashtext(?))", tenant)
    row = db(
        """SELECT t.status,p.limits_json,p.enforcement_mode FROM tenants t LEFT JOIN tenant_quota_policies p
            ON p.tenant_id=t.id WHERE t.id=?""",
        tenant,
    ).fetchone()
    if not row or row["status"] != "active":
        raise RuntimeError("tenant_inactive")
    limit = (row["limits_json"] or {}).get("max_monthly_model_tokens")
    if limit is not None and row["enforcement_mode"] == "enforce":
        used = db(
            """SELECT COALESCE(SUM(delta),0) AS n FROM usage_ledger_events
                   WHERE tenant_id=? AND dimension=? AND recorded_at_ms>=?""",
            tenant,
            DIM,
            now - MONTH * 1000,
        ).fetchone()["n"]
        held = db(
            """SELECT COALESCE(SUM(amount),0) AS n FROM quota_reservations
                WHERE tenant_id=? AND dimension=? AND state='active' AND lease_expires_at_ms>?""",
            tenant,
            DIM,
            now,
        ).fetchone()["n"]
        if used + held + amount > limit:
            raise RuntimeError("token_quota_exceeded")
    db(
        """INSERT INTO quota_reservations(reservation_id,tenant_id,dimension,amount,resource_ref,idempotency_key,state,
          lease_expires_at_ms,created_at_ms,updated_at_ms) VALUES(?,?,?,?,?,?,'active',?,?,?)""",
        call_id,
        tenant,
        DIM,
        amount,
        claim["id"],
        call_id,
        now + 180000,
        now,
        now,
    )


def settle(db, c, call_id, model, data):
    now = int(time.time() * 1000)
    tenant = c["tenant"]
    db("SELECT pg_advisory_xact_lock(hashtext(?))", tenant)
    if data.get("input_tokens") is None or data.get("output_tokens") is None:
        # Keep the hold until expiry. An ambiguous request must never be replayed.
        return
    count = data["input_tokens"] + data["output_tokens"]
    provider = "openai" if model in OFFICIAL else "deepseek"
    result = db(
        """INSERT INTO usage_ledger_events(event_id,tenant_id,user_id,session_id,dimension,delta,unit,
                provider_id,model_id,resource_ref,idempotency_key,recorded_at_ms)
                VALUES(?,?,?,NULL,?,?,'tokens',?,?,?,?,?) ON CONFLICT(idempotency_key) DO NOTHING""",
        call_id,
        tenant,
        c["owner_id"],
        DIM,
        count,
        provider,
        model,
        c["id"],
        call_id,
        now,
    )
    if result.rowcount:
        db(
            """INSERT INTO usage_rollups_hourly(tenant_id,dimension,bucket_start_ms,total_delta,updated_at_ms)
              VALUES(?,?,?,?,?) ON CONFLICT(tenant_id,dimension,bucket_start_ms) DO UPDATE SET
              total_delta=usage_rollups_hourly.total_delta+excluded.total_delta,updated_at_ms=excluded.updated_at_ms""",
            tenant,
            DIM,
            now - now % 3600000,
            count,
            now,
        )
    db(
        "UPDATE quota_reservations SET state='committed',updated_at_ms=? WHERE reservation_id=?",
        now,
        call_id,
    )


def official(key, body):
    payload = {
        k: body[k]
        for k in ("model", "messages", "tools", "tool_choice", "response_format")
        if body.get(k)
    }
    payload.update(reasoning_effort="low", max_completion_tokens=8192, stream=False)
    request = Request(
        "https://api.openai.com/v1/chat/completions",
        encode(payload).encode(),
        headers={"Content-Type": "application/json", "Authorization": "Bearer " + key},
    )
    try:
        with build_opener(_NoRedirect).open(request, timeout=90) as resp:
            return json.loads(resp.read(MAX_BYTES))
    except HTTPError as exc:
        raise RuntimeError(f"provider_http_{exc.code}") from None
    except (HTTPException, OSError, ValueError):
        raise RuntimeError("provider_unavailable") from None


class Gateway:
    def __init__(self, center, claim):
        self.center = center
        self.c = claim
        self.error = None
        self.deadline = time.monotonic() + claim["spec"]["timeout_s"]
        self.observations = Observations()

    def begin(self, model, role, body, output_limit):
        c = self.c
        cid = "eval_" + uid()
        with self.center.store.tx() as db:
            active = db(
                """SELECT t.id FROM eval_trials t JOIN eval_runs r ON r.id=t.run_id
                      WHERE t.id=? AND t.lease=? AND t.lease_until>? AND t.status='running'
                      AND r.status IN ('running','preparing','verifying')""",
                c["id"],
                c["lease"],
                time.time(),
            ).fetchone()
            if not active:
                raise RuntimeError("lease_lost")
            provider = "openai" if model in OFFICIAL else "deepseek"
            current = active_bindings(db, c["tenant"])
            if not current[provider] or current[provider] != c["spec"].get(
                "bindings", {}
            ).get(provider):
                raise RuntimeError("binding_changed")
            n = db(
                "SELECT COUNT(*) AS n FROM eval_model_calls WHERE trial_id=?", c["id"]
            ).fetchone()["n"]
            if n >= c["spec"]["max_calls"]:
                raise RuntimeError("call_limit")
            # Count every role in the same transaction as the reservation.
            # Do not put transient limits in session history or simulator input.
            if role == "agent" and c["spec"]["kind"] in {
                "terminal",
                "swe",
                "tau",
                "bfcl",
            }:
                limit = c["spec"]["max_calls"]
                seconds = max(0, int(self.deadline - time.monotonic()))
                note = (
                    f"Trial budget: {limit - n} of {limit} model requests left including this one "
                    f"(shared across roles), {seconds} seconds remaining. "
                    f"Response limit: {output_limit} tokens."
                )
                body = {
                    **body,
                    "messages": [
                        *body["messages"],
                        {"role": "system", "content": note},
                    ],
                }
            size = len(encode(body).encode())
            if size > MAX_BYTES:
                raise RuntimeError("request_too_large")
            daily = db(
                "SELECT COUNT(*) AS n FROM eval_model_calls WHERE tenant=? AND created>? AND state<>'imported'",
                c["tenant"],
                time.time() - 86400,
            ).fetchone()["n"]
            if daily >= int(os.environ.get("AGISTACK_EVALS_DAILY_CALLS", "10000")):
                raise RuntimeError("daily_quota_exceeded")
            if self.center.store.dsn:
                reserve(db, c, cid, size + output_limit + 256)
            db(
                """INSERT INTO eval_model_calls(id,trial_id,tenant,role,model,created,state)
                  VALUES(?,?,?,?,?,?,'pending')""",
                cid,
                c["id"],
                c["tenant"],
                role,
                model,
                time.time(),
            )
        return cid, body

    def complete(self, body, role="agent"):
        if self.error:
            raise RuntimeError(self.error)
        spec = self.c["spec"]
        if role == "diagnostic" and not spec.get("diagnostics"):
            raise RuntimeError("role_denied")
        if role != "diagnostic" and role not in (
            {"agent", "supervisor", "simulator", "judge", "assertion"}
            if spec["kind"] == "tau"
            else {"agent", "supervisor"}
        ):
            raise RuntimeError("role_denied")
        use_official = spec["profile"] == "official" and role in {
            "simulator",
            "assertion",
            "judge",
        }
        model = (
            ("gpt-5.4-mini-2026-03-17" if role == "assertion" else "gpt-5.5")
            if use_official
            else spec["model"]
        )
        if body.get("model") != model:
            raise RuntimeError("model_mismatch")
        size = len(encode(body).encode())
        if size > MAX_BYTES:
            raise RuntimeError("request_too_large")
        keys = self.center.credentials.get(self.c["run_id"], {})
        key = keys.get("openai" if use_official else "deepseek")
        if not key:
            raise RuntimeError("binding_unavailable")
        try:
            cid, body = self.begin(
                model, role, body, 8192 if use_official else MAX_TOKENS
            )
        except RuntimeError as exc:
            self.error = str(exc)
            raise
        data = {}
        try:
            if use_official:
                reply = official(key, body)
            else:
                with Meter(model, key, max_calls=1) as client:
                    reply = client.complete(body)
            data = usage_metrics(model, reply)
            if not isinstance(reply["choices"][0]["message"], dict):
                raise TypeError("provider_bad_reply")
            if spec["kind"] in {"bfcl", "tau", "terminal", "swe"}:
                self.observations.add(role, body, reply["choices"][0])
            return reply
        except RuntimeError as exc:
            self.error = str(exc)
            raise
        except (TypeError, KeyError, IndexError, ValueError, AttributeError):
            self.error = "provider_bad_reply"
            raise RuntimeError(self.error) from None
        finally:
            with self.center.store.tx() as db:
                db(
                    """UPDATE eval_model_calls SET state=?,input_tokens=?,cached_tokens=?,output_tokens=?,cost_usd=?
                      WHERE id=? AND state='pending'""",
                    "error" if self.error else "done",
                    data.get("input_tokens"),
                    data.get("cached_tokens"),
                    data.get("output_tokens"),
                    data.get("cost_usd"),
                    cid,
                )
                if self.center.store.dsn:
                    settle(db, self.c, cid, model, data)
