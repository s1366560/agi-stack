#!/bin/sh
set -eu
echo 0 > /logs/verifier/reward.txt
if [ -e /run/agistack-eval-status ]; then
    grep -qx done /run/agistack-eval-status
fi
python3 -I - <<'PY'
import json
from pathlib import Path

source = Path("orders.csv")
report = Path("shipped.json")
assert source.is_file() and not source.is_symlink()
assert source.read_bytes() == Path("/tests/original.csv").read_bytes()
assert report.is_file() and not report.is_symlink() and report.stat().st_size < 4096
def unique_object(pairs):
    assert len(pairs) == len(dict(pairs))
    return dict(pairs)

data = json.loads(report.read_text(encoding="utf-8"), object_pairs_hook=unique_object)
assert data == {"Oslo": 11, "Paris, TX": 9, "Tokyo": 1}
assert all(type(n) is int for n in data.values())
PY
echo 1 > /logs/verifier/reward.txt
