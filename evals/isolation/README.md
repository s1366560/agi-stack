# 评测执行与隔离

在专用 Linux x86-64 执行节点部署 Docker、Compose v2 和注册名为 `runsc` 的 gVisor。执行账户可以访问 Docker，前端和任务容器都不需要 Docker 套接字。每次运行前核对运行时和本地镜像，按镜像 ID 启动，禁止自动拉取和降级。生产节点应启用 cgroup 资源限制。运行时若配置了 `--ignore-cgroups`，Docker 资源参数无法保证每个任务的实际 CPU 与内存上限，应在独占节点或外层虚拟机限额后再部署。

在仓库根目录执行以下命令。需要 Python 3.12、npm、既有签名 Host 包和可用的镜像仓库。镜像构建只接收运维提供的白名单文件。

```sh
export PYTHONPATH="$PWD/evals"
docker pull python@sha256:df5f432ededef71dda688441d1e57f631b2427541ac6cce5cf65da41745d3f76
python3 -m isolation.build agistack
python3 -m isolation.build pi
python3 -m unittest -v isolation.test_isolation
AGISTACK_TEST_RUNSC=1 python3 -m unittest -v isolation.test_isolation
```

默认 Host 包位于 `target/agistack-eval`，构建时可用 `AGISTACK_EVAL_BUNDLE` 覆盖。更新 Host 或签名插件后重新构建相应的文件任务镜像。Pi 固定到 1.10.0，Node 固定到 22.23.3，通过 npm 锁安装并禁用安装脚本。已安装匹配的 `agistack-eval-pi:1.10.0` 镜像时，文件任务和行业子集可以复用同一镜像。

## 执行入口与工具权限

| 场景 | AGI Stack | Pi | 可用工具 |
| --- | --- | --- | --- |
| 文件任务与私有上传 | 签名 Host，私有上传在 runsc 内运行 | runsc 内的 Pi CLI | `read`、`write`、`edit` |
| BFCL 与 τ² | 签名 Headless Host | runsc 内的 Pi SDK | 仅当步注册的 `eval_*` 函数 |
| 预装 Terminal 与 SWE 离线题 | 签名 Headless Host | runsc 内的 Pi SDK | 仅 `eval_bash`，命令在独立任务容器内执行 |

Pi 文件任务使用固定 CLI 选项，关闭扩展、MCP、项目指令、技能和会话复用。行业题使用 [SDK 入口](pi/agent.mjs) 和 [隔离控制器](pi_agent.py)。固定脚本由平台传入容器，镜像内的 Node 与 SDK 在首次调用模型前检查版本，实际激活的工具须与本次名单一致。每个试次使用独立进程。τ² 同一试次可复用已加载的 SDK 模块，每次决策都新建内存会话和资源配置。禁用默认工作区工具、外部扩展和自动重试，历史仅由模拟器提供。

目录探测检查 runsc、版本镜像和平台入口，结果按分钟缓存。它不会启动模型或独立验证完整 SDK。部署后请用下列脚本校准实际入口。镜像、工具名单或 Agent 身份不匹配时停止，禁止借用另一运行器继续。两端都通过受控的 Chat Completions 网关计量。沙箱只接触本次回环服务的临时令牌，供应商凭据留在可信计量端。

```sh
python3 -B -m unittest -v isolation.test_pi_agent
# 完成下文行业题集部署后，验证真实双端与本地模拟器
AGISTACK_EVAL_PAIRED_CONTROLS=1 python3 -B -m unittest -v center.test_domain_pair
```

以上测试使用固定回复，不访问付费模型。未安装 runsc 或 Pi 镜像时，依赖真实 SDK 的部分单测会跳过。部署验收时应确认这些用例实际运行。

## 私有 Harbor 任务包

可以将 `evals/tasks/orders-report` 或 `duration-fix` 单独压成 ZIP，根目录可直接放文件，也可保留一层任务目录。

| 文件 | 约定 |
| --- | --- |
| `instruction.md` | UTF-8 题面，最多 32 KiB |
| `task.toml` | Harbor 单步任务，支持 schema_version 1.4、metadata、超时和 artifacts。验收始终使用独立环境 |
| `environment/Dockerfile` | 前两条指令为 `FROM python:3.12-slim-trixie` 和 `WORKDIR /app`。随后允许逐个 `COPY input.csv .` 或复制到指定文件名 |
| `environment/docker-compose.yaml` | 可选，仅接受内置样例的单服务断网配置 |
| `solution/solve.sh` | 参考解，与其辅助文件只交给正向对照 |
| `tests/test.sh` | 在 /app 运行，向 /logs/verifier/reward.txt 写入 0 至 1 的数值，或向 reward.json 写入含数值 reward 的对象。满分要求退出码为 0 |

服务限制 ZIP 4 MiB。解析器最多处理 256 项、单文件 2 MiB、解压总计 8 MiB。路径组件使用 ASCII 字母数字和下划线开头，可含点、加号、连字符。拒绝链接、重名、路径冲突和不支持的配置。上传的 Dockerfile 仅作为数据解析，不提交给 Docker 构建。需要新增依赖时应由运维制作受信基础镜像并显式扩展解析器。

默认将整个 /app 的普通文件交给验证器。可在 TOML 顶层写 `artifacts = ["/app/input.csv", {source="/app/output.json"}]` 收窄范围。验证器从空目录开始，不会自动还原被删除的输入。正向对照运行参考解后要求 1 分，负向对照不做修改要求 0 分。失败、超时、无奖励或非有限值会阻止发布。正式试次还需满足 Agent 完成、工具记录和独立验收。自定义判分只代表任务作者的标准，禁止将其混入公开基准成绩。

