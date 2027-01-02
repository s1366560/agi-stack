#!/usr/bin/env bash
set -euo pipefail
npm install --prefix "$RUNNER_TEMP/desktop-lsp" --ignore-scripts --no-audit --no-fund pyright@1.1.407
# The desktop uses a login shell. Stage the actual JS files in the
# read-only system tool tree, not a symlink back into the runner's temp area.
tool_dir=$(sudo mktemp -d /usr/local/lib/agistack-pyright.XXXXXXXX)
sudo cp -R "$RUNNER_TEMP/desktop-lsp/node_modules/pyright/." "$tool_dir/"
sudo chmod 755 "$tool_dir"
sudo ln -s "$tool_dir/langserver.index.js" /usr/local/bin/pyright-langserver
bash -ilc 'test "$(readlink -f "$(command -v pyright-langserver)")" = "$1/langserver.index.js" && command -v node' bash "$tool_dir"
