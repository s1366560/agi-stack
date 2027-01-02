# 插件独立发布与退役

## 发布边界

同一仓库可以单独编译、验签和发布一个插件。宿主已经支持包要求的能力、协议和运行方式时，更新该插件无需重新发布宿主。引入新的宿主能力时，先交付支持该能力的客户端。市场发布任务会核对已发布的签名客户端，未满足的版本继续延期。

[PTC](../plugins/agistack.ptc-wasm/agistack-plugin.toml) 和 [Bot Agent Bridge](../plugins/agistack.bot-agent-bridge/agistack-plugin.toml) 采用 v3 契约。PTC 在隔离的 Wasm 进程里完成工具发现、参数处理和结果转换，由宿主的 `host.ptc.eval` 验证脚本执行及回调。Bridge 的委派状态机、审批、进度和结果随 Wasm 发布，宿主校验原始身份、权限和任务归属。

### 代码边界与发布影响

第一方目录包括 Wasm、MCP 和声明式包。当前清单均启用并行安装，不请求 `host.service.*`。新装的默认宿主不编译插件 backend。历史包通过显式的兼容特性使用旧服务。判断一次变更是否需要重发宿主时，应同时核对[资源端口](../crates/plugin-abi/src/manifest/resource_ports.rs)、清单权限和客户端已公布的能力。

| 变更 | 负责校验的代码 | 发布影响 |
| --- | --- | --- |
| 单插件后端、UI 或包内程序 | [独立 CLI](../apps/plugin-cli) 和 [发布范围选择](../scripts/plugin-governance/changesets.mjs) | 单独分配版本、构建和签名。统一市场索引串行更新 |
| 依赖关系和能力协议 | [运行时](../crates/runtime/src/plugin.rs) 和 [发布规划](../scripts/plugin-governance/release-dependencies.mjs) | 先发布提供方，再由消费者要求协议。旧提供方可用明确的插件 ID 和包版本范围过渡 |
| 首次去掉宿主服务依赖 | [切换事务](../crates/plugins/src/lifecycle/install/parallel.rs) 和 [集群规则](../crates/plugins/src/cluster_sync/delivery.rs) | 只对该插件排空。新宿主接口先行，旧适配器保留到回退窗口结束 |
| Web 专用入口 | [签名绑定](../crates/plugin-abi/src/manifest/ui/binding.rs) 和 [Web 权限边界](../apps/web/src/plugins/packages/surfacePolicy.ts) | 现有角色内更换包内入口可独立发版，新增特权角色涉及宿主 |
| 市场下架、停用及删除 | [签名策略](../crates/plugins/src/market_index/release_policy.rs)、[本地退役](../crates/plugins/src/lifecycle/uninstall/retirement.rs) 和 [PG 事务](../crates/storage-pg/src/plugin_registry/retirement.rs) | 分开控制新装、运行及数据保留。策略变更不重写历史包 |

### Wasm 和宿主的分工

每个 v3 资源请求都要在清单里声明对应的 `host_port:…:v1` 和必需权限。宿主在安装时匹配包、实例和授权，在调用时核对活跃代次。私有资源不经过公共事件总线。需要原始路由或事件的操作由宿主保存身份及输入，校验操作选择，并在产生副作用前消费一次调用凭据。宿主在处理流、工具和会话时可以向同一代 Wasm 请求不带宿主导入的策略计算。

| 插件 | 随签名包发布 | 宿主提供的能力 |
| --- | --- | --- |
| dev-workspace | 工作区请求、终端参数和会话清理 | 挂载路径、Git、PTY 和终端连接 |
| tools-workspace | 工具目录、请求和结果策略 | 沙箱和受限网络操作 |
| mcp | 工具发现、调用策略和响应格式 | 连接、权限、凭据和租约 |
| llm-router | 模型协议、流式结果、目录查询、探测过滤、排序、分页和回退选择 | 模型连接、凭据、绑定和探测 |
| agent-runtime | 命令准入、项目标识、起步建议、预设、标题提示词和恢复决策 | 会话执行、日志、附件和并发控制 |
| bot | 对话、委派、审批和任务推进 | 工作日志、调度租约、工具访问和用量 |
| bot-acp | ACP 握手、消息和审批 | 受限双工端点和进程 |
| cloud-sandbox | 配置、探测和提供方选择 | 沙箱提供方、配额和密钥 |
| cloud-edge | 设备操作、目标选择和调度策略 | 设备连接、隧道、任务回执和转发 |
| cua | 技能目录、激活和操作选择 | 设备同意、输入仲裁和签名助手 |
| opensky | 桌面命令、语音提示词和工具声明、工作流 DSL、编辑、消歧和流式显示 | 授权、窗口、录制、语音和工作流执行 |
| evals | 评测命令准入、请求校验和界面 | 绑定原请求的 Cloud 控制面传输、租户身份和凭据 |