任务没有网络、宿主文件挂载或 Docker 接口。Agent 和参考解以 UID 65534 运行。验收器使用另一容器，保留 SETUID 和 SETGID，允许降权运行待测代码。文件和消息有大小限制，运行中检查取消和截止时间，停止时按本次唯一容器名清理。原始工作区和模型回复不写入轨迹。

## 行业基准

首批固定题单共 55 题。[BFCL V4](../center/benchmarks.py) 采用 20 个 Simple Python 函数调用样本，τ²-bench 2.0 取英文航空、零售、电信各 5 题，另有 [Terminal-Bench 2.1](terminal.md) 和 [SWE-bench Verified](swe.md) 各 10 题。使用本地控制服务或 SaaS 控制台时均需先在执行节点部署。以下命令中的下载、镜像安装和题目打包属于准备工作，可以联网。任务容器和 Pi 沙箱强制断网，模型请求统一经过控制服务的计量入口。

在评测中心所用的 Python 环境里安装 τ²-bench 2.0.0，设置 `TAU2_DATA_DIR` 指向上游发行版的 `data` 目录。备好签名 Host，按上文安装 runsc、Pi 及平台需要的基础镜像。自定义 Docker 服务地址可通过 `DOCKER_HOST` 指定。首次安装运行下列命令。

```sh
export PYTHONPATH="$PWD/evals"
export AGISTACK_EVAL_DATASETS="$PWD/target/eval-datasets"
python3 -m center.benchmarks
python3 -m isolation.prepare
docker pull python@sha256:8ecf205d1da0963036b80808e1d91b2a92c6eb305ecf9e663b5b4934e33d0f1f
python3 -m isolation.terminal
python3 -m isolation.terminal_controls
python3 -m isolation.swe --shared
python3 -m center.industry --output target/industry-pair --agent agistack --agent pi
```

`isolation.prepare` 要求新的快照目录。如果已经安装固定源文件，复测时跳过此步。执行环境安装说明列出了离线重建、单题检查和依赖版本。任务包、依赖缓存和参考解仅供运维管理，运行时以只读方式部署到控制节点。验证已安装的环境无需重新构建镜像。

```sh
python3 -m isolation.terminal_controls
python3 -m isolation.swe --verify-only
python3 -m unittest isolation.test_offline
```

### 双端对照与验收

预检命令选择两个运行器，第一项为基线。检查题目数和 `unavailable` 列表后，再按[本地复现步骤](../center/README.md#本地复现行业子集)选择套题与轮次。在命令行显式添加 `--execute` 才会产生模型费用。恢复中断的本地批次时增加 `--resume`，沿用原输出目录、控制库和参数。只继续待执行工作，已领取且执行结果不明的试次不会自动重放。该流程不适用于 SaaS 的后台任务。

当前行业对照协议为 `industry-pair-v1`。双方使用相同的题面、工具定义、计量网关和评分器，保留各自的原生 Agent 循环。受控网关在运行器转换回复前记录请求角色、结束原因及工具提议的脱敏信息。提出动作、收到模拟提交回执和实际完成任务是三个不同阶段。

- **BFCL** 要求一次原生函数提交。相同参数在后续响应中再次提交也按多次处理，不能去重。工具回执只表示提交已记录。平台 `curated` 评分器要求字符串逐字匹配候选值，浮点候选可接受数值相等的整数，包括数组中的元素。此口径与官方 AST 判分不同，不能换算成官方榜单成绩。
- **τ²** 由本地模拟器维护对话与环境，Agent 每步只允许一个动作。模拟提交回执不会更新业务状态，真实结果由模拟器在下一步提供。工具名或调用 JSON 只写在正文里时不会执行。同一步额外动作标记为 `extra_action`，未注册工具标记为 `unregistered`。达到调用上限或协议失败时可能没有上游评分。
- **Terminal 和 SWE** 使用 Harbor 格式的预装任务。两端通过 `eval_bash` 提交命令，由独立的 gVisor 任务容器执行。每次命令切回题目工作目录，文件在本次试验内保留。执行器按已接受的调用编号至多执行一次，再把实际退出码与输出交回 Agent。监督拦截和输出截断的提议不执行，即使截断参数恰好可以解析。任务容器不挂载宿主目录、Docker 套接字、API Key、题目参考解或测试。命令以 UID 65534 执行。Agent 结束后才拷入测试，在同一个容器验收任务最终状态。

命令执行入口只对运维预装的白名单题目开放。上传的任务仍走独立的文件操作与验收流程。旧的 `isolation.example` 仅用于单独验证 Harbor 0.32.0 CLI 和文件型适配器。请使用独立的 `AGISTACK_EVAL_DATASETS` 目录，以免覆盖已发布的 cancel-async-tasks。

### 结果与隐私

控制服务保留检查项、用量和脱敏轨迹。代码题证据可含命令退出码、失败测试名或 SWE 测试分组统计。只有计量记录的轨迹会注明 `meter_only`，单凭请求或模拟回执不能确认工具已执行。未进入验收的试次按实际停止原因记录。只比较题目、模型、工具、协议和预算相容的运行。本平台固定子集的结果不能直接与上游完整排行榜比较。

模型服务仍可能收到题面、模拟对话、文件内容和命令输出。上线前确认数据外发授权，避免在任务、命令、镜像和日志中包含敏感信息。将检查点、SQLite 控制库和导出目录保存在私有位置。轨迹脱敏不代表任务名称、测试名或结构化证据可以公开，分享前应核对可见范围。
