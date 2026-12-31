"""Build the curated ten-task Terminal-Bench subset in offline gVisor containers."""

import argparse
import concurrent.futures
import functools
import hashlib
import io
import json
import os
import re
import subprocess
import tarfile
import tempfile
import time
import uuid
from pathlib import Path
from urllib.request import urlopen

from .example import BASE
from .prepare import DEFAULT_DIR, TERMINAL, TERMINAL_TASKS
from .terminal_display import BUILD_LAYER, compatibility_layer

HERE = Path(__file__).parent
LOCK = json.loads((HERE / "terminal.lock.json").read_bytes())
BUILDER = (HERE / "terminal-image.sh").read_text()
ROOT = Path(os.environ.get("AGISTACK_EVAL_DATASETS", DEFAULT_DIR)).resolve()
CACHE = ROOT.parent / "terminal-build"
DATASET = ROOT / "terminal-bench@2.1"
TESTING = "pytest pytest_json_ctrf pluggy pygments iniconfig packaging"
NUMPY = "numpy-2.3.0"
DATES = "python_dateutil six pytz tzdata"
OCR = "pytesseract pillow"
PACKAGES = {
    "build-cython-ext": (
        "gcc git",
        f"{NUMPY} cython wheel setuptools networkx peewee vispy sympy appdirs requests tqdm planarity certifi charset_normalizer idna urllib3 mpmath hsluv freetype_py",
    ),
    "cancel-async-tasks": ("", ""),
    "chess-best-move": ("chess", f"{NUMPY} pillow python_chess"),
    "cobol-modernization": ("cobol gcc", ""),
    "constraints-scheduling": ("", ""),
    "financial-document-processor": (
        "ocr",
        f"{NUMPY} {DATES} {OCR} pandas-2.3.2 pymupdf",
    ),
    "gcode-to-text": (
        "ocr",
        f"{NUMPY} {OCR} opencv_python_headless matplotlib contourpy cycler fonttools kiwisolver pyparsing python_dateutil six",
    ),
    "log-summary-date-ranges": ("", ""),
    "multi-source-data-merger": ("", f"{NUMPY} {DATES} pandas-2.3.3 pyarrow"),
    "path-tracing": ("gcc", "numpy-2.3.1 pillow"),
}
EXTRA = {"chess-best-move": "noto.ttf", "build-cython-ext": "pyknotid.tar.gz"}
GIT_MIRROR = """[url "file:///opt/pyknotid"]
    insteadOf = https://github.com/SPOCKnots/pyknotid.git
[safe]
    directory = /opt/pyknotid
    directory = /opt/pyknotid/.git
"""
TEST_SH = """#!/bin/bash
set -euo pipefail
cd /app
mkdir -p /logs/verifier
export PYTHONDONTWRITEBYTECODE=1 OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1
if [ -f /tests/test.py ]; then cp /tests/test.py /app/test.py; fi
code=0
python -I -m pytest --ctrf /logs/verifier/ctrf.json /tests/test_outputs.py -rA || code=$?
case "$code" in
  0) echo 1 > /logs/verifier/reward.txt ;;
  1) echo 0 > /logs/verifier/reward.txt ;;
  *) exit "$code" ;;
esac
"""
RUN = [
    "docker",
    "run",
    "--runtime=runsc",
    "--pull=never",
    "--network=none",
    "--rm",
    "--security-opt=no-new-privileges",
    "--pids-limit=256",
    "--memory=2400m",
    "--cpus=2",
    "--log-driver=none",
    "-i",
]


