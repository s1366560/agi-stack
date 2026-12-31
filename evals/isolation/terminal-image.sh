#!/bin/bash
# Invoked in an isolated, network-disabled runsc builder with verified inputs on stdin.
set -euo pipefail
mkdir -p /app /data /home/agent /tmp/input /logs/verifier
tar -C /tmp/input -xf -
cd /tmp/input
export PIP_DISABLE_PIP_VERSION_CHECK=1 PIP_NO_INDEX=1 PIP_ROOT_USER_ACTION=ignore
export PYTHONDONTWRITEBYTECODE=1 OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1
if [ -d debs ]; then
    for file in debs/*.deb; do dpkg-deb -x "$file" /; done
    ldconfig
    if test -x /usr/bin/gcc; then ln -sf /usr/bin/gcc /usr/bin/cc; fi
fi
python -m pip install --no-cache-dir --no-compile --no-deps wheels/*.whl >&2
if [ -e wheels/planarity-0.6.tar.gz ]; then
    python -m pip install --no-build-isolation --no-cache-dir --no-compile --no-deps wheels/planarity-0.6.tar.gz >&2
fi
envdir=/tmp/input/tasks/$1/environment
case "$1" in
    build-cython-ext)
        mkdir /opt/pyknotid
        tar -xzf pyknotid.tar.gz --strip-components=1 -C /opt/pyknotid
        cd /opt/pyknotid
        git init -q
        git add --all
        GIT_AUTHOR_DATE=2025-01-01T00:00:00Z GIT_COMMITTER_DATE=2025-01-01T00:00:00Z \
          git -c user.name=offline -c user.email=offline@localhost commit -qm 'Archive snapshot of upstream 0.5.3'
        git tag 0.5.3
        git config --system url.file:///opt/pyknotid.insteadOf https://github.com/SPOCKnots/pyknotid.git
        git config --system --add safe.directory /opt/pyknotid
        # This one exercise explicitly requires installation into the disposable system Python.
        chown 65534:65534 /usr/local/lib/python3.13/site-packages /usr/local/bin
        ;;
    chess-best-move)
        install -Dm644 noto.ttf /fonts/noto.ttf
        cd /app
        python "$envdir/make.py" >&2
        ;;
    cobol-modernization)
        cp -r "$envdir"/{src,data} /app/
        cobc --version >&2
        ;;
    constraints-scheduling)
        cp "$envdir"/inputs/* /app/
        ;;
    financial-document-processor)
        cp -r "$envdir"/documents /tmp/original_documents
        python "$envdir/randomize_filenames.py" >&2
        tesseract --list-langs >&2
        ;;
    gcode-to-text)
        gzip -dc "$envdir/text.gcode.gz" > /app/text.gcode
        tesseract --list-langs >&2
        ;;
    log-summary-date-ranges)
        python "$envdir/log_generator_deterministic.py" >&2
        ;;
    multi-source-data-merger)
        cp -r "$envdir"/data/* /data/
        python -c 'import pyarrow, pandas'
        ;;
    path-tracing)
        cd /app
        gcc -o orig "$envdir/orig.c" -lm
        ./orig >&2
        test -s image.ppm
        ;;
    cancel-async-tasks) ;;
    *) exit 2 ;;
esac
chown -R 65534:65534 /app /data /home/agent
cd /
# Do not copy task setup code, build caches, device nodes or runtime-specific files.
tar -cf - --exclude=etc/hostname --exclude=etc/hosts --exclude=etc/resolv.conf \
  --exclude=usr/share/doc --exclude=usr/share/man --exclude=usr/share/locale \
  --exclude=usr/share/info --exclude=var/cache/apt --exclude=root/.cache \
  app data home logs opt bin boot etc lib lib64 media mnt root run sbin srv usr var \
  $([ -d fonts ] && echo fonts || true) --no-recursion tmp
