"""Build and validate the 10 pinned SWE-bench Django tasks without a model.

On Linux x86_64 run these commands from the repository root. Skip the first
command if the pinned source snapshot is already installed.

    PYTHONPATH=evals python3 -m isolation.prepare
    PYTHONPATH=evals python3 -m isolation.swe --shared

The shared mode needs only one local image. Each task carries the matching
Django source archive consumed by isolation.offline. Without --shared each
task gets its own image with the source preinstalled. Use --offline with an
existing source cache and Python base image. To rerun both controls on the
installed tasks use --verify-only. The optional --task flag can be repeated.
Inspect .swe-<id>.json in AGISTACK_EVAL_DATASETS for per-test outcomes.
Network access is limited to preparation. Each control runs in its own
disposable, networkless gVisor container as UID 65534.
"""

import argparse
import ast
import hashlib
import io
import json
import os
import posixpath
import re
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.request import urlopen
from zipfile import ZipFile

from . import DATASETS
from .prepare import DEFAULT_DIR, SWE, SWE_TASKS, TERMINAL
from .swe_inputs import BASE, GIT, HARNESS, RUNTIME, SOURCE, WHEELS

BASEFILE = f"""FROM {BASE}
COPY . /build/
RUN dpkg-deb -x /build/git.deb / && git --version && python -m pip install --no-index --no-deps --no-cache-dir /build/*.whl
ENV PYTHONDONTWRITEBYTECODE=1
"""
TASKFILE = f"""FROM {RUNTIME}
COPY repo.tar.gz /opt/django.tar.gz
WORKDIR /testbed
RUN tar -xzf /opt/django.tar.gz --strip-components=1 --no-same-owner && chown -R 65534:65534 /testbed && mkdir -p /logs/verifier
"""
GROUPS = ("FAIL_TO_PASS", "PASS_TO_PASS")


def fetch(path, url, expected, offline):
    if path.is_file():
        content = path.read_bytes()
    else:
        if offline:
            raise FileNotFoundError(path)
        with urlopen(url, timeout=90) as response:
            content = response.read(32 << 20)
    if hashlib.sha256(content).hexdigest() != expected:
        raise ValueError(f"Digest mismatch for {path.name}")
    if not path.exists():
        path.write_bytes(content)
    return path


def build_image(stage, image, recipe):
    (stage / "Dockerfile").write_text(recipe)
    subprocess.run(
        [
            "docker",
            "build",
            "--network=none",
            "--pull=false",
            "-q",
            "-t",
            image,
            str(stage),
        ],
        check=True,
    )


def build_runtime(cache, offline):
    with tempfile.TemporaryDirectory(dir=cache) as temp:
        folder = Path(temp)
        for filename, digest in WHEELS.items():
            path = cache / filename
            url = None
            if not path.exists() and not offline:
                package, version = filename.split("-")[:2]
                with urlopen(
                    f"https://pypi.org/pypi/{package}/{version}/json", timeout=30
                ) as r:
                    url = next(
                        file["url"]
                        for file in json.load(r)["urls"]
                        if file["filename"] == filename
                    )
            shutil.copyfile(fetch(path, url, digest, offline), folder / filename)
        deb = fetch(cache / GIT[0].split("/")[-1], *GIT, offline)
        shutil.copyfile(deb, folder / "git.deb")
        if subprocess.run(
            ["docker", "image", "inspect", BASE], check=False, capture_output=True
        ).returncode:
            if offline:
                raise ValueError(f"Missing local base image {BASE}")
            subprocess.run(["docker", "pull", BASE], check=True)
        build_image(folder, RUNTIME, BASEFILE)