[模型目录](../plugins/agistack.llm-router/backend/src/catalog.rs)由当前请求所属的 Wasm 版本选择展示项并给出排序键与数量上限。宿主按批投影公开元数据，拒绝重复或越界的行号，合并后才应用全局上限。Agent 和 Evals 可以在清单中新增经授权的纯 Wasm 路由，仍需声明并取得路由注册权限。扩展路由不能向原生端口借用其他路由的身份或操作。

宿主返回实时探测的配对行号和不含模型名称的顺序信息。LLM Router 负责成功分支的选择、排序和去重，宿主校验索引范围并负责连接、鉴权与密钥。Agent 在获准枚举工作区时才能匹配包内声明的标识文件，最多 16 个简单文件名。

录制 OpenSky 工作流时，宿主过滤动作内容，签名包生成并编译草稿。若脱敏、空白规范化或截断会改变控件名，[录制器](../crates/desktop-assistant-resources/src/learning.rs)不把处理后的名称用作点击目标。滚动保留两个方向的分量。当前工作流只支持垂直滚动，含水平分量的动作无法保存为可回放步骤。

端口以及受保护的操作集合也有兼容边界。修改能力实现、增加宿主尚不支持的操作或扩大受信任范围，仍需先发布宿主。CUA 助手和 Opensky 桌面程序沿用各自的签名程序、包标识和平台校验，不开放任意原生插件入口。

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

### 单包和产品下载

市场可将独立模块组合成产品下载项。Agent、Plan 的 `.agibundle` 从签名的 v3 索引选择各成员的稳定版本，逐包核对签名和摘要，再签名分发。成员沿用各自的版本，升级一个成员无需重发同组模块。Automations 的 `.agipkg` 内嵌两个签名组件，更新组件会触发重新封装。下载页在任一选定成员被下架时隐藏整个产品，其他可用模块仍可从索引单独获取。

用 `agistack-plugin bundle <signed-dir> --out-dir <new-dir> --key <publisher.key>` 构建离线产品。用 `agistack-plugin verify <distribution.agibundle> --trusted-keys <keys.json>` 校验来源。涉及本地配置和账本的 `plugin migrate` 由 `agistack-host` 持写锁执行，不能在同一配置运行时并行迁移。

### 选择发布范围

普通变更只提交源码和 `.changesets/*.json`。统一发布流程分配正式版本，保留未选中、需先更新客户端或尚未完成的变更。以下命令只生成计划，比较候选目录和已发布目录中同名、同版本的归档。历史包需要通过仓库配置的发布者验签。

```bash
node scripts/plugin-governance/cli.mjs plan --base-ref "$BASE_SHA" \
  --plugin agistack.ptc-wasm --published-dir "$PUBLISHED" \
  --candidate-dir "$CANDIDATES" --format json
```

原子发布组使用 `--release-group <name>` 替代 `--plugin <id>`。同一份 changeset 中的无关插件可以分开发。显式分组的成员不可被单独选中。发布组约束版本规划与发布范围。客户端批量安装在同一把队列锁下检查冲突并整体入队，之后逐个提交，后续任务失败不会撤销已经成功的安装。

用[发布 PR 命令](../scripts/plugin-governance/github-release-pr.mjs)预览所选插件的版本、依赖与发布范围。候选包使用与已发布包相同的版本号，以便比较有效载荷。可传 `--client-releases <file>` 指定已验证客户端发布证明的 JSON 数组。

```bash
node scripts/plugin-governance/cli.mjs release-pr --plugin agistack.bot \
  --published-dir "$PUBLISHED" --candidate-dir "$CANDIDATES" \
  --plugin-cli ./target/debug/agistack-plugin
```

