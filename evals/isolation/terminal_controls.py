"""Run positive and negative checks on disposable Terminal-Bench instances, no model."""

import argparse
import concurrent.futures
import io
import re
import subprocess
import time
import tomllib
import uuid

from .prepare import TERMINAL_TASKS
from .terminal import CACHE, DATASET, RUN, archive, download, image_name, resources

CONTROL = """set -euo pipefail
test "$PWD" = /app
tar -C / -xf -
setpriv --reuid=65534 --regid=65534 --clear-groups bash -lc '
    test -w /app && test -w /data && test -w "$HOME" &&
       test "$(python -m site --user-site)" = /home/agent/.local/lib/python3.13/site-packages'
if [ -e /solution/solve.sh ]; then
    # Tesseract may otherwise use four threads even with OMP_NUM_THREADS=1.
    OMP_THREAD_LIMIT=1 setpriv --reuid=65534 --regid=65534 --clear-groups bash /solution/solve.sh
fi
bash /tests/test.sh
printf "reward=%s\\n" "$(cat /logs/verifier/reward.txt)"
"""


def oracle(name):
    # All setup packages were installed offline. Keep the upstream solver logic.
    path = f"tasks/{name}/solution/solve.sh"
    download((path, resources(name)[path]), offline=True)
    script = (CACHE / path).read_text()
    script = re.sub(r"(?m)^(?:apt(?:-get)? |pip3? install (?!-e ))[^\n]*$", "", script)
    return script.replace(
        "uv run document_processor.py", "python document_processor.py"
    ).encode()


def verify(name, positive, timeout=600):
    started = time.monotonic()
    stage = "oracle" if positive else "nop"
    folder = DATASET / name
    image = tomllib.loads((folder / "task.toml").read_text())["environment"][
        "docker_image"
    ]
    if image != image_name(name):
        raise RuntimeError("stale image, rebuild " + name)
    files = {}
    for p in (folder / "tests").iterdir():
        if p.is_file():
            files["tests/" + p.name] = p.read_bytes()
    if positive:
        files["solution/solve.sh"] = oracle(name)
    payload = io.BytesIO()
    archive(payload, files)
    container = "tb-check-" + uuid.uuid4().hex
    try:
        proc = subprocess.run(
            [*RUN, "--name", container, image, "bash", "-ec", CONTROL],
            input=payload.getvalue(),
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            check=False,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        subprocess.run(["docker", "rm", "-f", container], check=False, timeout=45)
        print(
            name,
            stage,
            "TIMEOUT",
            f"elapsed_s={time.monotonic() - started:.2f}",
            flush=True,
        )
        return False
    output = proc.stdout.decode(errors="replace")
    results = re.findall(r"(?m)^(?:PASSED|FAILED) .*::(test_\S+)", output)
    good = (
        proc.returncode == 0
        and output.rstrip().endswith(f"reward={int(positive)}")
        and len(results) > 0
    )
    elapsed = time.monotonic() - started
    print(
        name,
        stage,
        "ok" if good else "ERROR",
        len(results),
        f"elapsed_s={elapsed:.2f}",
        flush=True,
    )
    if not good:
        print(output[-2000:], flush=True)
    return good


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--only", nargs="+", choices=TERMINAL_TASKS, default=TERMINAL_TASKS
    )
    parser.add_argument("--jobs", type=int, default=1, choices=(1, 2, 3))
    parser.add_argument("--control", choices=["both", "oracle", "nop"], default="both")
    parser.add_argument(
        "--timeout",
        type=int,
        default=600,
        help="Seconds per independent container, including startup",
    )
    args = parser.parse_args()
    if not 1 <= args.timeout <= 3600:
        parser.error("timeout must be between 1 and 3600 seconds")
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
        checks = [
            pool.submit(verify, name, positive, args.timeout)
            for name in args.only
            for positive in (False, True)
            if args.control == "both" or positive == (args.control == "oracle")
        ]
        outcomes = [check.result() for check in checks]
        success = all(outcomes)
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
