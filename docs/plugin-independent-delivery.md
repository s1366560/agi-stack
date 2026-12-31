# 插件独立发布与退役

## 发布边界

同一仓库可以单独编译、验签和发布一个插件。宿主已经支持包要求的能力、协议和运行方式时，更新该插件无需重新发布宿主。引入新的宿主能力时，先交付支持该能力的客户端。市场发布任务会核对已发布的签名客户端，未满足的版本继续延期。

首个迁移对象是 [agistack.ptc-wasm](../plugins/agistack.ptc-wasm/agistack-plugin.toml)。工具发现、参数处理和结果转换随 Wasm 包发布。宿主提供受限的脚本执行能力并检查本次调用可用的回调。旧包使用的服务适配器由 `legacy-ptc` 特性保留。默认构建仍包含其他业务适配器，[适配器列表](../apps/guest-adapters/Cargo.toml)和 [Web 组合代码](../apps/web/src/plugins/packages/composition.ts)可用于核对尚未迁出的功能。

### 现状和剩余约束

首批迁移后的 25 份第一方清单中，23 个为 Wasm 模块、2 个为 MCP。16 个 Wasm 模块仍请求宿主业务服务，只有 PTC 使用新契约。统计运行方式时应同时检查权限和 Cargo 特性。只看 `runtime.kind` 会低估更新宿主的频率。

| 发现的问题 | 本次处理 | 仍需注意 |
| --- | --- | --- |
| 打包工具依赖完整宿主，发布范围受整个变更文件影响 | [独立 CLI](../apps/plugin-cli) 和 [发布范围选择](../scripts/plugin-governance/changesets.mjs) 允许按插件或组处理 | 官方包仍经统一版本分配和串行发布。增加宿主能力须先发布支持它的客户端 |
| 28 条依赖中 25 条指向能力，旧声明均未限制提供方包版本 | [运行时](../crates/runtime/src/plugin.rs) 和 [发布规划](../scripts/plugin-governance/release-dependencies.mjs) 校验提供方版本与协议 | 旧依赖不会被自动赋予协议版本。应先迁出提供方并发布协议，再让消费者声明协议要求 |
| 原有热替换要求前后服务相同 | [切换事务](../crates/plugins/src/lifecycle/install/parallel.rs) 识别受支持的首次迁移，按实例排空并复查签名与权限 | Bot Agent Bridge 仍依赖私有会话、审批和持久化委派，须先把这些能力拆成受控接口，不能直接删掉服务权限 |
| Web 组合中有 11 个指定插件的入口 | [视图 Provider](../apps/web/src/host/frame/guestProvider.tsx) 支持包内绑定 | 原有会话、独立页面和工作流等专用桥仍由宿主控制 |
| 发布历史、市场展示、运行时加载和卸载语义不同 | [市场策略校验](../crates/plugins/src/market_index/release_policy.rs) 和 [本地清理](../crates/plugins/src/lifecycle/uninstall/retirement.rs) 分开执行 | 清理本地凭据不能替代外部系统的令牌吊销。集群控制面见 [RFC 0001](rfcs/0001-cloud-multi-replica-plugin-persistence-and-sync.md) |

原生辅助程序沿用签名包内的平台程序和受限 MCP 启动路径。`rust-process` 运行的是隔离进程内的 Wasm。当前没有开放任意本地可执行文件作为 v3 后端。

### 单包构建

以下命令在仓库根目录执行。准备与项目一致的 Rust、Node.js、pnpm 和 wasm32-unknown-unknown 目标。临时密钥只用于本地验证。

```bash
cargo build --locked -p agistack-plugin-cli -p agistack-plugin-host
cli=./target/debug/agistack-plugin
work=$(mktemp -d)
"$cli" pack plugins/agistack.ptc-wasm --locked --out-dir "$work/releases"
pkg=$(find "$work/releases" -name '*.agipkg' -print -quit)
"$cli" keygen --out "$work/test.key"
"$cli" sign "$pkg" --key "$work/test.key"
"$cli" verify "$pkg"
"$cli" payload-digest "$pkg"
"$cli" publish "$pkg" --key "$work/test.key" --target "dir://$work/store" \
  --base-url https://example.org/plugins --sign-index \
  --index-out "$work/site/index.json" --v3-output "$work/site/v3/index.json"
"$cli" index-verify "$work/site/v3/index.json"
```

