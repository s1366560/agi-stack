"""Stage fixed benchmark inputs without building containers or executing downloaded code."""

import concurrent.futures
import hashlib
import json
import os
import tempfile
from pathlib import Path
from urllib.request import urlopen

from . import DATASETS

TERMINAL = "d49e28f1e4ddd13d289e85a5f312a66750951932"
SWE = "86723674f04e4209ac479d0fb75d9d9f44b4377e"
TERMINAL_TASKS = (
    "build-cython-ext",
    "cancel-async-tasks",
    "chess-best-move",
    "cobol-modernization",
    "constraints-scheduling",
    "financial-document-processor",
    "gcode-to-text",
    "log-summary-date-ranges",
    "multi-source-data-merger",
    "path-tracing",
)
SWE_TASKS = tuple(
    f"django__django-{n}"
    for n in (15098, 15695, 13297, 13741, 11087, 17084, 13821, 13513, 13925, 12193)
)
DEFAULT_DIR = Path(__file__).resolve().parents[2] / "target" / "eval-datasets"


def files():
    for dataset, source, tasks, checks in (
        (
            DATASETS[0],
            f"terminal-bench-2-1/{TERMINAL}/tasks",
            TERMINAL_TASKS,
            ["tests/test_outputs.py"],
        ),
        (
            DATASETS[1],
            f"harbor-datasets/{SWE}/datasets/swebench-verified",
            SWE_TASKS,
            ["tests/config.json"],
        ),
    ):
        for task in tasks:
            paths = [
                "instruction.md",
                "task.toml",
                "environment/Dockerfile",
                "tests/test.sh",
                *checks,
            ]
            if task == "cancel-async-tasks":
                paths.append("tests/test.py")
            for path in paths:
                yield (
                    f"{dataset}/{task}/{path}",
                    f"https://raw.githubusercontent.com/harbor-framework/{source}/{task}/{path}",
                )


def prepare():
    root = Path(os.environ.get("AGISTACK_EVAL_DATASETS", DEFAULT_DIR))
    directory = root / "sources" / f"tb-{TERMINAL[:10]}-swe-{SWE[:10]}"
    directory.parent.mkdir(parents=True, exist_ok=True)
    if directory.exists():
        raise FileExistsError("Use a new dataset root or the existing source snapshot")
    with tempfile.TemporaryDirectory(dir=directory.parent) as temp:
        stage = Path(temp)

        def download(entry):
            path, url = entry
            with urlopen(url, timeout=30) as response:
                data = response.read(4 << 20)
            if not data or len(data) == 4 << 20:
                raise ValueError("unexpected source size")
            target = stage / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
            return path, hashlib.sha256(data).hexdigest()

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            hashes = dict(pool.map(download, files()))
        (stage / "sources.json").write_text(json.dumps(hashes, indent=2))
        stage.rename(directory)
    return directory


if __name__ == "__main__":
    print("Staged sources in", prepare())
