"""Bounded, non-extracting parser for the SaaS Harbor task package profile."""

import base64
import hashlib
import io
import re
import stat
import tomllib
import zipfile
import zlib
from dataclasses import dataclass
from pathlib import Path

MAX_FILES = 256
MAX_SIZE = 8 * 1024 * 1024
MAX_FILE = 2 * 1024 * 1024
REQUIRED = {
    "task.toml",
    "instruction.md",
    "environment/Dockerfile",
    "tests/test.sh",
    "solution/solve.sh",
}


@dataclass(frozen=True)
class Task:
    name: str
    prompt: str
    inputs: dict[str, str]
    tests: dict[str, str]
    solution: dict[str, str]
    artifacts: list[str]
    agent_timeout: int
    test_timeout: int
    info: dict


def safe_path(name):
    return (
        isinstance(name, str)
        and 0 < len(name) <= 200
        and all(
            re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.+-]{0,99}", part)
            for part in name.split("/")
        )
    )


def check_files(files):
    """Validate again after crossing the sandbox output boundary."""
    if not isinstance(files, dict) or len(files) > MAX_FILES:
        raise ValueError("invalid_files")
    result = {}
    total = 0
    for name, data in files.items():
        if not safe_path(name) or not isinstance(data, str):
            raise ValueError("invalid_file_entry")
        content = base64.b64decode(data, validate=True)
        total += len(content)
        if len(content) > MAX_FILE or total > MAX_SIZE:
            raise ValueError("oversized_file")
        result[name] = content
    reject_conflicts(result)
    return result


def reject_conflicts(files):
    found = {name.casefold() for name in files}
    if len(found) != len(files) or any(
        str(p).casefold() in found for name in files for p in Path(name).parents
    ):
        raise ValueError("conflicting_paths")


def _read(archive):
    if not isinstance(archive, bytes) or not 0 < len(archive) <= MAX_SIZE:
        raise ValueError("invalid_archive_size")
    files = {}
    seen = set()
    size = 0
    with zipfile.ZipFile(io.BytesIO(archive)) as z:
        if len(z.infolist()) > MAX_FILES:
            raise ValueError("too_many_files")
        for item in z.infolist():
            path = item.filename.removesuffix("/")
            kind = stat.S_IFMT(item.external_attr >> 16)
            if (
                item.orig_filename != item.filename
                or not safe_path(path)
                or path.casefold() in seen
                or item.flag_bits & 1
                or item.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED)
                or kind not in (0, stat.S_IFDIR if item.is_dir() else stat.S_IFREG)
            ):
                raise ValueError("invalid_archive_entry")
            seen.add(path.casefold())
            if item.is_dir():
                continue
            size += item.file_size
            if item.file_size > MAX_FILE or size > MAX_SIZE:
                raise ValueError("archive_size_limit")
            with z.open(item) as source:
                content = source.read(MAX_FILE + 1)
            if len(content) != item.file_size:
                raise ValueError("invalid_file_size")
            files[path] = content
    reject_conflicts(files)
    roots = {p.split("/")[0] for p in files}
    name = "custom-task"
    if len(roots) == 1 and "task.toml" not in files:
        name = roots.pop()
        files = {p.removeprefix(name + "/"): b for p, b in files.items()}
    if REQUIRED - files.keys() or any(not files[p].strip() for p in REQUIRED):
        raise ValueError("missing_task_files")
    if any(
        p not in REQUIRED and not p.startswith(("environment/", "solution/", "tests/"))
        for p in files
    ):
        raise ValueError("unknown_task_path")
    return name, files


