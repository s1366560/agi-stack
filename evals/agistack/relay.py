"""Container side of the file transport for offline Harbor environments."""

import json
import time
from pathlib import Path
from uuid import uuid4


def relay(directory: Path, body: dict) -> dict:
    """Send a Chat Completions body to the host meter, without HTTP credentials."""
    identifier = uuid4().hex
    request = directory / f"{identifier}.request"
    response = directory / f"{identifier}.response"
    pending = request.with_suffix(".pending")
    pending.write_text(json.dumps(body), encoding="utf-8")
    pending.replace(request)
    deadline = time.monotonic() + 180
    while not response.exists():
        if time.monotonic() >= deadline:
            raise RuntimeError("relay_timeout")
        time.sleep(0.05)
    result = json.loads(response.read_text(encoding="utf-8"))
    response.unlink()
    if "error" in result:
        raise RuntimeError(result["error"])
    return result["completion"]