默认只在本地预览。实际创建发布 PR 时，在与官方 `origin/main` 同步且工作区干净的 `main` 上运行同一命令并加 `--write`，需要 Git 推送和 GitHub CLI 创建 PR 的权限。命令核对官方索引签名、账本和已打开的发布 PR，可用 `--release-group <name>` 选择一个发布组。此步骤无需市场签名私钥。

相同计划重跑时复用已有 PR。遇到其他范围的待审 PR 会返回 `BLOCK_RELEASE_PR_PENDING`，已合并计划尚未发布则返回 `BLOCK_RELEASE_PLAN_PENDING`。先完成该次发布，再从最新主分支重新规划。此约束保护串行更新的市场状态，不要求重发宿主。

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

### Wasm 异步委派

有长时操作的插件可以声明 `execution = "process"` 和 `activation = "on_request"`。Bridge 的签名清单用 `delivery.delegations."bot.agent.v1"` 约束来源、直接依赖、受保护权限及请求主题。宿主核对原始执行身份、Bot 调用权、Agent 写权限和插件日志权限。普通路由、其他事件及没有匹配授权的插件无法借用该日志权限。

同时声明 `host_port:task`、`host_port:task_request:v1` 及实际使用的权限。通过 `host.task` 的 `request_start` 提交请求，`request_poll` 取结果，`request_call` 向同一服务发出跟进请求，`request_ack` 释放终态。父请求已完成但尚未确认时，子请求可用 `parent_task_id` 继承原执行上下文。先拿到子请求的启动确认，再释放父请求。相同任务号不能改变请求内容。超时上限为一小时，终态最多保留五分钟。取消通知只用于请求停止，最终状态取自原请求。宿主重启后用业务日志恢复，不能凭内存中缺少任务就再次发送消息。

### 并发写入插件日志

同一用户的多个任务共用日志修订号。[Workflows](../plugins/agistack.workflows/backend/src/guest/journal.rs) 首次写入时按整份日志的修订号提交。只有在 `journal_load` 返回 `channel_compare=true` 时，才使用 `expected_channel_seq` 核对首条记录所属类别和通道的最新序号。PostgreSQL 在同一笔事务内锁住当前用户的插件日志，再核对该通道的序号，为本批记录分配新序号。其他通道的提交不会占用该任务的重试次数。插件用返回的 `committed_revision` 继续写入，原业务步骤不会重跑。

这条路径只允许在同一通道追加记录。共享状态必须保持不变，不能同时裁剪日志。提交仍受原有授权、策略准入和到期时间约束。采用整份日志比较的存储适配器在发生写入冲突后重新读取共享状态和通道，再决定是否重试。更新调度状态等整份日志的变更仍需按原修订号提交。旧宿主或旧插件继续使用原有的整份日志比较方式。

### 受限原生进程

[原生示例](../scripts/examples/restricted-mcp) 使用 Linux 桌面端签名 MCP stdio。需要已启用 MCP、可用的 `/usr/bin/bwrap`、用户命名空间和 `host_port:restricted_stdio`。下例构建 Linux x86_64 变体，正式发布还要构建 AArch64。构建脚本检查目标架构与静态 ELF，程序按目标写入签名包。

```bash
work=$(mktemp -d)
cp -R scripts/examples/restricted-mcp "$work/echo"
node scripts/build-restricted-mcp.mjs "$work/echo" --target linux-x86_64 --install
./target/debug/agistack-plugin pack "$work/echo" --locked --out-dir "$work/releases"
```

签名和验证沿用单包流程。宿主对每次启动读取的程序字节重新验摘要，只向受限进程提供只读可执行映像和标准输入输出。它没有工作区挂载、网络、环境变量透传或程序路径覆盖，禁止派生进程并限制内存、CPU 时间和响应大小。隔离失败则停止启动。历史 v2 程序在升级或回退时沿用原契约。

在开启用户命名空间的 Linux 环境里，可用静态探针检查沙箱中的进程、网络、文件和资源限制。

```bash
work=$(mktemp -d)
cc -static -s crates/mcp/tests/fixtures/restricted-probe.c -o "$work/probe"
AGISTACK_RESTRICTED_PROBE="$work/probe" cargo test --locked -p agistack-mcp --lib restricted -- --include-ignored
```

### Browser 与 LSP 的桌面进程

