# Cloud 评测中心

在 Cloud 控制台的「洞察 → 评测中心」或 `#/insights/evals` 手动发起评测。首版只允许选择平台提供的 AGI Stack 和 Pi，租户可以自定义任务和判分程序。外部 Agent 自助接入、定时运行、CI 门禁和公开排名留待后续版本。

[真实模型验证记录](validation.md)包含早期的六题三轮回归、两个 Agent 的同题试验、BFCL 和 τ²-bench 的单题抽测。本文说明当前对照协议和复现步骤。早期数据与离线脚本校准均不能用于判断两个 Agent 在本轮对照中的优劣。

## 在控制台发起评测

1. 租户管理员在评测中心绑定已有的 DeepSeek API Key。τ-bench 的官方预设还需要可调用相应模型的 OpenAI 凭据。所有项目共用同一租户绑定。现有 LLM Router 使用全局 `default` 密钥空间，评测中心单独在租户的加密凭据库中保存绑定。已授权的凭据可在后续运行中复用。
2. 选择已发布的评测集、兼容的 Agent 和模型。每轮每个 Agent 对每个任务执行一次。默认三轮，每个租户最多同时执行两次试验。τ-bench 每次试验默认限时 1,800 秒、最多调用模型 60 次。Terminal-Bench 和 SWE-bench 默认限时 1,200 秒、最多调用 40 次，其他题组默认限时 300 秒、最多调用 10 次。可调整上限，查看费用试算后确认。
3. 详情展示进度、每个 Agent 的通过情况、用量、检查项、失败证据和脱敏轨迹。取消将停止排队并通知运行中的执行器，已发出的模型请求仍可能计费。失败重跑创建独立记录，保留原记录。
4. 成员可以创建并发布自己的任务，管理员可以撤销项目内的发布。未共享的结果仅创建者可见。勾选共享后，同租户同项目的查看者也可以查看和导出。插件沙箱内提供 CSV、JSONL、ATIF 只读预览与复制。单次导出的轨迹过大时，可逐次查看。
5. 同一运行中同时选择 AGI Stack 和 Pi，完成后可按题目和轮次比较双方结果。也可在两次已完成的运行中各选一个 Agent 进行比较。通过比较接口对照不同运行时，若两侧都不指定 Agent，则多 Agent 运行须包含相同的 Agent 集合，系统按 Agent 逐一配对。

### 行业子集的配对规则

四套行业子集使用 `industry-pair-v1`。同一题、同一轮的两个试次相邻入队，先入队的 Agent 随题号与轮次交替。双方各自拥有完整的单次预算，环境、对话和工具状态互相独立。并发执行时完成顺序可能不同。

| 固定子集 | 题数 | 每个试次的请求数上限 | 每个试次限时 | 双 Agent 三轮试次数 |
| --- | ---: | ---: | ---: | ---: |
| BFCL V4 Simple Python | 20 | 10 | 300 秒 | 120 |
| τ²-bench 2.0.0 英文文本 | 15 | 60 | 1,800 秒 | 90 |
| Terminal-Bench 2.1 | 10 | 40 | 1,200 秒 | 60 |
| SWE-bench Verified | 10 | 40 | 1,200 秒 | 60 |

表中为本地命令行采用的预算。控制台可设 1 至 10 轮、并发 1 至 2、每次 1 至 100 个模型请求、限时 10 至 3,600 秒。每个试次的 Agent、监督、模拟用户、评委和可选诊断共用请求额度。行业任务的 Agent 请求会带上本次在内的剩余次数、剩余秒数和输出上限，预算提示不会写进模拟用户历史。DeepSeek 单次输出上限为 2,048 Token。

对比要求协议、题集及其版本和题目顺序、模型、预设、轮次、超时、调用上限及价格表一致。旧记录缺少协议版本时按 `legacy-v1` 处理，不能与当前行业协议直接配对。不同 Agent、不同构建或并发设置会在对照结果中提示。控制服务在创建运行时记录构建摘要，领取行业试次后重新核对，运行时不可用或版本改变会报告基础设施错误。部署更新前请先结束在途任务。

两边都为 `pass` 或 `fail` 的配对才参与统计。有一侧缺失、取消或出现基础设施错误时，配对计入排除数，调用费用仍保留。报告区分双方均过、均未过和仅一方通过，并对每题的有效配对先求均值，再对题目等权平均。差值为候选方减基线方。预算耗尽等端到端失败可能没有上游评分，应结合原因和验收证据解释。

## 部署

在仓库根目录按[评测器说明](../README.md)先构建 Host 和签名插件。以下命令使用 Python 3.12。执行服务需访问签名包。浏览器只访问 Cloud Host，控制服务监听回环地址，外部无权直接访问或提供租户身份。

