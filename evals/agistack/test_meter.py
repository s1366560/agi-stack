import json
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from .meter import LocalMeter, Meter, serve, usage_metrics


class MeterTests(unittest.TestCase):
    def test_cache_pricing_and_missing_usage(self):
        response = {
            "usage": {"prompt_tokens": 100, "prompt_cache_hit_tokens": 80, "completion_tokens": 10}
        }
        result = usage_metrics("deepseek-flash", response)
        self.assertAlmostEqual(result["cost_usd"], (80 * 0.006 + 20 * 0.3 + 10 * 1.2) / 1e6)
        del response["usage"]["prompt_cache_hit_tokens"]
        self.assertIsNone(usage_metrics("deepseek-flash", response)["cost_usd"])
        self.assertIsNone(usage_metrics("deepseek-flash", {})["input_tokens"])

    def test_budget_and_model_enforced_before_payment(self):
        with (
            Meter("deepseek-flash", "dummy", max_calls=1) as meter,
            patch.object(
                meter,
                "_post",
                return_value={"model": meter.model, "choices": [{"message": {"content": "ok"}}]},
            ) as upstream,
        ):
            with self.assertRaises(RuntimeError):
                meter.complete({"model": "other", "messages": []})
            meter.complete({"model": meter.model, "messages": [], "max_tokens": 99999})
            with self.assertRaises(RuntimeError):
                meter.complete({"model": meter.model, "messages": []})
            upstream.assert_called_once()
            self.assertFalse(upstream.call_args.args[0]["stream"])
            self.assertEqual(upstream.call_args.args[0]["max_tokens"], 2048)
            self.assertEqual(meter.stats()["calls"], 1)
            self.assertIsNone(meter.stats()["cost_usd"])

    def test_local_mode_requires_loopback_and_never_attaches_a_price(self):
        for url in (
            "https://api.deepseek.com",
            "http://127.0.0.1:9000@external:80",
            "http://localhost:8000",
            "http://127.0.0.1:8080/v1?redirect=x",
        ):
            with self.assertRaises(ValueError):
                LocalMeter("local", url)
        with LocalMeter("deepseek-flash", "http://127.0.0.1:8080/v1") as meter:
            reply = {
                "model": meter.model,
                "choices": [{"message": {"content": "ok"}}],
                "usage": {
                    "prompt_tokens": 15,
                    "prompt_cache_hit_tokens": 0,
                    "completion_tokens": 5,
                },
            }
            with patch.object(meter, "_post", return_value=reply):
                meter.complete({"model": meter.model, "messages": []})
            self.assertEqual(meter.stats()["input_tokens"], 15)
            self.assertIsNone(meter.stats()["cost_usd"])

    def test_402_is_sanitized_and_not_retried(self):
        with (
            Meter("deepseek-flash", "dummy") as meter,
            patch(f"{Meter.__module__}.build_opener") as opener,
        ):
            opener.return_value.open.side_effect = HTTPError("url", 402, "secret", {}, None)
            for _ in range(2):
                with self.assertRaisesRegex(RuntimeError, "^provider_http_402$"):
                    meter.complete({"model": meter.model, "messages": []})
            opener.return_value.open.assert_called_once()
            self.assertIsNone(meter.stats()["cost_usd"])

    def test_auth_and_sse(self):
        def reply(body):
            return {
                "model": body["model"],
                "choices": [
                    {
                        "message": {
                            "role": "assistant",
                            "tool_calls": [
                                {
                                    "id": "xyz",
                                    "type": "function",
                                    "function": {"name": "read", "arguments": "{}"},
                                }
                            ],
                        },
                        "finish_reason": "tool_calls",
                    }
                ],
            }

        with serve(reply) as (url, token):
            req = Request(
                url + "/chat/completions", json.dumps({"model": "test", "stream": True}).encode()
            )
            with self.assertRaises(HTTPError) as raised:
                urlopen(req)
            self.assertEqual(raised.exception.code, 401)
            req.add_header("Authorization", f"Bearer {token}")
            with urlopen(req) as res:
                sse = res.read()
                self.assertIn(b"[DONE]", sse)
                first = json.loads(sse.splitlines()[0][6:])
                self.assertEqual(first["choices"][0]["delta"]["tool_calls"][0]["index"], 0)