[Browser](../plugins/agistack.browser/agistack-plugin.toml) 和 [LSP](../plugins/agistack.lsp/agistack-plugin.toml) 的 v3 包要求 Desktop 的 `host_port:desktop_stdio:v1`。发布时各自签入 Linux、macOS 和 Windows 的 x86_64、AArch64 六个变体。包名、服务器名、程序名、默认设置和 `desktop_profile` 必须匹配。清单不能添加启动参数、环境变量、工作目录或启动器路径。每次启动都重新核对程序摘要，使用独立的环境变量白名单，并限制单帧响应为 4 MiB。

- Browser 的桥接地址须为本机回环 WebSocket。桌面隔离浏览器的票据只用于默认地址映射出的专用端口。运维配置的桥接凭据另需匹配已配对的程序摘要和原地址。
- LSP 的目录与修订号来自工作区租约。可选择本机可信语言服务器和语言，禁止用工作区内的程序作为启动命令。未挂载工作区、未安装语言服务器或浏览器尚未就绪时，可通过插件的 `/status` 查看原因。替换健康实例时，新程序必须能建立连接。
- 每次启动 LSP 都会分配独立的临时主目录，供语言服务器创建工作文件，回收实例时清理。Linux 启用 Landlock 时，Pyright 等脚本型工具的解释器、实际脚本和依赖也须位于可读的系统工具目录或工作区外受信任的 PATH 目录。单独把指向其他位置的符号链接放入 PATH 无法授予目标目录的读取权限。自动发现显示 `selected` 后，仍需调用一次定义跳转等操作来验证服务器能启动。

[启动器](../crates/mcp/src/stdio/desktop.rs)按操作系统执行以下限制。部署前仍需信任原生程序发布者和本机语言服务器。

| 操作系统 | 执行限制 |
| --- | --- |
| Linux | 设置 `no_new_privs`、文件大小和描述符上限，退出时回收进程组。内核支持 Landlock 时限制可读路径和文件写入。ABI 4 起禁止 LSP 的 TCP 连接，Browser 仅允许连接指定 TCP 端口。Landlock 按端口过滤，回环地址校验由启动器执行 |
| macOS | 通过 `sandbox-exec` 限制文件访问。Browser 只可连接指定本机端口，LSP 禁用网络，允许派生语言服务器 |
| Windows | Job Object 限制进程数并随会话关闭回收进程。文件和网络权限仍取决于当前 Windows 账户与系统策略 |

### UI 组合

包可以在 `[ui]` 中声明 `binding = { version = 1, role = "standalone", target = "view", key = "workspace", provider = "StandaloneProvider" }`。示例角色归 Bot 包所有。宿主按已授权清单组装视图，Web 校验角色归属、目标和导出。旧包没有绑定时使用原有入口。显式绑定无效时拒绝加载。改动旧客户端不认识的入口时，需在 `compatibility.required_capabilities` 加入 `ui:binding:v1`。

Agent 会话和 Bot 独立页面分别按 `chat`、`standalone` 角色解析签名清单中的 `key`。即使包里还保留旧视图，新入口也按绑定选择视图。[已有页面和会话](../apps/web/src/plugins/packages/navigationAssembly.ts)在授权有效时沿用租约中的视图和模块。[浏览器用例](../tests/e2e/plugin_bound_views_ui.mjs)保留新旧视图，让旧入口主动报错，并检查会话连接与 Bot 启动。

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
2. 宿主仅关闭被替换实例的调用入口，等待正在运行的调用结束。默认最多等待 30 秒。失败、取消或超时会重新开放旧实例。若旧版本尚不支持并行安装，首次切换同样需要排空，但不会为它创建并行回退槽。已经提交的操作不能再报告为取消。
3. 常规兼容更新沿用双版本机制。旧任务和界面仍持有旧版时，不能回收被占用的槽位。回退绑定当前发布修订号，重新检查旧包、发布者、权限和数据契约。普通安装请求不能绕过降级限制。
4. 集群把升级审批和版本一起入队。执行副本验证签名及解包后的目录绑定，按当前安装和已授予权限重建预览，检查通过后用期望修订号提交目标配置。普通下载校验使用归档摘要。各副本独立验证并排空，切换期间可能短时运行不同版本，因此数据契约仍须双向可读。

### 市场预检与宿主准入