```bash
cargo build --locked -p agistack-host -p agistack-plugin-host
node evals/agistack/bundle.mjs
export PYTHONPATH="$PWD/evals"
export AGISTACK_EVAL_BUNDLE="$PWD/target/agistack-eval"
export AGISTACK_EVAL_DATASETS="$PWD/target/eval-datasets"
export AGISTACK_EVALS_CONTROL_URL=http://127.0.0.1:8211
python3 -m pip install -r evals/center/requirements.txt
```

将 `AGISTACK_EVALS_CONTROL_TOKEN` 作为共享服务密钥注入 Host 和控制服务，使用 32 至 512 个可打印 ASCII 字符，不含空格。建议用密钥管理服务生成高熵随机值。`AGISTACK_EVALS_CONTROL_URL` 只填固定来源地址，不能包含用户信息、额外路径、查询参数或片段。HTTP 仅允许 `127.0.0.1` 或 `[::1]`，跨节点使用 HTTPS 并在控制服务前配置 TLS 和网络访问控制。Host 关闭代理和重定向，服务端禁止记录请求体和鉴权头。

| 变量 | 作用 |
| --- | --- |
| `AGISTACK_EVALS_DATABASE_URL` | 指向已完成 AGI Stack 迁移的 PostgreSQL，需有治理表和评测表的相应权限 |
| `AGISTACK_EVALS_BUCKET` | 预先建好的私有 S3 桶，使用 boto3 凭据链，建议启用服务端加密 |
| `AGISTACK_EVALS_S3_ENDPOINT` | 可选的 S3 兼容地址 |
| `AGISTACK_VAULT_MASTER_KEY`、`AGISTACK_REQUIRE_SHARED_VAULT=1` | 由 Cloud Host 读取。多副本共用同一非零 32 字节主密钥，设置强制共享避免降级到本地凭据库 |
| `AGISTACK_EVALS_DAILY_CALLS` | 租户滚动 24 小时请求上限，默认 10,000 |
| `AGISTACK_EVALS_DIAGNOSTICS=1` | 可选。验收失败时在试验额度内调用一次诊断模型，要求结构化工具提交推断及失败检查编号。推断不会改变分数 |
| `AGISTACK_EVAL_HARBOR_BIN` | 可选，指向独立环境的 Harbor 0.32.0 可执行文件 |
| `AGISTACK_EVAL_BUNDLE`、`AGISTACK_EVAL_DATASETS` | 运维部署的签名 Host 包和预装题集目录。控制服务与执行器须能读取同一份内容 |
| `TAU2_DATA_DIR` | τ²-bench 2.0.0 发行版的 `data` 目录，包含 `tau2` 子目录 |
| `DOCKER_HOST` | 可选，指定执行账户可访问的 Docker 服务。Pi 和离线编码题要求该服务已注册 runsc 并预装匹配镜像 |

```bash
# 生产存储
python3 -m center --port 8211 --workers 2

# 或在本机显式启用开发模式
python3 -m center --local-dir target/evals-dev
```

Cloud 默认插件清单已加入 `agistack.evals`。使用仓库的签名及安装流程部署匹配版本。开发时可用 `make plugin-local PLUGIN=agistack.evals` 生成本地市场包，并在配置好上述变量的 Cloud Host 中安装。需要真实的登录身份。匿名登录、关闭鉴权的本地开发身份和 Desktop 无权发起评测。控制服务不可用时，Host 返回 503。

服务启动时创建独立的 `eval_*` 表。版本、配置、试验、判分、用量和发布记录存在数据库，ZIP 和轨迹以服务端生成的随机名称写入对象存储。轨迹默认保留 30 天，运行报告保留 180 天。任务定义与发布记录独立保存。已撤销的任务包继续保留以供审计，需按租户数据保留要求安排清理。

### 任务集和执行环境