def grader(wheel, tests):
    # Extract unchanged definitions and their license from the pinned wheel.
    # Avoid importing Docker, datasets or network clients in the verifier.
    blocks = [
        "from __future__ import annotations",
        "import re",
        "from enum import Enum",
    ]
    with ZipFile(wheel) as package:
        license_path = next(
            n for n in package.namelist() if n.endswith("/licenses/LICENSE")
        )
        (tests / "SWEbench-LICENSE").write_bytes(package.read(license_path))
        for module, names in [
            (
                "constants/__init__",
                {
                    "TestStatus",
                    "ResolvedStatus",
                    "EvalType",
                    "FAIL_TO_PASS",
                    "PASS_TO_PASS",
                    "FAIL_TO_FAIL",
                    "PASS_TO_FAIL",
                },
            ),
            ("log_parsers/python", {"parse_log_django"}),
            (
                "grading",
                {
                    "get_eval_tests_report",
                    "get_resolution_status",
                    "test_passed",
                    "test_failed",
                    "compute_fail_to_pass",
                    "compute_pass_to_pass",
                },
            ),
        ]:
            source = package.read("swebench/harness/" + module + ".py").decode()
            for node in ast.parse(source).body:
                name = getattr(node, "name", None)
                if isinstance(node, ast.Assign):
                    name = getattr(node.targets[0], "id", None)
                if name in names:
                    blocks.append(ast.get_source_segment(source, node))
                    names.remove(name)
            if names:
                raise ValueError("Missing upstream definitions")
    (tests / "grader.py").write_text("\n\n".join(blocks) + "\n")


def validate_archive(upstream, commit):
    prefix = f"django-{commit}"
    for item in upstream:
        if item.name == prefix and item.isdir():
            continue
        top, _, path = item.name.partition("/")
        if top != prefix or any(c in {"", "..", "."} for c in path.split("/")):
            raise ValueError("Invalid archive path")
        if item.issym():
            # Check the link inside the stripped tree, exactly as it will appear
            # under /testbed. A path escaping and re-entering the prefix is invalid.
            link = posixpath.normpath(
                posixpath.join(posixpath.dirname(path), item.linkname)
            )
            if link == ".." or link.startswith(("../", "/")):
                raise ValueError("Invalid archive link")
        elif not (item.isfile() or item.isdir()):
            raise ValueError("Invalid archive member")


def stage_task(source, folder, archive, image, wheel, datum):
    tests = folder / "tests"
    solution = folder / "solution"
    environment = folder / "environment"
    for directory in [tests, solution, environment]:
        directory.mkdir(parents=True)
    shutil.copyfile(source / "instruction.md", folder / "instruction.md")
    (folder / "task.toml").write_text(
        (source / "task.toml").read_text().rstrip() + f'\ndocker_image = "{image}"\n'
    )
    if image == RUNTIME:
        os.link(archive, environment / "repo.tar.gz")
        (environment / "Dockerfile").write_text(TASKFILE)
    else:
        (environment / "Dockerfile").write_text(f"FROM {image}\nWORKDIR /testbed\n")
    (solution / "gold.patch").write_text(datum["patch"])
    (solution / "solve.sh").write_text(
        "#!/bin/bash\nset -eu\ncd /testbed\ngit apply /solution/gold.patch\n"
    )
    # Never evaluate shell from the upstream verifier during staging.
    command = re.search(
        r"^\s*\./tests/runtests.py (.+?) \|\| true$",
        (source / "tests/test.sh").read_text(),
        re.MULTILINE,
    )
    if command is None:
        raise ValueError("Missing upstream test command")
    arguments = command.group(1).split()
    restore = re.findall(
        r"^--- a/(tests/[a-zA-Z0-9_./]+\.py)$", datum["test_patch"], re.MULTILINE
    )
    if not restore or any(".." in name for name in restore):
        raise ValueError("Unexpected test patch")
    if arguments != [
        "--verbosity",
        "2",
        "--settings=test_sqlite",
        "--parallel",
        "1",
        *(name[6:-3].replace("/", ".") for name in restore),
    ]:
        raise ValueError("Unexpected test selection")
    with tarfile.open(archive) as upstream:
        validate_archive(upstream, datum["base_commit"])
        for name in restore:
            target = tests / "pristine" / name
            target.parent.mkdir(parents=True, exist_ok=True)
            member = upstream.getmember(f"django-{datum['base_commit']}/{name}")
            if not member.isfile():
                raise ValueError("Invalid test source")
            target.write_bytes(upstream.extractfile(member).read())
    config = {key: json.loads(datum[key]) for key in GROUPS}
    config.update(
        instance_id=datum["instance_id"],
        base_commit=datum["base_commit"],
        restore=restore,
        arguments=arguments,
    )
    (tests / "config.json").write_text(json.dumps(config))
    (tests / "test.patch").write_text(datum["test_patch"])
    grader(wheel, tests)
    shutil.copyfile(Path(__file__).with_name("swe_verify.py"), tests / "verify.py")
    (tests / "test.sh").write_text(
        "#!/bin/bash\nset -eu\ncd /testbed\nexec python3 -IB /tests/verify.py\n"
    )
    for script in (tests / "test.sh", solution / "solve.sh"):
        script.chmod(0o755)