[发布规划](../scripts/plugin-governance/release-dependencies.mjs)、[发布 PR 预览](../scripts/plugin-governance/candidate-index.mjs)和[合并索引检查](../scripts/check-market-publication.mjs)使用同一套 JavaScript 依赖规则。已发布版本从签名索引读取依赖元数据，缺失时由 Rust CLI 从已验签归档提取。预览读取待签名候选包，正式上传前用已签名候选包重新生成索引并检查。只有本地源码时，离线计划无法证明远端归档可复用。签署组合包前还须核对复用成员的远端可用性和摘要。

- 全新安装要求整条依赖链能在同一操作系统和宿主配置下运行。包版本范围和能力协议必须由同一个提供方满足。
- 原地更新从上一可见版本和保留包出发。[离线检查](../scripts/plugin-governance/release-transitions.mjs)按平台枚举可同时启用的提供方组合，保留已绑定的提供方。已满足的可选依赖参与环检测。市场中的备选包不能代替已安装的绑定。
- 批次须有逐包切换的可行顺序。每一步都检查必需依赖、独占能力、请求处理器和依赖环。新增必需依赖须先准备兼容的提供方。其余绑定保持不变时，可按相反顺序回退。

静态市场看不到本机混装的历史版本、实例和授权。提交前，[Rust 宿主](../crates/plugins/src/lifecycle/install/parallel_checks.rs)独立校验已启用插件的依赖关系。[动态 Cloud](../crates/plugins/src/cluster_sync/dependencies.rs)先在预检中替换包清单，再展开全部启用实例，并核对并存会话版本的接口与权限。升级、回退和批量启停都要检查依赖实例别名的消费者。不兼容时拒绝提交，期望修订保持不变。

[签名市场用例](../tests/e2e/lib/delivery_cycle.mjs)和[双向切换用例](../tests/e2e/lib/delivery_transitions.mjs)用同批归档对照发布端与宿主的决定，覆盖备选提供方掩盖的环、平台不相交、独占能力互换和新增能力冲突。允许的批次实际逐包升级并逆序回退。

### 宿主适配器退出

Linux AppImage、其他桌面发行包和 Cloud 运行镜像默认关闭旧业务适配器。仍在使用旧服务的部署应先用兼容宿主完成排空和首次迁移。可在原代码版本执行 `cargo build --locked --release -p agistack-host -p agistack-plugin-host --features agistack-host/legacy-services,agistack-host/legacy-bot-agent-bridge` 构建临时迁移宿主。权限变更仍需审批。

迁移到 v3 后，下一次兼容升级会推进回退槽。检查每个部署和副本上的 `GET /api/v1/plugins/adapter-usage`，要求平台超级管理员和插件检查权限。核对当前槽、回退槽、禁用项目、活动服务、UI 引用及旧执行数。遇到 `complete=false`、未验证槽或还有旧服务调用时保留适配器。也要检查部署用的种子包、离线恢复包和待执行安装任务。此接口只报告当前副本，不代替其他环境的清点。

退出前确认客户端导出的服务契约不再包含旧适配器，市场候选解析应排除要求该服务的旧包。若发现遗漏的旧部署，恢复带原特性的宿主，再按可信回退流程处理。

### 固定宿主逐包验证

在 Linux 桌面构建环境安装 clangd 和 Chrome 后运行 `make test-plugin-roundtrip`。默认使用 `/usr/bin/clangd`，可通过 `AGISTACK_TEST_CLANGD` 指定工作区以外的可执行文件绝对路径。Browser 使用隔离的本机 Bridge。该[端到端测试](../tests/e2e/plugin_delivery_roundtrip.mjs)使用独立的 `agistack-plugin` 在临时目录生成发布者密钥，为每个模块构建两个版本，分别签名、验签、发布至本地市场并核对签名的 v3 索引。宿主仅作为安装和运行端。版本变化只在临时源码副本生效。全量试验需要编译所有插件的两套制品，耗时长于安装测试。

分阶段构建时，使用 [prepare_delivery](../tests/e2e/lib/prepare_delivery.mjs) 生成同一提交的 `base/<短名>/`、`patch/<短名>/` 及 `negative/{workflows,cua,rightbar}/`，每个目录只放一个未签名归档。设置 `AGISTACK_E2E_DELIVERY_INPUTS` 指向其父目录。各插件单独使用锁文件编译，测试核对 ID、版本，并在隔离目录独立签名。不要跨提交复用归档。