def _workspace(files):
    # Never feed uploaded build files or Compose directives to a host daemon.
    if len(files["environment/Dockerfile"]) > 32768:
        raise ValueError("oversized_dockerfile")
    dockerfile = files["environment/Dockerfile"].decode()
    lines = [
        s.split()
        for s in dockerfile.splitlines()
        if s.strip() and not s.lstrip().startswith("#")
    ]
    if lines[:2] != [["FROM", "python:3.12-slim-trixie"], ["WORKDIR", "/app"]]:
        raise ValueError("unsupported_base_or_workdir")
    compose = files.get("environment/docker-compose.yaml")
    if compose and compose.decode().split() != [
        "services:",
        "main:",
        "network_mode:",
        "none",
    ]:
        raise ValueError("unsupported_compose")
    inputs = {}
    size = 0
    for line in lines[2:]:
        if len(line) != 3 or line[0] != "COPY" or not safe_path(line[1]):
            raise ValueError("unsupported_build_instruction")
        _, src, dest = line
        if "environment/" + src not in files:
            raise ValueError("missing_copy_source")
        target = (
            src.split("/")[-1]
            if dest in (".", "./", "/app/")
            else dest.removeprefix("/app/")
        )
        if not safe_path(target) or target in inputs:
            raise ValueError("invalid_copy_target")
        # The same small archive entry may be copied to many different names.
        content = files["environment/" + src]
        size += len(content)
        if len(inputs) >= MAX_FILES or size > MAX_SIZE:
            raise ValueError("workspace_size_limit")
        inputs[target] = base64.b64encode(content).decode()
    reject_conflicts(inputs)
    return inputs


def _section(config, field, allowed):
    section = config.get(field, {})
    if not isinstance(section, dict) or section.keys() - set(allowed):
        raise ValueError("unsupported_task_option")
    return section


def _timeout(section, default):
    seconds = section.get("timeout_sec", default)
    if type(seconds) not in (float, int) or not 1 <= seconds <= 3600:
        raise ValueError("invalid_timeout")
    return min(int(seconds), default)


def _parse(archive):
    name, files = _read(archive)
    prompt = files["instruction.md"].decode()
    if (
        len(prompt.encode()) > 32768
        or "\x00" in prompt
        or len(files["task.toml"]) > 16384
    ):
        raise ValueError("oversized_task_config")
    config = tomllib.loads(files["task.toml"].decode())
    _section(
        {"task": config},
        "task",
        [
            "schema_version",
            "version",
            "task",
            "metadata",
            "agent",
            "environment",
            "verifier",
            "solution",
            "artifacts",
        ],
    )
    if (
        config.get("schema_version", "1.4") != "1.4"
        or config.get("version", "1.4") != "1.4"
    ):
        raise ValueError("unsupported_schema")
    _section(config, "task", ["name", "version", "description", "authors", "keywords"])
    solution = _section(config, "solution", ["env"])
    env = _section(
        config,
        "environment",
        [
            "workdir",
            "allow_internet",
            "cpus",
            "memory_mb",
            "storage_mb",
            "build_timeout_sec",
            "gpus",
            "mcp_servers",
            "env",
        ],
    )
    verifier = _section(config, "verifier", ["timeout_sec", "environment_mode", "env"])
    agent = _section(config, "agent", ["timeout_sec"])
    if (
        env.get("workdir", "/app") != "/app"
        or env.get("allow_internet", False) is not False
        or env.get("gpus", 0) != 0
        or env.get("mcp_servers", []) != []
        or any(section.get("env", {}) != {} for section in (env, solution, verifier))
        or verifier.get("environment_mode", "separate") != "separate"
    ):
        raise ValueError("unsafe_task_config")
    artifacts = config.get("artifacts", [])
    if not isinstance(artifacts, list) or len(artifacts) > MAX_FILES:
        raise ValueError("invalid_artifacts")
    allow = []
    for item in artifacts or ["/app"]:
        if isinstance(item, dict) and item.keys() == {"source"}:
            item = item["source"]
        if item != "/app" and not (
            isinstance(item, str) and item.startswith("/app/") and safe_path(item[5:])
        ):
            raise ValueError("invalid_artifact_path")
        allow.append(item)

    def subset(directory):
        return {
            p[len(directory) + 1 :]: base64.b64encode(b).decode()
            for p, b in files.items()
            if p.startswith(directory + "/")
        }

    info = {
        "name": name,
        "sha256": hashlib.sha256(archive).hexdigest(),
        "files": len(files),
        "size": len(archive),
    }
    return Task(
        name,
        prompt,
        _workspace(files),
        subset("tests"),
        subset("solution"),
        allow,
        _timeout(agent, 300),
        _timeout(verifier, 60),
        info,
    )


def parse(archive):
    try:
        return _parse(archive)
    except (
        zipfile.BadZipFile,
        zlib.error,
        RuntimeError,
        OSError,
        UnicodeError,
        EOFError,
        tomllib.TOMLDecodeError,
        NotImplementedError,
    ) as error:
        raise ValueError("invalid_task_archive") from error


def validate_upload(archive: bytes) -> dict:
    return parse(archive).info
