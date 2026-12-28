#!/usr/bin/env python3
"""A stdio fixture requiring both the TypeScript launch argument and document language."""
import json
import sys

assert sys.argv[1:] == ["--stdio"]
opened = None
for header in sys.stdin.buffer:
    length = int(header.split(b":")[1])
    assert sys.stdin.buffer.readline() == b"\r\n"
    msg = json.loads(sys.stdin.buffer.read(length))
    method = msg["method"]
    if method == "initialize":
        result = {"capabilities": {"definitionProvider": True}}
    elif method == "textDocument/didOpen":
        opened = msg["params"]["textDocument"]
        assert opened["languageId"] == "typescript"
        continue
    elif method == "textDocument/definition":
        assert msg["params"]["textDocument"]["uri"] == opened["uri"]
        assert msg["params"]["position"] == {"line": 1, "character": 16}
        lines = opened["text"].splitlines()
        symbol = lines[1].split("= ")[1].split("(")[0]
        offset = lines[0].index("function " + symbol) + len("function ")
        result = [{"uri": opened["uri"], "range": {
            "start": {"line": 0, "character": offset},
            "end": {"line": 0, "character": offset + len(symbol)},
        }}]
    else:
        continue
    body = json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}).encode()
    sys.stdout.buffer.write(("Content-Length: %d\r\n\r\n" % len(body)).encode() + body)
    sys.stdout.buffer.flush()