[市场预演](../tests/e2e/lib/delivery_publication.mjs)用本轮签名归档检查单包、批次和组合包更新。回环 HTTP 市场先展示原版，每轮只加入一个候选，重新签署索引，由各宿主刷新和验签。测试核对预检与安装的下载内容、版本和摘要，在回退后撤下候选。密钥、模型服务、设备和远端文件服务均用于隔离测试，不向生产市场发布。

将 `TEST_DATABASE_URL` 指向专用 PostgreSQL 测试库，再运行 `make test-plugin-matrix` 覆盖 Desktop 和[双副本动态 Cloud](../tests/e2e/plugin_cloud_delivery.mjs)。两端按清单筛选适用插件，分别签名。固定进程在原版、更新和回退后核对授权、制品、修订及无关插件状态，并执行[业务用例](../tests/e2e/lib/delivery_business.mjs)。

| 用例 | 核对内容 |
| --- | --- |
| Workflows 与 Automations | 独立安装、受管和解管后均要创建并执行工作流。组合包分别更新 Workflows 和 Orchestration，另一成员的槽位保持不变 |
| CUA | 每阶段用新的应用 ID 提交拒绝决定。Desktop 读回新旧记录，Cloud 要返回 403 且不写入记录 |
| Rightbar | [Chrome](../tests/e2e/lib/delivery_client.mjs) 加载当前租约的组件，展开和关闭侧栏并操作设置 |
| OpenSky | `standalone` 作业用模拟设备和两版已验签的 Wasm 验证录制、草稿、保存和回放 |

另签署故障补丁，分别让工作流创建返回指定的 400 错误、CUA 决策返回 404、Rightbar 渲染抛出指定异常。测试必须识别对应故障，回退后继续验证业务操作。

### 副本切换与冷启动

Cloud 副本共享测试库和临时 MinIO。[连续性用例](../tests/e2e/lib/delivery_continuity.mjs)在一个副本暂停期间向健康端按时发送编号工作流，覆盖安装、配置和版本写入，随后检查恢复的副本是否追上目标修订。延迟包括创建会话和执行工作流。回退时让模拟模型延迟回复两端的在途请求，直到期望修订和各副本实际修订一致。两端按会话独立读回运行 ID、状态和步骤输出，更换副本后再次核对。另用[多实例用例](../tests/e2e/lib/delivery_dependencies.mjs)验证升级或回退被拒后消费者仍在运行，并演练修复旧的不一致状态。

逐包业务测试每次回退后，Desktop 从文件副本和 SQLite 备份启动新进程，Cloud 从空本地目录加入共享存储。测试按原标识检查会话、设备、任务板、计划和工作流结果，再发起新操作。这些用例验证恢复点和单副本故障，未模拟全站断电或并发写入时的原子快照。

### Linux x64 发行制品与历史迁移

运行 `AGISTACK_DELIVERY_BUILD=release make test-plugin-matrix` 使用[实际打包的发行制品](../scripts/package-delivery-products.sh)。这组打包、安装和业务验证限于 Linux x64。其他平台能否安装和运行，仍需在目标系统上验证。准备环境见 [CI 维护指南](ci-performance.md)。

- Desktop 解包 AppImage，启动 Electron 验证 Browser 和 LSP 首次安装。另用空白配置和默认种子，通过[同一 Electron 主窗口](../tests/e2e/lib/delivery_shell.mjs)逐包更新和回退，检查 Rightbar 布局租约切换。逐包业务和冷启动测试直接运行解包目录中的宿主及工作进程。
- Cloud 按固定镜像 ID 和 Dockerfile 的 `runtime` 入口启动副本。发行宿主均要求旧服务契约为空。
- [旧服务切换](../tests/e2e/plugin_stream_upgrade.mjs)先用带适配器的临时宿主停止接收新的模型路由请求，排空在途流，切换 LLM Router 和 Agent。随后停止临时宿主，用 AppImage 中的宿主打开同一目录，核对会话事件、附件内容和制品修订并继续对话。单独测试兼容宿主可用 `AGISTACK_DELIVERY_BUILD=migration make test-plugin-matrix`。

发行 CI 分别验证数据库结构升级和旧项目恢复。

