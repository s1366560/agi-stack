"""Discover pinned datasets without fetching, installing, or executing task code on reads."""

import hashlib
import json
import os
import tempfile
from importlib.metadata import PackageNotFoundError, version
from pathlib import Path
from urllib.request import urlopen

BFCL_COMMIT = "6ea57973c7a6097fd7c5915698c54c17c5b1b6c8"
BFCL_ROOT = (
    f"https://raw.githubusercontent.com/ShishirPatil/gorilla/{BFCL_COMMIT}/"
    "berkeley-function-call-leaderboard/bfcl_eval/data/"
)
BFCL_FILES = {
    "bfcl.json": ("", "82dd63ba502eb2520c6b5d1d9a5c4b590e03ff261565175561f6228a367d1991"),
    "answers.json": (
        "possible_answer/",
        "90cd5bc653690ee8e459b5b3f3fc9458606f7f3fcbf795bb51b7dc581f8c86dc",
    ),
}
TAU_SPEC = "ec60753bfc4d750b52196ce5f606284403cfde93bc567c0a0ecf542047562de5"
DEFAULT_DIR = Path(__file__).resolve().parents[2] / "target" / "eval-datasets"


def _checked(data, expected):
    if hashlib.sha256(data).hexdigest() != expected:
        raise ValueError("dataset checksum mismatch")
    return data


def _load(path, expected):
    with path.open("rb") as stream:
        return _checked(stream.read(1024 * 1024), expected)


def bfcl(download=False) -> dict[str, dict]:
    directory = Path(os.environ.get("AGISTACK_EVAL_DATASETS", DEFAULT_DIR)) / "bfcl-v4"
    data = {}
    for name, (prefix, digest) in BFCL_FILES.items():
        path = directory / name
        try:
            payload = _load(path, digest)
        except (OSError, ValueError):
            if not download:
                return {}
            with urlopen(BFCL_ROOT + prefix + "BFCL_v4_simple_python.json", timeout=30) as response:
                payload = _checked(response.read(1024 * 1024), digest)
            directory.mkdir(parents=True, exist_ok=True)
            with tempfile.NamedTemporaryFile(dir=directory, delete=False) as tmp:
                tmp.write(payload)
            Path(tmp.name).replace(path)
        data[name] = {row["id"]: row for row in map(json.loads, payload.splitlines())}
    answers = data["answers.json"]
    return {key: {**row, **answers[key]} for key, row in list(data["bfcl.json"].items())[:20]}


def tau_cases() -> list[str]:
    directory = os.environ.get("TAU2_DATA_DIR")
    if not directory:
        return []
    root = Path(directory) / "tau2"
    try:
        if version("tau2") != "2.0.0":
            return []
        spec = json.loads(_load(root / "benchmarks/text.json", TAU_SPEC))
        ids = []
        for domain in ("airline", "retail", "telecom"):
            subset = spec["task_subsets"][domain]
            file = root / "task_subsets" / f"{domain}_50.json"
            data = json.loads(_load(file, subset["sha256"]))
            ids.extend(f"{domain}-{task}" for task in data["task_ids"][:5])
        return ids
    except (PackageNotFoundError, OSError, ValueError):
        return []


if __name__ == "__main__":
    print(f"Installed BFCL v4 simple_python sample ({len(bfcl(download=True))} tasks)")
    print(f"Found {len(tau_cases())} tau2 text-v1 tasks")
