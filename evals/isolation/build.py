"""Build immutable, operator-owned images. No user input ever reaches Docker build."""

import argparse
import os
import shutil
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory

from .runtime import BASE, IMAGES, PI_VERSION

HERE = Path(__file__).parent.resolve()
BUNDLE = (
    "agistack-host",
    "trusted_publishers.json",
    "agistack.agent-runtime.agipkg",
    "agistack.llm-router.agipkg",
    "agistack.tools-workspace.agipkg",
)


def copy_regular(source, target, files):
    target.mkdir()
    target.chmod(0o755)
    for name in files:
        path = source / name
        if not path.is_file() or path.is_symlink():
            raise ValueError(f"Expected regular file {name}")
        shutil.copyfile(path, target / name)
        (target / name).chmod(0o755 if name == "agistack-host" else 0o644)


def build(harness):
    with TemporaryDirectory() as tmp:
        stage = Path(tmp)
        py = ["__init__.py", "meter.py"]
        if harness == "pi":
            path = stage / "pi"
            copy_regular(HERE / "pi", path, ["package.json", "package-lock.json"])
            subprocess.run(
                ["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"],
                cwd=path,
                check=True,
                umask=0o022,
            )
        else:
            py += ["host.py", "trajectory.py", "trial.py"]
            bundle = Path(
                os.environ.get(
                    "AGISTACK_EVAL_BUNDLE", HERE.parents[1] / "target/agistack-eval"
                )
            )
            copy_regular(bundle, stage / "bundle", BUNDLE)
        copy_regular(HERE.parent / "agistack", stage / "agistack", py)
        (stage / "Dockerfile").write_text(f"FROM {BASE}\nCOPY . /opt/\n")
        subprocess.run(
            [
                "docker",
                "build",
                "--network=none",
                "--pull=false",
                "-t",
                IMAGES[harness],
                ".",
            ],
            cwd=stage,
            check=True,
        )
        if harness == "pi":
            # The downloaded CLI is only executed inside the sandbox.
            output = subprocess.check_output(
                [
                    "docker",
                    "run",
                    "--runtime=runsc",
                    "--rm",
                    "--pull=never",
                    "--network=none",
                    "--read-only",
                    "--user=65534:65534",
                    "--security-opt=no-new-privileges",
                    "--tmpfs=/tmp:rw,size=64m",
                    "--cap-drop=ALL",
                    "--entrypoint=/opt/pi/node_modules/node-linux-x64/bin/node",
                    IMAGES[harness],
                    "/opt/pi/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js",
                    "--version",
                ],
                text=True,
            ).strip()
            if output != PI_VERSION:
                raise RuntimeError("Unexpected Pi version")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("harness", choices=["pi", "agistack"])
    build(parser.parse_args().harness)
