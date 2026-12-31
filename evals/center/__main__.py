"""Loopback-only service. Expose the Host plugin, never this port, to clients."""

import argparse
import hmac
import json
import logging
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from .catalog import Error, encode, require
from .service import Center
from .storage import STORAGE_ERRORS, Store
from .worker import Worker

log = logging.getLogger(__name__)


class Handler(BaseHTTPRequestHandler):
    timeout = 20

    def log_message(self, *args):
        pass

    def do_POST(self):
        try:
            require(self.path == "/internal/v1/evals", "not_found", 404)
            auth = self.headers.get("Authorization", "")
            require(hmac.compare_digest(auth.encode(), self.server.auth), "unauthorized", 403)
            size = int(self.headers.get("Content-Length", "0"))
            require(0 < size <= 8 * 1024 * 1024, "request_size", 413)
            msg = json.loads(self.rfile.read(size))
            if msg["path"] == "/catalog":
                keys = {
                    k: True
                    for k in self.headers.get("X-Evals-Providers", "").split(",")
                    if k in {"deepseek", "openai"}
                }
            else:
                keys = {
                    k: self.headers["X-Evals-" + k]
                    for k in ("deepseek", "openai")
                    if self.headers.get("X-Evals-" + k)
                }
            bindings = {k: self.headers.get("X-Evals-" + k + "-Id") for k in keys}
            result = self.server.center.dispatch(msg, keys, bindings)
            status, data = 200, encode(result).encode()
        except Error as exc:
            status, data = exc.status, encode({"error": exc.code}).encode()
        except (TypeError, KeyError, ValueError, RecursionError):
            status, data = 400, b'{"error":"invalid_request"}'
        except STORAGE_ERRORS as exc:
            log.error("Service error (%s)", type(exc).__name__)
            status, data = 503, b'{"error":"service_unavailable"}'
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(data)


def loop(center, index):
    worker = Worker(center)
    cleanup = 0
    while True:
        try:
            if index == 0 and time.monotonic() >= cleanup:
                cleanup = time.monotonic() + 3600
                center.store.prune()
            if not worker.tick():
                time.sleep(1)
        except STORAGE_ERRORS as exc:
            log.error("Worker interrupted (%s)", type(exc).__name__)
            time.sleep(3)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--local-dir", type=Path, help="Explicit loopback development with SQLite and local artifacts"
    )
    parser.add_argument("--port", type=int, default=8211)
    parser.add_argument("--workers", type=int, default=2)
    args = parser.parse_args()
    token = os.environ.pop("AGISTACK_EVALS_CONTROL_TOKEN", "")
    if not (32 <= len(token) <= 512 and token.isascii() and token.isprintable() and " " not in token):
        parser.error("AGISTACK_EVALS_CONTROL_TOKEN must be 32-512 visible ASCII characters")
    if not 1 <= args.workers <= 32:
        parser.error("Expected 1-32 workers")
    if args.local_dir:
        store = Store(args.local_dir)
    else:
        dsn, bucket = (
            os.environ.get("AGISTACK_EVALS_DATABASE_URL"),
            os.environ.get("AGISTACK_EVALS_BUCKET"),
        )
        if not dsn or not bucket:
            parser.error(
                "Configure AGISTACK_EVALS_DATABASE_URL and AGISTACK_EVALS_BUCKET or use --local-dir"
            )
        store = Store(Path("."), dsn, bucket)
    with ThreadingHTTPServer(("127.0.0.1", args.port), Handler) as server:
        server.auth = ("Bearer " + token).encode()
        server.center = Center(store)
        for i in range(args.workers):
            threading.Thread(target=loop, args=(server.center, i), daemon=True).start()
        server.serve_forever()


if __name__ == "__main__":
    main()