- 新项目使用 `agistack-plugin init example.notes --template rust-wasm-v3`。单独工作区需要先生成自己的 Cargo.lock，仓库内的插件使用仓库锁文件。生产打包启用 `--locked`，同时检查清单、后端和 UI 版本。现有 `agistack-host plugin` 命令继续可用。
- 仓外开发时，若本机没有可用的已发布 SDK，可设置 `AGISTACK_SDK_ROOT` 指向这份仓库。先执行 `agistack-plugin check example.notes --strict`，确认生成并保留 `backend/Cargo.lock`，再执行锁定构建。离线构建需要一份已解析且本机已有依赖缓存的锁文件。
- `verify` 校验内容及签名。配置 `--trusted-keys` 才能要求签名来自指定信任源。安装并行包始终要求本机信任该发布者。临时签名不会自动获得宿主信任。
- `archive_sha256` 标识归档原始字节，`checksums_sha256` 用于比较相同版本的有效载荷。安装目录摘要、审批绑定和这两个摘要各有用途，不可混用。不要用 `--overwrite` 改写已发布版本。

### 选择发布范围

普通变更只提交源码和 `.changesets/*.json`。统一发布流程分配正式版本，保留未选中、需先更新客户端或尚未完成的变更。以下命令只生成计划，比较候选目录和已发布目录中同名、同版本的归档。历史包需要通过仓库配置的发布者验签。

```bash
node scripts/plugin-governance/cli.mjs plan --base-ref "$BASE_SHA" \
  --plugin agistack.ptc-wasm --published-dir "$PUBLISHED" \
  --candidate-dir "$CANDIDATES" --format json
```

原子发布组使用 `--release-group <name>` 替代 `--plugin <id>`。同一份 changeset 中的无关插件可以分开发。显式分组的成员不可被单独选中。发布组约束版本规划与发布范围。客户端批量安装在同一把队列锁下检查冲突并整体入队，之后逐个提交，后续任务失败不会撤销已经成功的安装。

[发布 PR 编排](../scripts/plugin-governance/release-pr.mjs)的 `orchestrateReleasePr` 接受同样的 `pluginId` 或 `releaseGroup` 选择。相同计划重跑时复用已有 PR。遇到其他范围的待审 PR 会返回 `BLOCK_RELEASE_PR_PENDING`，已合并计划尚未发布则返回 `BLOCK_RELEASE_PLAN_PENDING`。先完成该次发布，再从最新主分支重新规划。此约束保护串行更新的市场状态，不要求重发宿主。

发布时按平台收齐选中 MCP 插件的全部变体，再签一个归档。若远端已存在同版本发布，流程核对发布者、归档和有效载荷，只复用一致的结果。部分上传后中断时，重跑同一计划补齐缺失项，全部验证通过后再切换索引。GitHub Release 和市场索引属于不同系统，中断时可能已经存在未被索引收录的归档。

## 包契约

`schema_version = "3.0"` 使用签名的 `sdk_api_version = "3.0.0"` 和 `delivery`。继续复用现有 .agipkg 容器和 Wasm 调用传输。旧清单不写入 delivery。新包必须启用并行安装，不允许直接依赖 `host.service.*` 业务适配器。

```toml
schema_version = "3.0"
id = "example.notes"
name = "Notes"
version = "1.0.0"
provides = ["capability:notes"]
dependencies = [{ target = "capability:search", version_range = "^1.4.0" }]

[runtime]
kind = "wasm_module"
entry = "backend/plugin.wasm"
parallel = true

[delivery]
abi_major = 3
data_read_min = 1
data_read_max = 2
data_write = 1
provides = { "capability:notes" = 1 }
requires = { "capability:search" = 2 }
```

| 条件 | 运行时含义 |
| --- | --- |
| permissions | 能否调用受保护的操作。新增授权仍须审阅 |
| compatibility | 宿主 API、平台、Profile、必需能力与服务契约 |
| dependencies.version_range | 提供方包的版本范围 |
| delivery.requires 和 provides | 精确覆盖声明的 capability 依赖和输出，协议主版本必须匹配同一个提供方 |
| data_read_min、data_read_max、data_write | 可读范围含两端，必须能读自己的写入版本。并存和回退都要求双向可读 |

旧包按数据版本 1 处理。升级存储格式时，先发布同时读 1 和 2、仍写 1 的版本。确认存量读者和回退目标均兼容后才写 2。超出范围的迁移会被拒绝，系统不会自动转换业务数据。

### UI 组合

普通视图可以在包自己的 ESM 入口声明局部 Provider，键是清单里的视图 ID。宿主只解析当前授权视图对应的本地导出。该绑定在沙箱内取得当前插件的 SDK 和重新连接通知，不会取得专用页面桥或其他插件的导出。已有宿主指定的专用适配器和包级 provider 优先。

