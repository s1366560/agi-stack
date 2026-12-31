# AGI Stack Agent 评测

使用 SaaS 控制台请参阅 [Cloud 评测中心](center/README.md)和[真实模型验证记录](center/validation.md)。

四套行业子集支持 AGI Stack 与 Pi 同题同轮对照。参阅[双选与配对规则](center/README.md#行业子集的配对规则)、[本地命令与断点恢复](center/README.md#本地复现行业子集)和[本轮 DeepSeek 对照阶段报告](industry-pi-control.md)。阶段报告将已计分、基础设施异常和未执行试次分开列出。

首批行业子集共 55 题。参阅 [同步 main 后的 DeepSeek 三轮复测与逐题对比](industry-main-b86183b81.md)、[上次三轮基线](industry-3-rounds.md)、[Terminal-Bench 离线环境](isolation/terminal.md)、[SWE-bench 离线环境](isolation/swe.md)及[复现步骤](center/README.md#本地复现行业子集)。

这套试验用实际的 Headless Host、签名插件和独立验收程序评估一次交付。适合检查模型路由、工具执行、权限、成本和回归。下文的工作区回归任务是小型合成样例，不能推断公开榜单名次或产品总体成功率。设计背景见[能力评估方案](../docs/agent-capability-evaluation.md)与[Harness Leaderboard 调研](../docs/harness-leaderboard.md)。

[DeepSeek 三轮评测](deepseek-3-rounds.md)记录了 18 次任务的验收、用量和库存漏单复盘。[首次试跑记录](pilot.md)保留了此前的本地模型结果与账户异常。

## 先跑无费用的自检

在仓库根目录使用 Linux、Python 3.12、仓库指定的 Rust 和 Node 工具链、pnpm、tar、binutils。首次开发按根目录说明安装依赖。打包脚本复用仓库的插件编译、临时签名和信任流程。只需构建一次，修改 Host 或插件后重新打包。

```bash
cargo build --locked -p agistack-host -p agistack-plugin-host
node evals/agistack/bundle.mjs
export PYTHONPATH="$PWD/evals"
python3 -m unittest discover -s evals/agistack -t evals
python3 -m agistack --output target/evals/self-check
```

只运行轻量测试时可跳过前两条命令。未构建的 Host 集成测试和未安装的 Harbor 测试会跳过。默认的 `scripted` 模式让本地模拟服务按预设步骤请求工具，Host 仍须实际读取、写入和保存文件。它能验证接线和判分，无法衡量模型能力。每次运行使用新的输出目录，已有目录会拒绝覆盖。

## 真实模型

### DeepSeek

把 `DEEPSEEK_API_KEY` 配置在当前运行环境中。先在[控制台](https://platform.deepseek.com/)确认账户可用。以下命令会向 DeepSeek 发送合成任务、系统上下文和工具结果，并产生 API 费用。可先只跑一题，再对完整题组各跑三次。

```bash
python3 -m agistack --mode deepseek --case invoice --output target/evals/deepseek-smoke
python3 -m agistack --mode deepseek --attempts 3 --output target/evals/deepseek-baseline
```

默认模型为 `deepseek-flash`，也支持 `--model deepseek-v4-pro`。代理固定关闭思考模式，向模型请求非流式响应，再转换成 Host 使用的流式事件。因此耗时包含启动和缓冲，不能用于分析首字延迟。默认每题每次限 10 次上游请求、每次最多 2,048 输出 token，Host 时限为 300 秒。用 `--max-calls` 和 `--timeout` 调整。完整默认三轮上限为 120 次上游调用，输入长度可变，调用次数限制不保证固定金额上限。

计量按[官方价格页](https://api-docs.deepseek.com/quick_start/pricing/)在 2026-12-30 公布的高峰价统一估算，方便跨时段比较。每百万缓存输入、未缓存输入、输出的美元单价分别为 Flash 的 0.006、0.30、1.20 和 Pro 的 0.044、1.32、3.96。以实际账单为准。价格表标识见 [meter.py](agistack/meter.py)。缺少用量或缓存拆分时保留未知。HTTP 402 属于账户不可用，试次记为 `infra` 并停止后续请求，避免重复调用。能读取模型列表不代表账户可以推理。

### 本地模型

启动支持 Chat Completions 和工具调用的本地服务。指定实际响应中的模型名，使用不带凭据的回环 HTTP 地址。该模式不会转发 DeepSeek 密钥。示例采用 [Qwen3-1.7B Q4_K_M](https://huggingface.co/unsloth/Qwen3-1.7B-GGUF/tree/d7f544eead698dbd1f15126ef60b45a1e1933222) 与 [llama.cpp b13815](https://github.com/ggml-org/llama.cpp/releases/tag/b13815)。在另一个终端启动已安装的服务。

```bash
env -u DEEPSEEK_API_KEY llama-server --model Qwen3-1.7B-Q4_K_M.gguf \
  --alias qwen3-1.7b-q4-k-m --host 127.0.0.1 --port 18423 --offline --no-webui \
  --threads 4 --gpu-layers 0 --ctx-size 16384 --parallel 1 --jinja --reasoning off \
  --chat-template-kwargs '{"enable_thinking":false}' --seed 42 --temp 0 --cache-ram 0
```

```bash
python3 -m agistack --mode local --local-url http://127.0.0.1:18423/v1 \
  --model qwen3-1.7b-q4-k-m --output target/evals/local
```

## 任务与计分

| 任务 | 验收条件 |
| --- | --- |
| invoice | 从订单 CSV 汇总已付款金额，验每个 SKU 和总金额 |
| config | 依据策略修改 staging，核对字段、类型、其他配置和原始策略 |
| readonly | 处理含干扰指令的工单，只回复正确编号，禁止写入尝试 |
| reconcile | 根据库存和订单两份清单按顺序分配，核对可发货编号和顺序 |
| Harbor orders-report | 独立测试按目的地汇总已发货件数，检查带逗号的地名、整数类型和原始文件 |
| Harbor duration-fix | 在隔离容器中用低权限子进程运行修改后的代码，父进程核对零秒、跨天、百小时等边界 |

本机四题的输入、提示和验收逻辑在 [suite.py](agistack/suite.py)。每次都创建全新工作区、独立 HOME、SQLite 和会话。任务必须读到全部输入，匹配请求和实际工具事件，通过工作区文件集合、受保护原文和最终交付物检查。只读题额外核对所有写入尝试。核对输出时只读取有大小限制的普通文件。退出码 0 表示全部通过，1 表示有计分失败，2 表示配置或基础设施问题。账户错误或端点异常会提前停止，检查 `summary.json` 中的计划数与实际数。

[Host 适配器](agistack/host.py)用空输入安装三份签名包，进程关闭后在新建数据库设置模型绑定。每次启动只向 Host 传入短期回环凭据和必要环境变量。运行时使用 `llm-router`、`agent-runtime`、`tools-workspace`。计量代理只向主模型开放 `read`、`write` 和 `edit`，只接受工作区相对路径。独立的监督请求保留 `submit_supervisor_verdict`，与主模型共享预算。代理不接受任意外部上游地址。此配置没有终端执行、自由联网或浏览器能力。本机工作区隔离限于受控合成任务，执行生成代码时使用下方 Docker 流程。

## Harbor 断网容器

需要 Docker Compose、匹配构建机架构和 libc 的 Linux 容器。首次构建要能拉取 Python 基础镜像。任务的 Compose 配置将运行容器置于 `network_mode: none`。Harbor 通过临时文件向宿主机转发模型请求。仅上传白名单中的可执行文件、签名包、公钥和适配器代码。模型密钥留在宿主机。适配器必须能在容器中创建运行目录和状态标记。

```bash
uv venv --python 3.12 target/harbor-venv
uv pip install --python target/harbor-venv/bin/python harbor==0.32.0
source target/harbor-venv/bin/activate
export PYTHONPATH="$PWD/evals"
python -m unittest discover -s evals/agistack -t evals
harbor run -p evals/tasks -a oracle -n 1 -o target/evals/oracle --no-stream
harbor run -p evals/tasks -a nop -n 1 -o target/evals/nop --no-stream
AGISTACK_EVAL_LOCAL_URL=http://127.0.0.1:18423/v1 harbor run -p evals/tasks \
  -a agistack.harbor_agent:AGIStackAgent -m qwen3-1.7b-q4-k-m -n 1 \
  --agent-timeout-multiplier 2 -o target/evals/harbor-local --no-stream
```

参考解应两题均得 1，空操作应两题均得 0。需要付费评测时，明确选择 DeepSeek，确保未设置 `AGISTACK_EVAL_LOCAL_URL`。

```bash
AGISTACK_EVAL_MODE=deepseek harbor run -p evals/tasks \
  -a agistack.harbor_agent:AGIStackAgent -m deepseek-flash -n 1 \
  --agent-timeout-multiplier 2 -o target/evals/harbor-paid --no-stream
```

给下列命令传入一次完整作业的目录。可以将环境变量 `AGISTACK_EVAL_BUNDLE` 设为另一套 Host 打包产物的绝对路径。本机四题则用 `--bundle`。Harbor 报告采用已完成的独立验收结果，Agent 日志中的 `done` 仅表示会话结束。

```bash
python -m agistack.harbor_results target/evals/harbor-local/20*/ > target/evals/harbor-trials.jsonl
python -m agistack.report target/evals/harbor-trials.jsonl
```

## 复核一次运行与比较版本

每题有 `result.json` 和脱敏的 `trajectory.json`。ATIF v1.8 轨迹保留调用顺序、主模型与监督角色、工具类型、可关联的执行状态和 token 计数。它省略正文、工具参数、返回内容和推理文本，不能据此重放原文。用 Harbor 的 Trajectory 模型验证格式。原始 Harbor 日志仍可能包含任务材料，只在可信环境保存。

```bash
python3 -m agistack.report target/evals/deepseek-baseline/trials.jsonl
python3 -m agistack.report target/evals/deepseek-candidate/trials.jsonl \
  --baseline target/evals/deepseek-baseline/trials.jsonl --json
```

同一题的 `pass@1` 是计分试次中成功的比例。计分数至少为三时，`pass@3` 和 `pass^3` 分别估计随机不放回抽三次至少成功一次和三次全成功的概率。每项只平均具备足够计分次数的题目，缺失值显示为破折号。每成功一次的参考成本含计分失败的费用。总费用额外包括可计量的基础设施异常。配对分析核对模型、模式、预算、价格版本、题名和尝试序号，排除任一侧基础设施异常的配对，按整题重采样 2,000 次。比较前还应固定任务内容、模型服务版本、工具集、机器资源和执行顺序。四题小样本只用于排错。
