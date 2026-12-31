"""Installed as /tests/verify.py. Only execute inside the networkless task guest."""

import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path("/testbed")
OUT = Path("/logs/verifier")
TESTS = Path("/tests")
GROUPS = ("FAIL_TO_PASS", "PASS_TO_PASS")


def save(details, reward=None):
    # Include reference test names only. Neither stdout nor arbitrary strings from
    # the candidate workspace may be copied into the public diagnostics.
    details_path = OUT / "details.json"
    while len(json.dumps(details).encode()) > 8192:
        details["failed_tests"].pop()
        details["truncated"] = True
    details_path.write_text(json.dumps(details))
    if reward is not None:
        (OUT / "reward.txt").write_text(str(int(reward)) + "\n")


def label_aliases(output, config):
    # Python's unittest prints the docstring and status on a separate line.
    # Python >=3.11 also repeats the method name after the test class.
    # Keep the original labels and add only equivalent reference identifiers.
    references = set(config["FAIL_TO_PASS"] + config["PASS_TO_PASS"])
    pattern = r"^(test\w+) \(([\w.]+)\)(?:\n[^\n]+)? \.\.\. (ok|ERROR|FAIL|skipped.*)$"
    for method, cls, status in re.findall(pattern, output, re.MULTILINE):
        short = f"{method} ({cls})"
        long = f"{method} ({cls}.{method})"
        for name in (short, long):
            if name in references:
                yield f"{name} ... {status}"


def grade(config, output, return_code):
    sys.path.insert(0, str(TESTS))
    import grader

    labels = "\n".join(label_aliases(output, config))
    statuses = grader.parse_log_django(output + "\n" + labels, None)
    report = grader.get_eval_tests_report(
        statuses, config, eval_type=grader.EvalType.PASS_AND_FAIL
    )
    resolved = grader.get_resolution_status(report) == grader.ResolvedStatus.FULL.value
    instance = {
        config["instance_id"]: {
            "resolved": resolved,
            "patch_successfully_applied": True,
            "tests_status": report,
        }
    }

    details = {
        "status": "resolved" if resolved else "unresolved",
        "test_exit_code": return_code,
        "failed_tests": [case for key in GROUPS for case in report[key]["failure"]],
    }
    for key in GROUPS:
        details[key] = {
            "total": len(config[key]),
            "passed": len(report[key]["success"]),
            "failed": len(report[key]["failure"]),
            "missing": sum(name not in statuses for name in config[key]),
        }
    if not re.search(r"^Ran \d+ tests? in ", output, re.MULTILINE):
        details["status"] = "test_runner_error"
        resolved = False
    instance[config["instance_id"]]["resolved"] = resolved
    (OUT / "report.json").write_text(json.dumps(instance))
    save(details, resolved)


def run():
    OUT.mkdir(parents=True, exist_ok=True)
    config = json.loads((TESTS / "config.json").read_bytes())
    for name in config["restore"]:
        path = ROOT / name
        if path.resolve() != path or not path.is_file():
            save({"status": "test_file_changed"}, False)
            return
        path.write_bytes((TESTS / "pristine" / name).read_bytes())
    result = subprocess.run(
        ["git", "apply", str(TESTS / "test.patch")],
        cwd=ROOT,
        capture_output=True,
        check=False,
    )
    if result.returncode:
        save({"status": "test_patch_failed"})
        return
    # The source tree is already importable, avoiding network-based pip -e.
    with tempfile.TemporaryFile() as fp:
        proc = subprocess.run(
            [sys.executable, "-B", "tests/runtests.py", *config["arguments"]],
            cwd=ROOT,
            env={
                "PYTHONPATH": str(ROOT),
                "PATH": os.environ["PATH"],
                "HOME": "/tmp",
                "LANG": "C.UTF-8",
                "PYTHONDONTWRITEBYTECODE": "1",
            },
            stdout=fp,
            stderr=subprocess.STDOUT,
            timeout=300,
            check=False,
        )
        if fp.tell() > 8 << 20:
            save({"status": "test_output_limit"}, False)
            return
        fp.seek(0)
        output = fp.read().decode("utf-8", "replace")
    grade(config, output, proc.returncode)
    if "--debug" in sys.argv:
        sys.stderr.write(output[-3200:])


if __name__ == "__main__":
    try:
        run()
    except subprocess.TimeoutExpired:
        save({"status": "test_timeout"}, False)
    except (OSError, ValueError, KeyError, ImportError):
        save({"status": "verifier_setup_error"})
        raise
