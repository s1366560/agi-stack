"""Prepare the offline Terminal-Bench cancellation example for the Harbor adapter."""

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from .prepare import DATASETS, DEFAULT_DIR, SWE, TERMINAL

BASE = "python@sha256:8ecf205d1da0963036b80808e1d91b2a92c6eb305ecf9e663b5b4934e33d0f1f"
WHEELS = """\
pytest==8.4.1 --hash=sha256:539c70ba6fcead8e78eebbf1115e8b589e7565830d7d006a8723f19ac8a0afb7
pytest-json-ctrf==0.3.5 --hash=sha256:e82fd1d69be2f92385bc33540063e5ad7b17b36de67764c84f3ceb9815a895e9
pygments==2.21.1 --hash=sha256:25abec17e464ad42ce80606a0f2f9d9097c59868e168ec41f28620c1d74f15e6
packaging==26.4 --hash=sha256:81383611a09c1bc0b08b76e0fd5829d7c6824c65b27a6aee339da133f4233ea2
pluggy==1.7.0 --hash=sha256:7dd7b0d8832ba3cb632c306926ded123429211b83641b35dc5c41ad2d34f9bec
iniconfig==2.3.1 --hash=sha256:9121e2c1fdb355232495be3194c8dfe87ccc2d5dee45947b78e68f499790d7a7
"""
TEST = """\
#!/bin/bash
set -eu
cp /tests/test.py /app/test.py
python -I -m pip install --no-index --no-cache-dir --require-hashes \\
    --find-links=/tests/wheels -r /tests/requirements.txt
if python -I -m pytest --ctrf /logs/verifier/ctrf.json /tests/test_outputs.py -rA; then
    echo 1 > /logs/verifier/reward.txt
else
    echo 0 > /logs/verifier/reward.txt
fi
"""


def prepare_example():
    root = Path(os.environ.get("AGISTACK_EVAL_DATASETS", DEFAULT_DIR))
    dataset = DATASETS[0]
    name = "cancel-async-tasks"
    source = root / "sources" / f"tb-{TERMINAL[:10]}-swe-{SWE[:10]}" / dataset / name
    destination = root / dataset / name
    destination.parent.mkdir(parents=True, exist_ok=True)
    if destination.exists():
        raise FileExistsError(destination)
    with tempfile.TemporaryDirectory(dir=destination.parent) as temp:
        folder = Path(temp)
        for path in ("instruction.md", "tests/test.py", "tests/test_outputs.py"):
            (folder / path).parent.mkdir(exist_ok=True)
            shutil.copyfile(source / path, folder / path)
        config = (source / "task.toml").read_text()
        config = config.replace(
            'docker_image = "alexgshaw/cancel-async-tasks:20251031"', ""
        )
        (folder / "task.toml").write_text(config.replace("allow_internet = true", ""))
        (folder / "environment").mkdir()
        (folder / "environment/Dockerfile").write_text(f"FROM {BASE}\nWORKDIR /app\n")
        tests = folder / "tests"
        (tests / "test.sh").write_text(TEST)
        (tests / "requirements.txt").write_text(WHEELS)
        subprocess.run(
            [
                sys.executable,
                "-m",
                "pip",
                "download",
                "--disable-pip-version-check",
                "--require-hashes",
                "--only-binary=:all:",
                "-d",
                "wheels",
                "-r",
                "requirements.txt",
            ],
            cwd=tests,
            check=True,
        )
        folder.rename(destination)
    return destination


if __name__ == "__main__":
    print("Installed offline example in", prepare_example())