def valid_control(report, reward, gold):
    if reward != (b"1" if gold else b"0") or report["status"] != (
        "resolved" if gold else "unresolved"
    ):
        return False
    changed = report["FAIL_TO_PASS"]
    baseline = report["PASS_TO_PASS"]
    if not changed["total"] or baseline["passed"] != baseline["total"]:
        return False
    # A broken setup cannot certify a negative example. The reference patch
    # must fix all regressions, while the unpatched task must reproduce one.
    return changed["passed"] == changed["total"] if gold else changed["failed"] > 0


def control(folder, gold, debug):
    image = tomllib.loads((folder / "task.toml").read_text())["environment"][
        "docker_image"
    ]
    archive = folder / "environment/repo.tar.gz"
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w") as data:
        data.add(folder / "tests", "tests")
        if archive.exists():
            data.add(archive, "tmp/repo.tar.gz")
        if gold:
            data.add(folder / "solution", "solution")
    command = "set -eu; test -w /testbed; tar xf - --no-same-owner -C /; "
    if archive.exists():
        command += "tar xzf /tmp/repo.tar.gz --strip-components=1 --no-same-owner -C /testbed; cd /testbed; "
    if gold:
        command += "bash /solution/solve.sh; "
    command += (
        "python3 -IB /tests/verify.py --debug" if debug else "bash /tests/test.sh"
    )
    command += "; cat /logs/verifier/details.json; echo; cat /logs/verifier/reward.txt"
    container = "swe-check-" + uuid.uuid4().hex
    args = [
        "docker",
        "run",
        "--name",
        container,
        "--runtime=runsc",
        "--network=none",
        "--pull=never",
        "--rm",
        "-i",
        "--user=65534:65534",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--pids-limit=256",
        "--memory=1536m",
    ]
    if archive.exists():
        args.extend(["--tmpfs", "/testbed:rw,size=256m,uid=65534,gid=65534"])
    for name in ["logs", "tests", "solution"]:
        args.extend(["--tmpfs", f"/{name}:rw,size=32m,uid=65534,gid=65534"])
    try:
        run = subprocess.run(
            [*args, image, "bash", "-lc", command],
            input=buffer.getvalue(),
            capture_output=True,
            timeout=380,
            check=False,
        )
    except subprocess.TimeoutExpired:
        subprocess.run(["docker", "rm", "--force", container], timeout=45, check=False)
        raise
    if debug or run.returncode:
        print(folder.name, run.stderr[-3600:].decode(errors="replace"), flush=True)
    if run.returncode:
        print(folder.name, run.stdout[-1024:], flush=True)
        raise RuntimeError("Control execution failed")
    summary, reward = run.stdout.splitlines()
    report = json.loads(summary)
    print(folder.name, "oracle" if gold else "nop", summary.decode()[:380], flush=True)
    if len(summary) > 8192 or not valid_control(report, reward, gold):
        raise ValueError(f"Unexpected control result for {folder.name}")
    return report


