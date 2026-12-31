#!/bin/sh
set -eu
echo 0 > /logs/verifier/reward.txt
if [ -e /run/agistack-eval-status ]; then
    grep -qx done /run/agistack-eval-status
fi
# Harbor can create world-writable log directories. The candidate process
# must not have permission to replace the reward or the verifier directory.
chmod 755 /logs
chmod 700 /logs/verifier /tests
python3 -I -B - <<'PY'
import json
import subprocess
import sys
import tempfile
from pathlib import Path

module = Path("duration.py")
assert module.is_file() and not module.is_symlink() and module.stat().st_size < 65536
cases = [
    (0, "00:00:00"),
    (61, "00:01:01"),
    (3600, "01:00:00"),
    (86399, "23:59:59"),
    (86400, "24:00:00"),
    (90061, "25:01:01"),
    (360123, "100:02:03"),
]
child = """
import json, resource, sys
resource.setrlimit(resource.RLIMIT_FSIZE, (4096, 4096))
resource.setrlimit(resource.RLIMIT_AS, (128 << 20, 128 << 20))
resource.setrlimit(resource.RLIMIT_NPROC, (1, 1))
source, inputs = json.load(sys.stdin)
module = {"__name__": "duration"}
exec(compile(source, "duration.py", "exec"), module)
print(json.dumps([module["format_duration"](n) for n in inputs]))
"""
with tempfile.TemporaryFile() as output:
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-S", "-c", child],
        input=json.dumps([module.read_text(encoding="utf-8"), [n for n, _ in cases]]).encode(),
        stdout=output, stderr=subprocess.DEVNULL, cwd="/tmp", env={},
        user=65534, group=65534, extra_groups=(), timeout=3,
    )
    output.seek(0)
    actual = output.read(4097)
    assert result.returncode == 0 and actual and len(actual) <= 4096
    assert json.loads(actual) == [value for _, value in cases]
PY
echo 1 > /logs/verifier/reward.txt
