"""Exercise signed Cloud evaluations against a fresh PostgreSQL database.

Build the debug host and signed bundle (node evals/agistack/bundle.mjs).
Install workspace dependencies and use a Python environment with pgserver,
psycopg[binary] and boto3, then run
PYTHONPATH=evals python3 -B tests/e2e/plugin_evals_pg.py

Only S3 is stubbed on loopback. No workers are started, so the queued and
cancelled run cannot send any requests to a model provider.
"""

import os
import secrets
import subprocess
import tempfile
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import quote, urlsplit

from center.__main__ import Handler
from center.service import Center
from center.storage import Store


class LoopbackS3(BaseHTTPRequestHandler):
    """Serve the exact signed archive back to the PG cluster reconciler."""

    def log_message(self, *args):
        pass

    def reply(self, status, body=b""):
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.send_header(
            "Content-Type",
            "application/xml" if status >= 400 else "application/octet-stream",
        )
        self.end_headers()
        if self.command != "HEAD" and body:
            self.wfile.write(body)

    def do_PUT(self):
        size = int(self.headers.get("Content-Length", "0"))
        if not 0 <= size <= 16 * 1024 * 1024:
            return self.reply(413)
        data = self.rfile.read(size)
        key = urlsplit(self.path).path
        with self.server.lock:
            if self.headers.get("If-None-Match") == "*" and key in self.server.objects:
                return self.reply(
                    412, b"<Error><Code>PreconditionFailed</Code></Error>"
                )
            self.server.objects[key] = data
        self.reply(200)

    def do_GET(self):
        key = urlsplit(self.path).path
        with self.server.lock:
            data = self.server.objects.get(key)
        if data is None:
            return self.reply(404, b"<Error><Code>NoSuchKey</Code></Error>")
        if self.command == "GET" and key.endswith(".agipkg") and data:
            self.server.archive_fetched.set()
        self.reply(200, data)

    do_HEAD = do_GET


@contextmanager
def serve(handler, **bindings):
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        for key, value in bindings.items():
            setattr(server, key, value)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()


def check(home):
    # Keep builds offline and isolate the host from ambient storage and API keys.
    names = ("PATH", "CARGO_HOME", "RUSTUP_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME")
    env = {key: os.environ[key] for key in names if key in os.environ}
    env.setdefault("CARGO_HOME", str(Path.home() / ".cargo"))
    env.setdefault("RUSTUP_HOME", str(Path.home() / ".rustup"))
    env.update(
        HOME=str(home),
        TMPDIR=str(home),
        CARGO_NET_OFFLINE="true",
        AGISTACK_E2E_TIMEOUT_MS="120000",
    )
    os.environ.clear()
    os.environ.update(
        env,
        XDG_RUNTIME_DIR=str(home),
        AWS_EC2_METADATA_DISABLED="true",
        AWS_DEFAULT_REGION="us-east-1",
        AWS_ACCESS_KEY_ID=secrets.token_hex(12),
        AWS_SECRET_ACCESS_KEY=secrets.token_hex(24),
        DOCKER_HOST=f"unix://{home}/missing",
        AGISTACK_EVAL_DATASETS=str(home),
        AGISTACK_EVAL_BUNDLE=str(Path.cwd() / "target/agistack-eval"),
    )
    import pgserver

    archive_fetched = threading.Event()
    with (
        pgserver.get_server(home / "postgres") as postgres,
        serve(
            LoopbackS3,
            objects={},
            lock=threading.Lock(),
            archive_fetched=archive_fetched,
        ) as endpoint,
    ):
        socket = postgres.get_postmaster_info().socket_dir
        dsn = "postgresql:///postgres?user=postgres&host=" + quote(str(socket))
        os.environ["AGISTACK_EVALS_S3_ENDPOINT"] = endpoint
        store = Store(home, dsn, "eval-artifacts")
        store.s3.create_bucket(Bucket=store.bucket)
        token = secrets.token_hex(32)
        with serve(
            Handler, auth=("Bearer " + token).encode(), center=Center(store)
        ) as url:
            env.update(
                TEST_DATABASE_URL=dsn,
                AGISTACK_MINIO_FIXTURE_ENDPOINT=endpoint,
                AGISTACK_MINIO_FIXTURE_ACCESS=os.environ["AWS_ACCESS_KEY_ID"],
                AGISTACK_MINIO_FIXTURE_SECRET=os.environ["AWS_SECRET_ACCESS_KEY"],
                AGISTACK_EVALS_CONTROL_URL=url,
                AGISTACK_EVALS_CONTROL_TOKEN=token,
            )
            script = Path(__file__).parent / "lib" / "evals_pg.mjs"
            subprocess.run(["node", "--test", str(script)], env=env, check=True)
        assert archive_fetched.is_set(), "Cloud replica did not fetch the signed plugin"
        with store.tx(False) as query:
            assert (
                query("SELECT COUNT(*) AS n FROM eval_model_calls").fetchone()["n"] == 0
            )
            rows = query("SELECT tenant,project,status FROM eval_runs").fetchall()
            assert rows == [
                {"tenant": "evals", "project": "test-evals", "status": "cancelled"}
            ]
            print(
                "Verified PostgreSQL tenant, project, cancelled run and zero model calls."
            )


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="evals-") as root:
        check(Path(root))
