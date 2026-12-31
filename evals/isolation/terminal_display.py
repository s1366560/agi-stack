"""Add headless GL and font discovery for the Cython exercise without running Dockerfile commands."""

import subprocess

BUILD_LAYER = """set -eu
mkdir -p /tmp/input /patch
cd /tmp/input
tar -xf -
for deb in debs/*.deb; do dpkg-deb -x "$deb" /patch; done
cp -a /patch/usr/lib/. /usr/lib/
ldconfig
cp /etc/ld.so.cache /patch/etc/
cp gitconfig /patch/etc/
site=usr/local/lib/python3.13/site-packages
python -I -m zipfile -e wheels/kiwisolver-*.whl /patch/$site
cd /patch
tar -cf - etc usr/lib usr/share "$site"/kiwisolver*
"""


def compatibility_layer(output):
    import tempfile

    from .terminal import BASE, CACHE, GIT_MIRROR, RUN, archive, display_assets

    payload = {path: (CACHE / path).read_bytes() for path in display_assets()}
    payload["gitconfig"] = GIT_MIRROR.encode()
    with tempfile.TemporaryFile() as source, output.open("wb") as dest:
        archive(source, payload)
        source.seek(0)
        subprocess.run(
            [*RUN, BASE, "bash", "-ec", BUILD_LAYER],
            stdin=source,
            stdout=dest,
            check=True,
            timeout=240,
        )