def resources(name):
    debs, wheels = PACKAGES[name]
    urls = {}
    for path, digest in LOCK["tasks"].items():
        if path.startswith(f"tasks/{name}/"):
            urls[path] = [
                f"https://raw.githubusercontent.com/harbor-framework/terminal-bench-2-1/{TERMINAL}/{path}",
                digest,
            ]
    for group in debs.split():
        for key in LOCK["debs"][group]:
            path, digest = LOCK["debs"]["sources"][key]
            urls[f"debs/{key}.deb"] = ["https://deb.debian.org/debian/" + path, digest]
    for key in (TESTING + " " + wheels).split():
        matches = [
            path
            for path in LOCK["files"]
            if path.startswith("wheels/" + key + "-")
            or path == "wheels/" + key + ".tar.gz"
        ]
        if len(matches) != 1:
            raise ValueError(key)
        urls[matches[0]] = LOCK["files"][matches[0]]
    if name in EXTRA:
        key = EXTRA[name]
        urls[key] = LOCK["files"][key]
    return urls


def download(item, *, offline=False):
    key, (url, digest) = item
    path = CACHE / key
    if path.is_file() and hashlib.sha256(path.read_bytes()).hexdigest() == digest:
        return
    if offline:
        raise ValueError(f"Missing or corrupt offline asset: {key}")
    for attempt in range(3):
        try:
            with urlopen(url, timeout=55) as source:
                raw = source.read(96 << 20)
            if hashlib.sha256(raw).hexdigest() != digest:
                raise ValueError("checksum mismatch: " + key)
            path.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as tmp:
                tmp.write(raw)
            Path(tmp.name).replace(path)
            return
        except OSError:
            if attempt == 2:
                raise
            time.sleep(1)


def archive(out, files):
    with tarfile.open(fileobj=out, mode="w|") as tar:
        for path, content in files.items():
            entry = tarfile.TarInfo(path)
            entry.size = len(content)
            tar.addfile(entry, io.BytesIO(content))


def base_tag(name):
    data = json.dumps([resources(name), BUILDER, BASE], sort_keys=True).encode()
    return f"agistack-terminal:{name}-{hashlib.sha256(data).hexdigest()[:12]}"


def display_assets():
    files = {}
    for key in LOCK["debs"]["cython-display"]:
        path, digest = LOCK["debs"]["sources"][key]
        files[f"debs/{key}.deb"] = ["https://deb.debian.org/debian/" + path, digest]
    wheel = next(
        path for path in LOCK["files"] if path.startswith("wheels/kiwisolver-")
    )
    files[wheel] = LOCK["files"][wheel]
    return files


def image_name(name):
    if name == "build-cython-ext":
        data = json.dumps(
            [display_assets(), GIT_MIRROR, BUILD_LAYER], sort_keys=True
        ).encode()
        return base_tag(name) + "-v2-" + hashlib.sha256(data).hexdigest()[:8]
    return base_tag(name)


def build(name):
    tag = base_tag(name)
    if (
        subprocess.run(
            ["docker", "image", "inspect", tag],
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).returncode
        == 0
    ):
        return tag
    inputs = {
        key: (CACHE / key).read_bytes()
        for key in resources(name)
        if not key.startswith("tasks/") or "/environment/" in key
    }
    # A flattened filesystem avoids retaining the entire compiler and wheel cache
    # in image layers. No task Dockerfile, reference solution or verifier is run.
    with tempfile.TemporaryFile() as payload:
        archive(payload, inputs)
        payload.seek(0)
        env = "ENV PATH=/home/agent/.local/bin:/usr/local/bin:/usr/local/sbin:/usr/sbin:/usr/bin:/sbin:/bin:/usr/games HOME=/home/agent LANG=C.UTF-8 PIP_NO_INDEX=1 PIP_DISABLE_PIP_VERSION_CHECK=1 PIP_NO_BUILD_ISOLATION=0 OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1"
        container = "tb-build-" + uuid.uuid4().hex
        with subprocess.Popen(
            [*RUN, "--name", container, BASE, "bash", "-ec", BUILDER, "builder", name],
            stdin=payload,
            stdout=subprocess.PIPE,
        ) as guest:
            try:
                proc = subprocess.run(
                    [
                        "docker",
                        "import",
                        "--change",
                        "WORKDIR /app",
                        "--change",
                        env,
                        "--change",
                        'CMD ["bash"]',
                        "-",
                    ],
                    stdin=guest.stdout,
                    stdout=subprocess.PIPE,
                    text=True,
                    timeout=900,
                    check=True,
                )
                if guest.wait(timeout=60):
                    raise RuntimeError("image build failed")
            finally:
                guest.stdout.close()
                if guest.poll() is None:
                    try:
                        subprocess.run(
                            ["docker", "rm", "-f", container], check=False, timeout=20
                        )
                    finally:
                        guest.kill()
    subprocess.run(["docker", "tag", proc.stdout.strip(), tag], check=True)
    return tag


