"""Portable control plane state and private, write-once trial artifacts."""

import os
import sqlite3
import time
import uuid
from contextlib import contextmanager
from pathlib import Path

STORAGE_ERRORS = (sqlite3.Error, OSError)
try:
    from psycopg import Error as PgError

    STORAGE_ERRORS += (PgError,)
except ImportError:
    pass
try:
    from botocore.exceptions import BotoCoreError, ClientError

    STORAGE_ERRORS += (BotoCoreError, ClientError)
except ImportError:
    pass

MAX_OBJECT = 4 * 1024 * 1024


def uid():
    return uuid.uuid4().hex


class Store:
    def __init__(self, root: Path, dsn=None, bucket=None):
        self.dsn = dsn
        self.root = root
        self.bucket = bucket
        if not bucket or not dsn:
            root.mkdir(mode=0o700, parents=True, exist_ok=True)
        if bucket:
            import boto3

            self.s3 = boto3.client("s3", endpoint_url=os.getenv("AGISTACK_EVALS_S3_ENDPOINT"))
        with self.tx() as db:
            for sql in Path(__file__).with_name("schema.sql").read_text().split(";"):
                if sql.strip():
                    db(sql)

    @contextmanager
    def tx(self, write=True):
        if self.dsn:
            import psycopg
            from psycopg.rows import dict_row

            conn = psycopg.connect(self.dsn, row_factory=dict_row, connect_timeout=5)
        else:
            conn = sqlite3.connect(self.root / "evals.db", timeout=10)
            conn.row_factory = sqlite3.Row
        try:

            def query(sql, *args):
                return conn.execute(sql.replace("?", "%s") if self.dsn else sql, args)

            if self.dsn:
                if write:
                    query("SELECT pg_advisory_xact_lock(63346130103)")
                else:
                    query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            else:
                query("PRAGMA foreign_keys=ON")
                query("BEGIN IMMEDIATE" if write else "BEGIN")
            yield query
            conn.commit()
        finally:
            conn.close()

    def put(self, data: bytes):
        if not 0 < len(data) <= MAX_OBJECT:
            raise ValueError("artifact_size")
        key = "evals-" + uid()
        if self.bucket:
            self.s3.put_object(Bucket=self.bucket, Key=key, Body=data, IfNoneMatch="*")
        else:
            with (self.root / key).open("xb") as f:
                f.write(data)
        return key

    def get(self, key):
        if not key or "/" in key or not key.startswith("evals-"):
            raise ValueError("artifact_missing")
        if self.bucket:
            body = self.s3.get_object(Bucket=self.bucket, Key=key)["Body"]
        else:
            body = (self.root / key).open("rb")
        try:
            data = body.read(MAX_OBJECT + 1)
            if len(data) > MAX_OBJECT:
                raise ValueError("artifact_size")
            return data
        finally:
            body.close()

    def delete(self, key):
        if self.bucket:
            self.s3.delete_object(Bucket=self.bucket, Key=key)
        else:
            (self.root / key).unlink(missing_ok=True)

    def prune(self):
        now = time.time()
        with self.tx(False) as db:
            keys = [
                r["artifact_key"]
                for r in db("SELECT artifact_key FROM eval_artifacts WHERE expires<? LIMIT 100", now)
            ]
        for key in keys:
            self.delete(key)
            with self.tx() as db:
                db("DELETE FROM eval_artifacts WHERE artifact_key=?", key)
        with self.tx() as db:
            db(
                """DELETE FROM eval_runs WHERE created<? AND status IN ('completed','cancelled','infrastructure_error')
               AND NOT EXISTS (SELECT 1 FROM eval_artifacts a JOIN eval_trials t ON t.id=a.trial_id WHERE t.run_id=eval_runs.id)""",
                now - 180 * 86400,
            )


def active_bindings(db, tenant):
    result = {"deepseek": None, "openai": None}
    for r in db("SELECT provider,binding FROM eval_bindings WHERE tenant=?", tenant):
        result[r["provider"]] = r["binding"]
    return result
