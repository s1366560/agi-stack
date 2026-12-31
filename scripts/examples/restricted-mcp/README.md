# 受限 MCP 单包示例

`example.echo` 提供一个 `echo` 工具。进程只通过标准输入输出交换 JSON-RPC 消息，支持初始化、工具发现和调用。它依赖 `agistack.mcp` 以及支持 `host_port:restricted_stdio` 的桌面宿主。只有支持对应受限执行环境的 Linux 宿主才能启动它。

## 本地构建和验签

从仓库根目录执行以下命令。示例使用临时目录和测试密钥，不会更改仓库的受信任发布者。

```bash
set -euo pipefail
cargo build --locked -p agistack-plugin-cli
cli="${CARGO_TARGET_DIR:-target}/debug/agistack-plugin"
work="$(mktemp -d)"
cp -R scripts/examples/restricted-mcp "$work/echo"
node scripts/build-restricted-mcp.mjs "$work/echo" --install
"$cli" plugin check "$work/echo" --strict
"$cli" plugin pack "$work/echo" --locked --out-dir "$work/dist"
pkg="$work/dist/example.echo-1.0.0.agipkg"
"$cli" plugin keygen --out "$work/test.key"
node -e 'const fs = require("node:fs"); console.log(JSON.stringify([fs.readFileSync(process.argv[1], "utf8").trim()]))' "$work/test.pub" > "$work/trust.json"
"$cli" plugin sign "$pkg" --key "$work/test.key"
"$cli" plugin verify "$pkg" --trusted-keys "$work/trust.json"
"$cli" plugin payload-digest "$pkg" --trusted-keys "$work/trust.json"
```

默认构建从 `program/Cargo.toml` 和 `program/Cargo.lock` 读取源码及锁定依赖。`--install` 通过 rustup 安装两套 Linux musl 标准库。已安装时可以省略。构建器检查静态 ELF 格式和目标架构，签名覆盖两个程序以及清单。重复构建请使用新的临时目录，避免混入旧产物。

在 Linux 开发机上，`--target linux-x86_64` 或 `--target linux-aarch64` 可只构建一个目标，当前架构需有静态 C 库。运行 `node --test --test-name-pattern='single restricted' scripts/lib/plugin-programs.test.mjs` 可验证当前架构的 MCP 消息与临时签名。该测试直接运行示例程序，不验证宿主的进程隔离。

## 单包发布

非官方包可使用 `plugin-release.yml`，输入目录 `scripts/examples/restricted-mcp` 和标记 `example.echo@1.0.0`。发布前先为自己的插件更换 ID、版本和发布者。正式环境只使用已配置的可信发布密钥。

官方插件在 `plugins/agistack.<name>/` 下使用同一结构，通过 changeset 和统一发布流程选择该插件。Linux 两套产物齐备后才能发布。版本升级时保留历史签名包，回退按原始摘要选择旧版本。

## 宿主验证

构建桌面宿主、插件运行器和独立 CLI 后，在 Linux 上运行 `node --test tests/e2e/plugin_restricted_stdio.mjs`。测试使用隔离的桌面配置和临时密钥，检查未受信任发布者能否被拦截。具备 Bubblewrap 和可用命名空间时，测试还会对照程序摘要、工具描述和实际回显。隔离不可用时，预期安装失败，工具不会出现在 MCP 列表里。