```ts
export const agistackUi = {
  sdkVersion: 1,
  views: { notes: NotesView },
  ports: {
    version: 1,
    bindings: { NotesProvider },
    viewProviders: { notes: 'NotesProvider' },
  },
} as const
```

导航分组、标题、图标、说明和排序可随版本变化。standalone 与普通页面之间的转换、入口、渲染器和设置契约变化仍需单独处理。

## 切换与回退

1. 核对当前版本、可信发布者、变更权限、依赖、数据读写和保留槽。首次从宿主服务迁到独立 Wasm 时，要求同一可信发布者，且公开路由、事件、依赖、设置、投影和 UI 入口保持兼容。
2. 宿主仅关闭被替换实例的调用入口，等待正在运行的调用结束。默认最多等待 30 秒。失败、取消或超时会重新开放旧实例。已经提交的操作不能再报告为取消。
3. 常规兼容更新沿用双版本机制。旧任务和界面仍持有旧版时，不能回收被占用的槽位。回退绑定当前发布修订号，重新检查旧包、发布者、权限和数据契约。普通安装请求不能绕过降级限制。
4. 已迁移 PTC 的部署可用 `cargo build --locked -p agistack-host --no-default-features --features native-ports,legacy-plans` 验证移除适配器后的构建。仍需回退到 2.1 的环境保留 `legacy-ptc`。退出前先排查活动、禁用、待修复及回退槽中对旧服务的引用。

### 在本机验证切换

在已安装工作区依赖的 Linux 环境中执行下列命令。测试使用临时密钥、独立的桌面数据目录、本地模拟模型和真实终端。首次运行需要编译多个插件版本。

```bash
cargo build --locked -p agistack-host -p agistack-plugin-host
AGISTACK_HOST_BIN="$PWD/target/debug/agistack-host" \
AGISTACK_PLUGIN_WASM_TARGET_DIR="$PWD/target/plugin-wasm" \
node --test tests/e2e/plugin_workspace_upgrade.mjs
```

[工作区用例](../tests/e2e/plugin_workspace_upgrade.mjs)会先验证未审批的安装被拒绝，再检查升级和回退后授予及撤销的权限、实际脚本输出、终端和宿主进程。排空期间的流式响应、取消等待和并发访问由[运行时测试](../crates/runtime/src/upgrade/drain.rs)覆盖。可以单独执行 `cargo test --locked -p agistack-runtime --lib drain`。

## 市场与本地退役

[市场策略](../plugins/market-policy.json)按 plugin_id、version 和 archive_sha256 指定归档，另需 state 和非空 reason。发布历史保留。v1 继续应用兼容上限，v2 仅包含旧格式，v3 同时包含旧格式和新格式，携带签名策略。官方源首次获取 v3 遇到 404 或 410 可读取签名 v2。见过有效 v3 后保留已签名的原文并拒绝回退到旧索引。自定义源不能撤销其他发布者的本地包。

| 状态 | 市场展示 | 官方包在已同步策略的宿主上 |
| --- | --- | --- |
| 未列入策略 | 展示 | 正常安装和加载 |
| deprecated | 展示 | 仍可使用 |
| withdrawn | 隐藏 | 阻止安装及再安装，已装版本可继续加载 |
| revoked 或 retired | 隐藏 | 阻止新安装和重新加载。已运行实例需要单独停用或卸载 |

卸载默认保留业务数据，清除凭据和授权。清理未完成时记为 cleanup_pending，重启会重试。完成后记为 retained，重装需要核对数据所有者与可读范围。删除保留数据是独立操作。删除中断时记为 deletion_pending，继续按原代次重试。

管理接口沿用宿主 API 前缀，要求平台超级管理员并通过插件和授权管理权限检查。

| 相对路径 | 操作 |
| --- | --- |
| GET /plugins/retirements | 查询代次、状态、租户数、键数和数据范围 |
| POST /plugins/{id}/retirement/{generation}/retry | 重试该代次的清理 |
| DELETE /plugins/{id}/data | 请求体必须包含 confirm_plugin_id、generation、expected_tenants、expected_keys。预览过期则重新读取 |

受管理数据的边界以 API 返回的 data_scope 为准。外部 SaaS 数据、手工创建的文件、共享数据库和备份不因本地删除自动销毁。多副本共享持久层尚未接入集群级退役协调时，管理器拒绝本地单方面退役。不得通过多台机器分别删除来规避这项检查。