def publish(name, tag):
    source = CACHE / "tasks" / name
    DATASET.mkdir(exist_ok=True, parents=True)
    final = DATASET / name
    with tempfile.TemporaryDirectory(dir=DATASET) as temp:
        task = Path(temp)
        (task / "environment").mkdir()
        (task / "tests").mkdir()
        (task / "instruction.md").write_bytes((source / "instruction.md").read_bytes())
        raw = (source / "task.toml").read_text()
        raw = re.sub(r"(?m)^docker_image = .*$", f'docker_image = "{tag}"', raw)
        (task / "task.toml").write_text(raw.replace("allow_internet = true", ""))
        (task / "environment/Dockerfile").write_text(f"FROM {tag}\nWORKDIR /app\n")
        for path in resources(name):
            if path.startswith(f"tasks/{name}/tests/") and path.endswith(".py"):
                (task / "tests" / Path(path).name).write_bytes(
                    (CACHE / path).read_bytes()
                )
        script = TEST_SH
        if name == "cancel-async-tasks":
            # The upstream test sends SIGINT 500 ms after spawning Python. Warm
            # only the standard library beforehand, never the candidate module.
            script = script.replace(
                "code=0", "python -I -c 'import argparse, asyncio, typing'\ncode=0"
            )
        (task / "tests/test.sh").write_text(script)
        if final.exists():
            if all(
                (final / p.relative_to(task)).is_file()
                and (final / p.relative_to(task)).read_bytes() == p.read_bytes()
                for p in task.rglob("*")
                if p.is_file()
            ):
                return final
            backup = CACHE / "backups" / name / str(time.time_ns())
            backup.parent.mkdir(exist_ok=True, parents=True)
            final.rename(backup)
        task.rename(final)
    return final


def install(name):
    print("Building", name, flush=True)
    tag = build(name)
    if name == "build-cython-ext":
        target = image_name(name)
        if subprocess.run(
            ["docker", "image", "inspect", target],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        ).returncode:
            with tempfile.TemporaryDirectory() as tmp:
                folder = Path(tmp)
                compatibility_layer(folder / "display.tar")
                (folder / "Dockerfile").write_text(f"FROM {tag}\nADD display.tar /\n")
                subprocess.run(
                    [
                        "docker",
                        "build",
                        "--network=none",
                        "--pull=false",
                        "-t",
                        target,
                        ".",
                    ],
                    cwd=folder,
                    check=True,
                )
        tag = target
    publish(name, tag)
    print("Installed", tag, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--only", nargs="+", choices=TERMINAL_TASKS, default=TERMINAL_TASKS
    )
    parser.add_argument("--jobs", type=int, default=1, choices=(1, 2, 3))
    parser.add_argument(
        "--offline", action="store_true", help="Require a verified local download cache"
    )
    args = parser.parse_args()
    inputs = {k: v for name in args.only for k, v in resources(name).items()}
    if "build-cython-ext" in args.only:
        inputs.update(display_assets())
    with concurrent.futures.ThreadPoolExecutor(max_workers=6) as workers:
        list(
            workers.map(
                functools.partial(download, offline=args.offline), inputs.items()
            )
        )
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as workers:
        list(workers.map(install, dict.fromkeys(args.only)))


if __name__ == "__main__":
    main()
