"""Per-trial loopback bridge. Only the outer DeepSeek client holds a provider key."""

import hmac
import json
import secrets
import threading
import time
from contextlib import AbstractContextManager, contextmanager
from http.client import HTTPConnection, HTTPException
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener

# USD per million tokens, fixed peak tariff for reproducible comparisons.
# https://api-docs.deepseek.com/quick_start/pricing/ (2026-12-30)
PRICES = {"deepseek-flash": (0.006, 0.30, 1.20), "deepseek-v4-pro": (0.044, 1.32, 3.96)}
PRICE_ID = "deepseek-peak-2026-12-30"
COUNTERS = ("input_tokens", "cached_tokens", "output_tokens", "cost_usd")
MAX_BYTES = 2 * 1024 * 1024
MAX_TOKENS = 2048


def usage_metrics(model, reply):
    usage = reply.get("usage") or {}

    def count(value):
        return value if type(value) is int and value >= 0 else None

    inputs = count(usage.get("prompt_tokens"))
    outputs = count(usage.get("completion_tokens"))
    details = usage.get("prompt_tokens_details") or {}
    hits = count(usage.get("prompt_cache_hit_tokens", details.get("cached_tokens")))
    if hits is not None and inputs is not None and hits > inputs:
        hits = None
    cost = None
    if model in PRICES and None not in (inputs, hits, outputs):
        cached, fresh, output = PRICES[model]
        cost = round((cached * hits + fresh * (inputs - hits) + output * outputs) / 1e6, 12)
    return {
        "input_tokens": inputs,
        "cached_tokens": hits,
        "output_tokens": outputs,
        "cost_usd": cost,
    }


def totals(items):
    """A failed or unmetered call must not silently become a free call."""
    result = {"calls": len(items)}
    for field in COUNTERS:
        values = [item.get(field) for item in items]
        result[field] = None if None in values else round(sum(values), 12)
    return result


class _NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class _Budget(AbstractContextManager):
    price_id = None

    def __init__(self, model, max_calls):
        if not model or max_calls < 1:
            raise ValueError("Expected a model and positive budget")
        self.model = model
        self._closed = False
        self._max_calls = max_calls
        self._usage = []
        self._lock = threading.Lock()
        self._error = None

    def __exit__(self, *exc):
        self._closed = True

    def stats(self):
        return dict(
            model=self.model,
            price_id=self.price_id,
            max_calls=self._max_calls,
            **totals(self._usage),
        )

    def complete(self, body):
        with self._lock:
            if self._error:
                raise RuntimeError(self._error)
            if self._closed or body.get("model") != self.model:
                raise RuntimeError("model_mismatch")
            if len(self._usage) >= self._max_calls:
                raise RuntimeError("call_limit")
            payload = {
                key: body[key]
                for key in (
                    "model",
                    "messages",
                    "tools",
                    "tool_choice",
                    "response_format",
                    "temperature",
                    "top_p",
                    "stop",
                )
                if key in body
            }
            limit = body.get("max_tokens") or body.get("max_completion_tokens") or MAX_TOKENS
            payload.update(stream=False, max_tokens=min(limit, MAX_TOKENS))
            if payload.get("tools"):
                payload["parallel_tool_calls"] = False
            self._usage.append({})
            try:
                reply = self._post(payload)
                self._usage[-1] = usage_metrics(self.model if self.price_id else None, reply)
                if reply.get("model") != self.model:
                    raise RuntimeError("provider_model_mismatch")
                if not isinstance(reply["choices"][0]["message"], dict):
                    raise TypeError("provider_bad_reply")
                return reply
            except RuntimeError as exc:
                self._error = str(exc)
                raise
            except (KeyError, IndexError, TypeError, ValueError, AttributeError):
                self._error = "provider_bad_reply"
                raise RuntimeError(self._error) from None