- 四道 Workspace 内置题可直接使用本地签名 Host。完整的六题回归、Pi 和租户任务需要[部署 gVisor 和平台镜像](../isolation/README.md)。这些文件任务仅允许 read、write、edit 的文件操作。执行器关闭外网，通过宿主的计量网关请求模型。客户的 Dockerfile 只解析受支持的基础镜像、工作目录和复制指令。不会在宿主构建或执行用户脚本。
- 声明式任务支持初始文本文件、预期文件、最终文本或 JSON 顶层字段、必读文件和禁止写入。每集 1 至 50 题，文件使用单层名称。每个草稿内容不可变，改版通过新建草稿完成。
- Harbor 自定义包采用单任务 ZIP，包含题面、环境定义、参考解和独立判分程序。先做结构与资源检查，再分别执行参考解和空操作，只有得分依次为 1 和 0 才进入可发布草稿。租户成员可自行发布，撤销会禁用新运行并取消相关在途任务。该机制能排除部分无效判分程序，私有任务得分只适合内部使用。
- `python3 -m center.benchmarks` 下载并校验固定提交的 BFCL V4 Simple Python 数据。平台 `curated` 子集共 20 题，按一次原生函数提交验收，核对函数名、必填项、参数类型及候选值。收尾请求中再次提交也计入总数，即使与第一次完全相同也会导致单次提交检查失败。字符串须与某个候选值逐字相等。浮点候选允许数值相等的整数，数组元素也适用。整数候选严格要求整数，布尔值不能充当数字。评分器不执行表达式，判分口径与官方 AST 检查不同，结果不代表官方榜单成绩。
- 在控制服务使用的 Python 环境安装 [τ²-bench 2.0.0](https://github.com/sierra-research/tau2-bench/tree/v2.0.0)，设置 `TAU2_DATA_DIR`。三个领域各取冻结样本的前五题。模拟器维护对话及环境状态，每次 Agent 决策从同样格式的历史启动独立会话。每步允许一个 Agent 工具动作，收尾时撤下工具，下一步恢复。提交回执只确认收到动作，实际结果由模拟器返回。正文中的 JSON 不会被执行。适配版各角色使用选定的 DeepSeek 模型。官方预设要求 GPT-5.5 模拟用户及通信判分，GPT-5.4-mini-2026-03-17 检查自然语言断言，推理强度 low。两种模式分开比较。完整 text-v1 含 900 段对话，本平台的 15 题样本没有官方分数。
- [Terminal-Bench 2.1](../isolation/terminal.md) 和 [SWE-bench Verified](../isolation/swe.md) 各有 10 道固定题目。两端均通过 `eval_bash` 在独立断网任务容器中操作，用相同的测试验收。按[离线准备说明](../isolation/README.md)部署镜像与任务依赖。只下载源文件时不可运行。已安装的部分题单列为 sample，完整目录通过检查后才启用对应十题版本。运行前复核内容摘要。上游数据、仓库及镜像的使用和分发需遵守各自许可。
- 行业子集的 AGI Stack 使用签名 Headless Host。Pi 使用 runsc 镜像内的 Pi SDK 1.10.0，每个试次启动独立进程，每步新建内存会话。双方共用工具定义、计量入口及评分器，各自保留原生 Agent 执行流程。部署要求与文件型 Pi CLI 的区别见[执行与隔离](../isolation/README.md)。
- 目录和可用执行器在服务启动时发现。安装新镜像、题集或更新代码后重新启动服务。请先等待正在执行的试验结束，避免丢失临时授权。

### 本地复现行业子集

[三轮报告](../industry-3-rounds.md)记录早期 55 题的结果、失败阶段与费用口径。当前协议的双端对照需要单独运行。并发和容器负载会影响耗时。超出预算时，执行器尽可能保留已脱敏的部分轨迹和命令退出码。

按[行业基准安装步骤](../isolation/README.md#行业基准)部署后，本机 CLI 使用独立的 SQLite 控制库。省略 `--agent` 只运行 AGI Stack，单传 `--agent pi` 只运行 Pi。重复传入两个不同的 Agent 即可配对，第一项为基线，第二项为候选方。用 `--suite` 重复选取 `bfcl`、`tau`、`terminal`、`swe`，省略时选择全部四套。重复的相同选项会去重，默认三轮。

以下预检只检查可用性和预算，不创建付费运行。确认所选题组均为 `published` 且 `unavailable` 列表为空。完整四套双端三轮共 330 个试次，最多 11,400 个模型请求。每次只按实际用量计费，触及本地滚动配额时可能跨天等待。

```sh
export PYTHONPATH="$PWD/evals"
umask 077
python3 -m center.industry --output target/industry-pair \
  --agent agistack --agent pi --rounds 3
```

**以下命令会产生费用。** 由密钥管理器在本地进程环境注入 `DEEPSEEK_API_KEY`。CLI 使用 `deepseek-flash`、τ² 适配版、并发 2，并关闭额外模型诊断。首次运行须选择尚不存在的私有输出目录。默认控制库位于该目录下的 `.control`。可在首次执行时另加 `--control-dir` 指向专用目录，让多批运行共用配额和历史。同一控制库只允许一个 CLI 批次持锁运行。

```sh
# 首次执行
python3 -m center.industry --output target/industry-pair \
  --agent agistack --agent pi --rounds 3 --execute

# 仅在本地批次中断后恢复
python3 -m center.industry --output target/industry-pair \
  --agent agistack --agent pi --rounds 3 --execute --resume
```

恢复时重新注入凭据，保留原始 `checkpoint.json` 和控制库，原样传入 Agent 和题组的选择顺序、轮次及自定义 `--control-dir`。协议、构建、题集版本或绑定标识改变时拒绝恢复。CLI 沿用原请求 ID，仅继续排队和未开始的工作，已完成的结果不重跑。中断时仍在执行或验收的试次会标记为 `infra/worker_lost`，以免重复产生费用。供应商 HTTP 错误或运行时变更可能暂停批次，恢复前先排查失败原因。该恢复流程仅适用于本地 CLI。

每套题输出 `summary.json`、`trials.csv`、`trials.jsonl` 及逐试次 JSON。已完成的双端运行另有 `comparison.json`。请单独保护检查点、控制库和日志，分享前仅选取获授权的脱敏结果，避免直接分发整个输出目录。

可选的 `AGISTACK_HEADLESS_WASM_CACHE` 指向运维所有的私有绝对路径（目录权限 0700）。它只缓存 Wasmtime 编译产物，应位于所有题目和可写工作区之外，禁止与其他账户或任务代码共享。目录不合规时重新编译。AGI Stack 的多轮模拟仅在当前试验内复用未收到题面和模型令牌的空白启动快照。

内存紧张时可在首次执行或恢复命令上追加 `--workers 1`，让本地单个工作线程依次领取任务。默认启动两个线程。报告的 `concurrency` 是运行允许的并发上限 2，线程数写入本地运行日志。变更线程数时需在跨批次分析中注明，耗时受资源竞争影响。单线程无法保证单个容器不超出宿主机的内存。

### 隐私与证据

断网执行器仍会通过受控网关将任务上下文交给所选模型服务。题面、模拟对话、文件内容及命令输出可能进入模型请求。运行前确认数据可发送给相应供应商，清理凭据与个人信息，并按租户授权限制共享。控制服务、代理和执行节点应禁止记录鉴权头、请求正文和原始对话。

行业任务的脱敏轨迹在 `extra.requests` 中按请求记录角色、结束原因、允许的工具名及参数字节数等信息。未注册工具统一标为 `unregistered`。正文出现工具名只是一条观察记录，不能据此认定已执行。仅有计量证据时，轨迹标为 `record_source=meter_only`。确认执行和成功与否还需核对实际回执、检查项和上游验收结果。

### 配额、恢复与计分

运行创建和重试要求请求 ID 幂等。控制服务以租户和项目进行授权，使用短事务领取工作，租约为 150 秒。试验进程通过标准输入获取仅本次有效的本地计量授权。供应商密钥只在 Host 凭据库及可信计量服务的内存里使用。新密钥使用随机版本写入凭据库，再由控制库原子切换当前版本和取消旧任务。提交与每次请求都会检查授权版本。服务重启后旧任务失去内存凭据，租约过期后会标记基础设施错误，避免自动重放付费请求。

PostgreSQL 模式复用租户状态、月度 Token 限额、预留和使用量表。按请求体字节数加输出上限和余量保守预留，完成后使用稳定请求 ID 结算实际输入和输出。缺少用量时费用显示未知，未确认预留到期释放。试算基于最大调用次数和假设的每次 1,024 输入与 128 输出 Token，不构成账单或金额上限。调用次数包括监督、用户模拟、判分和诊断。费用展示只对已知价格生效。

成功率按任务等权。pass@1 为单次成功率，pass@k 为有 k 次有效记录的题中至少成功一次的比例，pass^k 要求全部成功。只重试失败项的运行可能没有完整的 k 次记录。单个试验只有 pass 和 fail 参与分数。

### 无费用的验证

```bash
export PYTHONPATH="$PWD/evals"
python3 -B -m unittest discover -s evals/center -t evals
python3 -B -m unittest discover -s evals/agistack -t evals
python3 -B -m unittest isolation.test_isolation isolation.test_pi_agent
pnpm --filter @agistack/evals-ui test
node --test tests/e2e/plugin_evals.mjs
```

另装 `pgserver` 和 `moto[s3]` 后设置 `EVAL_TEST_PG=1` 可验证 PostgreSQL 计量和模拟 S3。设置 `AGISTACK_TEST_RUNSC=1` 可验证真实隔离试跑。执行 `python3 -B tests/e2e/plugin_evals_pg.py` 验证签名 Cloud 插件、登录、共享 Vault、租户隔离和 PostgreSQL 控制服务。

已安装本地 BFCL、τ²、签名 Host 和 Pi 镜像时，执行 `AGISTACK_EVAL_PAIRED_CONTROLS=1 python3 -B -m unittest -v center.test_domain_pair`。脚本使用两端真实运行器和固定模型回复，检查单次提交、重复提交判罚以及模拟环境评分。它只校验执行链路。

运维可用 `python3 -m center.history <已解压的三轮报告目录> --tenant <租户> --project <项目> --user <用户>` 导入历史试验。仅用于可信的六题三轮历史包，要求脱敏轨迹。可加 `--local-dir target/evals-dev`。历史记录不重新入账，因超时配置不同与本次运行分开标记。
