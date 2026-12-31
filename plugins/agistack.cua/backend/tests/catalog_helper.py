#!/usr/bin/env python3
"""Synthetic desktop helper. No desktop APIs, app launches, paths or permission prompts."""
import hashlib
import hmac
import json
import struct
import sys

apps = [
    {"id": "com.two.Editor", "name": "Editor", "bundleId": "com.two.Editor", "pid": 2,
     "isRunning": True, "identity": "a" * 64},
    {"id": "com.one.Editor", "name": "Editor", "bundleId": "com.one.Editor", "pid": 1,
     "isRunning": True},
    {"id": "com.other.Demo", "name": "Demo", "bundleId": "com.other.Demo", "pid": 3},
    {"id": "com.apple.Passwords", "name": "Passwords", "pid": 4},
]

while header := sys.stdin.buffer.read(4):
    request = json.loads(sys.stdin.buffer.read(struct.unpack("<I", header)[0]))
    method, params = request["method"], request["params"]
    if method == "initialize":
        proof = hmac.new(params["secret"].encode(), params["nonce"].encode(), hashlib.sha256)
        result = dict(proof=proof.hexdigest(), nonce=params["nonce"], server_api_version=params["client_api_version"])
    elif method == "begin_session":
        result = dict(input_generation="catalog-fixture", input_mode=params["input_mode"])
    elif method == "listApps":
        result = apps
    elif method == "applicationIcons":
        assert set(params["ids"]) <= {row["id"] for row in apps[:3]}
        result = {app: "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=" for app in params["ids"]}
    elif method == "getCapabilities":
        result = dict(accessibility=False, screenRecording=False, systemInput=False, launchIfNeeded=True)
    elif method in ("releaseHeldInputs", "end_session", "stop_session"):
        result = dict(stopped=True, released=0)
    else:
        raise AssertionError("unexpected desktop operation")
    payload = json.dumps(dict(jsonrpc="2.0", id=request["id"], result=result)).encode()
    sys.stdout.buffer.write(struct.pack("<I", len(payload)) + payload)
    sys.stdout.buffer.flush()