class LocalMeter(_Budget):
    """Explicitly opt in to a keyless, loopback-only OpenAI-compatible endpoint."""

    def __init__(self, model, base_url, max_calls=10):
        super().__init__(model, max_calls)
        url = urlsplit(base_url)
        if (
            url.scheme != "http"
            or url.hostname not in ("127.0.0.1", "::1")
            or not url.port
            or url.username is not None
            or url.query
            or url.fragment
            or url.path.rstrip("/") not in ("", "/v1")
        ):
            raise ValueError("Expected a loopback HTTP URL with a port")
        self._url = url

    def _post(self, body):
        conn = HTTPConnection(self._url.hostname, self._url.port, timeout=120)
        try:
            conn.request(
                "POST",
                self._url.path.rstrip("/") + "/chat/completions",
                json.dumps(body).encode(),
                {"Content-Type": "application/json"},
            )
            response = conn.getresponse()
            if response.status != 200:
                raise RuntimeError(f"provider_http_{response.status}")
            return json.loads(response.read(MAX_BYTES))
        except (HTTPException, OSError):
            raise RuntimeError("provider_unavailable") from None
        finally:
            conn.close()


class Meter(_Budget):
    price_id = PRICE_ID

    def __init__(self, model, token_key, max_calls=10):
        super().__init__(model, max_calls)
        if model not in PRICES or not token_key or not token_key.strip():
            raise ValueError("Expected a supported model and DEEPSEEK_API_KEY")
        self._key = token_key.strip()

    def __exit__(self, *exc):
        super().__exit__(*exc)
        self._key = None

    def _post(self, body):
        body["thinking"] = {"type": "disabled"}
        payload = json.dumps(body, ensure_ascii=False).encode()
        if len(payload) > MAX_BYTES:
            raise RuntimeError("request_too_large")
        request = Request(
            "https://api.deepseek.com/chat/completions",
            payload,
            headers={
                "Authorization": "Bearer " + self._key,
                "Content-Type": "application/json",
            },
        )
        try:
            with build_opener(_NoRedirect).open(request, timeout=60) as response:
                return json.loads(response.read(MAX_BYTES))
        except HTTPError as exc:
            # Raw API errors may echo requests and authorization material.
            raise RuntimeError(f"provider_http_{exc.code}") from None
        except (HTTPException, OSError):
            raise RuntimeError("provider_unavailable") from None


def _sse(reply):
    """Replay the completed message as Chat Completions events for the Rust router."""
    choice = reply["choices"][0]
    delta = dict(choice["message"])
    if delta.get("tool_calls"):
        delta["tool_calls"] = [dict(call, index=i) for i, call in enumerate(delta["tool_calls"])]
    base = {
        "id": reply.get("id", "chatcmpl-eval"),
        "object": "chat.completion.chunk",
        "model": reply["model"],
        "created": reply.get("created", int(time.time())),
    }
    frames = [
        dict(base, choices=[{"index": 0, "delta": delta, "finish_reason": None}]),
        dict(base, choices=[{"index": 0, "delta": {}, "finish_reason": choice["finish_reason"]}]),
    ]
    if reply.get("usage"):
        frames.append(dict(base, choices=[], usage=reply["usage"]))
    return (
        b"".join(b"data: " + json.dumps(f).encode() + b"\n\n" for f in frames) + b"data: [DONE]\n\n"
    )


@contextmanager
def serve(callback):
    """One authenticated, single-threaded gateway per isolated host process."""
    token = secrets.token_urlsafe(32)

    class Handler(BaseHTTPRequestHandler):
        timeout = 5

        def log_message(self, *args):
            pass

        def do_POST(self):
            if self.path != "/v1/chat/completions":
                return self.send_error(404)
            auth = self.headers.get("Authorization", "").encode()
            if not hmac.compare_digest(auth, f"Bearer {token}".encode()):
                return self.send_error(401)
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not 0 < length <= MAX_BYTES:
                    return self.send_error(413)
                body = json.loads(self.rfile.read(length))
                reply = callback(body)
                stream = body.get("stream", False)
                data = _sse(reply) if stream else json.dumps(reply).encode()
            except (RuntimeError, ValueError, TypeError, OSError, KeyError, IndexError):
                return self.send_error(400, "Evaluation request failed")
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream" if stream else "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}/v1", token
        finally:
            server.shutdown()
            thread.join()