def prepare(root, name, opts):
    tasks = root / DATASETS[1]
    target = tasks / name
    if opts.verify_only:
        return {
            kind: control(target, kind == "oracle", opts.debug)
            for kind in ["nop", "oracle"]
        }
    sources = root / "sources" / f"tb-{TERMINAL[:10]}-swe-{SWE[:10]}"
    source = sources / DATASETS[1] / name
    datum = json.loads((source / "tests/config.json").read_text())
    if datum["instance_id"] != name or datum["repo"] != "django/django":
        raise ValueError("Wrong source task")
    cache = root / ".swe-cache"
    commit = datum["base_commit"]
    archive = fetch(
        cache / (commit + ".tar.gz"),
        "https://codeload.github.com/django/django/tar.gz/" + commit,
        SOURCE[commit],
        opts.offline,
    )
    image = f"agistack-swe-django:{name.split('-')[-1]}-{commit[:12]}"
    if opts.shared:
        image = RUNTIME
    elif not opts.reuse_images:
        with tempfile.TemporaryDirectory(dir=cache) as temp:
            shutil.copyfile(archive, Path(temp) / "repo.tar.gz")
            build_image(Path(temp), image, TASKFILE)
    with tempfile.TemporaryDirectory(dir=cache) as temp:
        folder = Path(temp) / name
        stage_task(source, folder, archive, image, cache / "swebench.whl", datum)
        result = {
            kind: control(folder, kind == "oracle", opts.debug)
            for kind in ["nop", "oracle"]
        }
        tasks.mkdir(exist_ok=True)
        # Replace only our own previously staged outputs, after both controls.
        if target.exists():
            if target.is_symlink() or not (target / "tests/SWEbench-LICENSE").is_file():
                raise FileExistsError(target)
            previous = Path(temp) / "previous"
            target.rename(previous)
            try:
                folder.rename(target)
            except OSError:
                previous.rename(target)
                raise
        else:
            folder.rename(target)
    return result


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--shared",
        action="store_true",
        help="Use one runtime with a pinned archive per task",
    )
    parser.add_argument(
        "--offline",
        action="store_true",
        help="Require cached inputs and a local base image",
    )
    parser.add_argument(
        "--reuse-images",
        action="store_true",
        help="Skip image builds, stage and test against prebuilt images",
    )
    parser.add_argument(
        "--verify-only",
        action="store_true",
        help="Run both controls on the installed tasks without staging",
    )
    parser.add_argument(
        "--debug", action="store_true", help="Show the end of each control test log"
    )
    parser.add_argument("--task", choices=SWE_TASKS, action="append")
    parser.add_argument("--jobs", type=int, choices=range(1, 5), default=1)
    options = parser.parse_args()
    root = Path(os.environ.get("AGISTACK_EVAL_DATASETS", DEFAULT_DIR)).resolve()
    cache = root / ".swe-cache"
    if not options.verify_only:
        cache.mkdir(parents=True, exist_ok=True)
        fetch(cache / "swebench.whl", *HARNESS, options.offline)
        if not options.reuse_images:
            build_runtime(cache, options.offline)
    failed = []
    with ThreadPoolExecutor(max_workers=options.jobs) as workers:
        jobs = {
            name: workers.submit(prepare, root, name, options)
            for name in dict.fromkeys(options.task or SWE_TASKS)
        }
        for name, job in jobs.items():
            try:
                result = job.result()
            except (
                ValueError,
                RuntimeError,
                OSError,
                KeyError,
                subprocess.SubprocessError,
                tarfile.TarError,
            ) as error:
                print(name, error, flush=True)
                failed.append(name)
            else:
                (root / (".swe-" + name + ".json")).write_text(
                    json.dumps(result, indent=2)
                )
    if failed:
        raise SystemExit(f"Failed controls: {failed}")


if __name__ == "__main__":
    main()