1. [数据库迁移](../crates/storage-pg/tests/delivery_migration.rs)将两个空库分别迁移至 0020 和 0021，再写入业务数据、配置、授权和停用实例。0021 库另写退役记录。使用发行镜像迁移至 0022 并重跑迁移，检查原有记录、退役后的写入限制和重装后的修订号。手动运行这项检查需同时设置 `TEST_HISTORY_DATABASE_URL` 和 `TEST_RETIREMENT_DATABASE_URL`，两个空库与主库 `TEST_DATABASE_URL` 须彼此独立。
2. [旧项目恢复](../tests/e2e/lib/delivery_history.mjs)在已迁移的数据库上运行。从 `c6711c96f` 构建旧 Cloud 宿主、CLI 和插件，用旧宿主的公开接口创建历史项目，覆盖仅安装父包、已有部分或全部独立成员、独立成员与内嵌版本不同的情形。旧进程退出后，新副本从空目录启动。只有父包时补齐并停用成员，已有独立成员时解除父包管理，保留原安装身份、版本和摘要。测试核对期望修订只推进一次。仅有 Workflows 独立安装的项目还保留一项待审批工作流，新副本用原运行 ID 和审批标识完成审批，两端读回结果。

本地仅提供主库时，历史项目在退役检查结束后创建。手动构建旧宿主需要本地已有该 Git 提交。发行测试还需 Xvfb、Chrome 和 Pyright。

### 在本机验证切换

在已安装工作区依赖的 Linux 环境中执行下列命令。测试使用临时密钥、独立的桌面数据目录、本地模拟模型和真实终端。首次运行需要编译多个插件版本。

```bash
make test-plugin-standalone
make plugin-test-host
AGISTACK_HOST_BIN="$PWD/target/debug/agistack-host" \
AGISTACK_PLUGIN_WASM_TARGET_DIR="$PWD/target/plugin-wasm" \
node --test --test-concurrency=1 tests/e2e/plugin_stream_upgrade.mjs \
  tests/e2e/plugin_workspace_upgrade.mjs tests/e2e/plugin_mcp_upgrade.mjs \
  tests/e2e/plugin_bot_upgrade.mjs tests/e2e/plugin_bot_acp_upgrade.mjs \
  tests/e2e/plugin_bot_agent_upgrade.mjs tests/e2e/cua/packaged_helper.mjs \
  tests/e2e/plugin_opensky_upgrade.mjs tests/e2e/plugin_cloud_edge.mjs
```

`make test-plugin-standalone` 检查默认宿主依赖树，启动空白 Desktop，按依赖安装全部签名包，验证自动化包接管组件和实际路由。第二步构建可加载历史包的宿主，运行以下独立场景。

| 用例 | 验证内容 |
| --- | --- |
| [模型和 Agent](../tests/e2e/plugin_stream_upgrade.mjs) | 首次切换时的授权、在途流排空和新旧会话的版本绑定 |
| [工作区](../tests/e2e/plugin_workspace_upgrade.mjs) | 等待审批时更新工具、PTC、技能与挂载资源，检查终端及附件 |
| [MCP](../tests/e2e/plugin_mcp_upgrade.mjs) | 保持下游程序不变，切换工具描述、排空连接并回退 |
| [Bot](../tests/e2e/plugin_bot_upgrade.mjs)、[ACP](../tests/e2e/plugin_bot_acp_upgrade.mjs) 和 [Bridge](../tests/e2e/plugin_bot_agent_upgrade.mjs) | 新旧任务认领、通道审批、会话归属及回退 |
| [CUA](../tests/e2e/cua/packaged_helper.mjs) 和 [Opensky](../tests/e2e/plugin_opensky_upgrade.mjs) | 包内原生助手、版本化响应、长连接与桌面能力边界 |
| [云边与沙箱](../tests/e2e/plugin_cloud_edge.mjs) | 独立切换设备和沙箱插件，检查反向隧道、取消与重连。跨端用例需要 PostgreSQL 和 MinIO 测试环境 |

还可运行 `make test-plugin-process-native` 检查受限子进程的签名、程序摘要和调用结果。排空期间的流式响应、取消等待和并发访问由[运行时测试](../crates/runtime/src/upgrade/drain.rs)覆盖。可单独执行 `cargo test --locked -p agistack-runtime --lib drain`。

在共享构建机上，若打包等待 Cargo 锁超时，可为测试设置 `AGISTACK_E2E_PACK_TIMEOUT_MS`。如需在多个套件间复用同一份源码构建的无签名包，将 `AGISTACK_E2E_UNSIGNED_CACHE` 指向本次运行的空目录。改动源码或工具链后换用新的空目录。每次测试独立签名，修改过的升级样本不写入共享目录。

## 市场与数据退役

[市场策略](../plugins/market-policy.json)按 plugin_id、version 和 archive_sha256 指定归档，另需 state 和非空 reason。发布历史保留。v1 继续应用兼容上限，v2 仅包含旧格式，v3 同时包含旧格式和新格式，携带签名策略。官方源首次获取 v3 遇到 404 或 410 可读取签名 v2。见过有效 v3 后保留已签名的原文并拒绝回退到旧索引。自定义源不能撤销其他发布者的本地包。

| 状态 | 市场展示 | 官方包在已同步策略的宿主上 |
| --- | --- | --- |
| 未列入策略 | 展示 | 正常安装和加载 |
| deprecated | 展示 | 仍可使用 |
| withdrawn | 隐藏 | 阻止安装及再安装，已装版本可继续加载 |
| revoked 或 retired | 隐藏 | 阻止新安装和重新加载。签名策略同步后停用受影响的执行和界面，保留安装记录与业务数据 |

卸载默认保留业务数据，清除凭据和授权。清理未完成时记为 cleanup_pending，重启会重试。完成后记为 retained，重装需要核对数据所有者与可读范围。删除保留数据是独立操作。删除中断时记为 deletion_pending，继续按原代次重试。

管理接口沿用宿主 API 前缀，要求平台超级管理员并通过插件和授权管理权限检查。

| 相对路径 | 操作 |
| --- | --- |
| GET /plugins/retirements | 查询代次、状态、租户数、键数和数据范围 |
| POST /plugins/{id}/retirement/{generation}/retry | 重试该代次的清理 |
| DELETE /plugins/{id}/data | 请求体必须包含 confirm_plugin_id、generation、expected_tenants、expected_keys。预览过期则重新读取 |

受管理数据的边界以 API 返回的 data_scope 为准。外部 SaaS 数据、手工创建的文件、共享数据库和备份不因本地删除自动销毁。清理宿主凭据后，外部平台签发的长期令牌仍可能需要在签发方吊销。

### 集群数据保留

动态 Cloud 需要迁移至 [PG 0022](../crates/storage-pg/migrations/0022_plugin_release_fences.sql)，包括 [0021 的数据退役记录](../crates/storage-pg/migrations/0021_plugin_data_retirement.sql) 和共享凭据库。所有副本应设置 `AGISTACK_REQUIRE_SHARED_VAULT=1`，并通过部署的密钥管理系统提供相同的 `AGISTACK_VAULT_MASTER_KEY`。如果副本退回本地凭据库，宿主会拒绝需要跨副本协调的卸载。旧队列中缺少安装实例标识的任务需重新发起。卸载只撤销本项目和配置实例的授权与配置密钥。仍有其他所有者时保留共享凭据和 KV。最后一个所有者退出后，在同一个事务内撤销共享凭据并登记数据代次。重装和彻底删除都会检查归属、数据版本及副本进度。存在会话、UI 引用、未退役策略、队列任务或过期的删除预览时拒绝删除。PG 路径不使用本地清理重试接口。只读种子部署无权清除共享数据。部署细节见 [Kubernetes 说明](kubernetes-operator.md)。

### 纯计算路由的公开输入

带有 delivery 声明的签名包可通过经过身份验证、带权限的静态 `/guest/` 一元路由声明公开输入。例如在一般路由注册授权之外添加下列路由声明。

```toml
[[routes]]
method = "POST"
path = "/guest/estimate"
auth = "required"
permission = "example.compute:read"
request_schema = { x-agistack-public-input = { body = ["public_count"], query = ["public_unit"], headers = ["accept-language"] } }
```

路径各段只接受字母、数字、连字符与下划线。查询和 JSON 顶层标量使用 `public_` 前缀，字段名最多 64 字节。请求体超过 64 KiB、嵌套对象、数组及未声明字段均不投影。查询值上限 4096 字节。请求头仅允许声明 `accept-language` 和 `content-type`，每项最多 512 字节。宿主从路径重建不含查询的 full_path，不签发资源操作的请求凭据。敏感操作继续使用原有宿主资源接口。
