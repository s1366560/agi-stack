# 同一模型换一个 Harness，能多完成多少任务？

[AGI Stack 评估调研](agent-capability-evaluation.md) · [Harness Leaderboard](https://huggingface.co/spaces/harness-hub/harness-leaderboard) · 2026 年 12 月 30 日复核

**在 DeepSeek V4.1 Flash 的 high 档上，Oppi 的平均解题率比 Pi 高 6.10 个百分点，但有 29 道题表现更差。** 同样条件下，Codex 和 Claude Code 在榜单上的解题率名次分别为并列第 1 和并列第 9，直接比较却只有 0.35 个百分点的差距，无法确认谁更强。理解这两点，比照着名次选产品更有用。

本次直接读取 Joel Niklaus 和 Younes Belkada 发布的[方法说明](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/README.md#L53)、[运行配置](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/docs/harness-settings.md)、[实时接口](https://harness-hub-harness-leaderboard.hf.space/api/index)及 [v0.1.25 冻结数据](https://huggingface.co/buckets/harness-hub/harness-leaderboard/resolve/releases/v0.1.25/20261229T073602Z/README.md)。榜单于 2026 年 12 月 29 日发布该版。下文将官方规则、本次复算和对 AGI Stack 的建议分开。没有重新调用模型或启动评测任务。

## 1　排行榜上的数字代表什么

这里的 harness 是围绕模型实现任务执行的程序，包括系统提示词、工具、工作循环、上下文管理、重试、子任务和停止条件。比较单位是 **harness 版本 × 模型 × 推理档位**。下表固定 DeepSeek V4.1 Flash、high，节选同一视图的 29 个参评条目，按解题率排列。

| Harness | 终端任务 | 仓库任务 | 解题率 Macro | 三次全过 | 美元／计分试次 | 综合指数 Overall |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Oppi | 81.99% | 66.98% | 74.48% | 60.17% | 0.07592 | 88.49 |
| FreeHand 0.1.3 | 80.46% | 66.05% | 73.25% | 56.59% | 0.06807 | 89.47 |
| DeepSeek Harness | 73.95% | 69.14% | 71.54% | 54.53% | 0.08268 | 84.21 |
| Codex | 76.25% | 64.81% | 70.53% | 52.55% | 0.06202 | 88.92 |
| Claude Code | 77.39% | 62.96% | 70.18% | 50.70% | 0.09717 | 80.40 |
| OpenCode | 74.71% | 64.51% | 69.61% | 51.17% | 0.07115 | 85.15 |
| Kimi Code | 78.16% | 59.57% | 68.86% | 49.07% | 0.07285 | 83.99 |
| mini-swe-agent | 72.41% | 64.51% | 68.46% | 50.85% | 0.09183 | 79.63 |
| Pi | 73.18% | 63.58% | 68.38% | 50.14% | 0.06592 | 85.56 |
| Hermes Agent | 66.28% | 60.49% | 63.39% | 44.16% | 0.07163 | 79.17 |

- **最高解题率**是 Oppi 的 74.48%。包含 Codex 在内的 8 个条目在解题率上并列第一。
- **最高综合指数**是 FreeHand 0.1.3 的 89.47。Codex、Oppi、Copilot CLI、FreeHand 0.1.6 和 Grok Build 与它并列第一。这个指数没有百分号。
- **重复成功**更接近无人值守需求。以 Codex 为例，三次至少过一次为 85.58%，三次都过为 52.55%。前三次尝试中有一个解，仍需有办法识别并安全交付它。

切换到“全部模型、全部推理档”会改变问题。该视图先对一个模型的各档等权平均，再对模型等权平均。本次接口实际包含 GLM-5.3-Flash、DeepSeek V4.1 Flash、Flint、Inkling 2 Mini、Qwen4 35B-A3B 五个模型。Ripple 的解析器混用导致该模型被弃用。Mistral 5 Nano Preview 有 high 单档成绩，当时未进入全部档位汇总。该汇总里 Oppi 的 Macro 为 53.65%，不能将它与上表 74.48% 直接相减来判断版本变化。参见[汇总代码](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/scoring.py#L1729)。

## 2　一次任务怎样执行

1. **固定题目和环境。** HF Jobs 组织实验，Harbor 在每个独立 HF Sandbox 中安装固定版本，交给命令行程序任务原文。不同 harness 看到相同题面和该题的时间限制。下表是[榜单指定的基准版本和题单](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/data/benchmarks.json)。
2. **固定模型条件。** 沙箱内的计量代理控制每次模型请求的推理档位，记录用量并处理协议转换。相同模型和权重可由多个经检查的服务端提供。计分记录中的 DeepSeek high 请求按试次分布在五个提供方标签下。模型、提供方和具体调用行为应分别记录。
3. **保留执行策略。** 各 harness 决定如何迭代、读取文件、截断输出、压缩上下文、调度子任务和重试。正式榜按各题限时，没有统一的单题步数、Token 或费用上限。运行批次有预算控制，程序自身也可能限制轮次。先比较相同时间条件下的能力，再看费用。
4. **验收结果。** 终端题在任务环境中用验证脚本验收。DeepSWE v1.1 在干净环境中测试提交的代码改动，检查可观察行为，允许与参考补丁不同的实现。以验证器奖励 1 为通过起点，未通过或没有奖励的正常执行记为失败。基础设施故障和审计结果另按下节处理。

| 固定基准 | 上游题量 | 正式题量 | 排除与网络条件 |
| --- | ---: | ---: | --- |
| [Terminal-Bench 2.1](https://github.com/harbor-framework/terminal-bench-2-1/tree/d49e28f1e4ddd13d289e85a5f312a66750951932) | 89 | 87 | 两道 QEMU 题需要修补镜像才能在该沙箱执行。保留互联网访问 |
| [DeepSWE v1.1](https://github.com/datacurve-ai/deep-swe/tree/0b9fabbb63b9104d678fe965e1632f2dd9eaa2ea) | 113 | 108 | 排除 5 道参考解、验收器或依赖异常题。自 2026 年 10 月 23 日改为离线，早期联网取回答案的任务重跑，其余早期成绩保留，历史记录混有两种网络条件 |

[运行阶段](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/config.py#L163)分为冒烟、试点和正式。冒烟两组各 3 题，试点分别为 50 和 48 题，均各做一次。正式每组配置计划执行 `(87 + 108) × 3 = 585` 次。某次启动可能被基础设施故障排除，不能用启动次数代替计分次数。

### 哪些差异真的保留了

实际执行依据 [Space 启动配置](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/data/harnesses.json#L45)、[协议接入](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/wiring.py#L109)和[工具设置](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/docs/harness-settings.md#L295)。通用 Harbor 命令不能覆盖以下差异。

| 参评版本 | 模型接入与运行限制 | 可能影响哪些任务 |
| --- | --- | --- |
| Claude Code 2.1.300 | `claude --print`。将 Anthropic Messages 转为 Chat Completions，约 40 个内置工具，含子 Agent。翻译层移除 WebSearch | 允许子任务分工，搜索能力与原生服务不同 |
| Codex 0.162.1 | `codex exec --json`。通过本地 Responses 桥接，关闭 web_search 和 multi_agent。该模型配置通过 Shell 使用 apply_patch，工具输出按 10,000 字节截断 | 多 Agent、长日志和补丁任务的结果受此接入方式影响 |
| Pi 1.2.0 | 自定义 Chat Completions 提供方，四个工具为 read、bash、edit、write。达到窗口减 16,384 Token 后压缩 | 可用于观察小工具集的成本和失败模式 |
| Oppi 1.2.0 + 69332e8 | 在 Pi 上替换四个工具的实现及系统提示词。命令默认 300 秒超时，保留后台服务，长输出保留首尾并保存全文，编辑返回差异 | 可检验超时、长输出、修改后重复读取等假设 |
| OpenCode 2.2.6 | 自带 HF 提供方指向代理，保留网页抓取、子 Agent。关闭需要交互配置的搜索与图像生成 | 在无人响应的任务中避免等待配置选择 |

**跨版本限制。** [模型限制的历史记录](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/docs/harness-settings.md#L5)显示，11 月 7 日前部分运行采用工具面对未知模型时的默认窗口，随后才统一传入模型限制。Pi 的历史试次还用过不同依赖版本。Oppi 的设计利用了该榜单的失败轨迹。真实分差能提出改进假设，独立保留题上的单项对照才能检验原因。

## 3　从试次到名次

### 先判定哪些试次计分

- **程序验收与轨迹审计。** 榜单用 [ATIF 扫描器](https://github.com/huggingface/atif-scan)检查可用执行轨迹，再复核被标记的通过项。若确认接触到隐藏测试、参考解或外部现成修复，即使奖励为 1 也改判失败，无需证明采纳了答案。专门迎合判分器或另调模型也会判失败。公开轨迹有历史缺口，已确认的违规数只代表下限。
- **基础设施故障。** 沙箱、安装、推理服务或验收环境的故障通常重试并排除，留在记录中。同一配置同题累计达到 6 次符合条件的供应商故障且仍缺计分次数时，以早期故障填补为失败。普通限流和暂停端点有例外。[规则](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/scoring.py#L403)与[阈值](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/config.py#L165)均有代码定义。
- **有效次数。** 取每题最早的最多 3 次计分尝试。该版共 49,335 个“组合 × 题目”，其中 49,333 个有 3 次、2 个有 2 次。后两项分别是 Kimi Code 在 Flint 默认档的仓库题、Oppi 在 Inkling 2 Mini max 的终端题。平均解题率用实际计分数，三次可靠性只用满三次的题。

### 按题和基准平均

每题得分为通过数除以有效尝试数。同一基准内每道题等权。Macro 为两个基准解题率的算术平均。`pass@3` 表示三次中至少成功一次，`pass^3` 表示三次都成功，同样分别在两个基准上统计再取平均。[计算方法](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/scoring.py#L761)

以 DeepSeek high 的 Codex 为例，公开记录有 652 次，67 次被排除，585 次计分。终端任务通过 199/261，仓库任务通过 210/324。

- 官方 Macro 为 `(199/261 + 210/324) ÷ 2 = 70.53%`。
- 若把两个基准直接混在一起，会得到 `409/585 = 69.91%`。这样会给题量更多的仓库任务更大权重。

### 综合指数为什么会变

[正式榜 Overall](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/scoring.py#L1495) 在当前视图中选择测完且成本为正的条目，默认计算式如下。页面允许以 10 个百分点为单位调整权重。

`Overall = 70 × 本行 Macro / 最高 Macro + 30 × 最低单次成本 / 本行单次成本`

单次成本分子是全部计分试次的费用，包含失败，分母是计分次数。每次成功成本用同一分子除以通过次数。总费用字段另含已排除的基础设施试次。代理按输入、缓存输入和输出计量，榜单统一使用[参考价格](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/config.py#L1539)，不能据此推算任一实际账户账单。[费用汇总源码](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/scoring.py#L654)

对 DeepSeek high 这一视图，最高 Macro 是 Oppi 的 74.48%，最低单次成本是 RLM 的 0.04679 美元。Codex 的解题率低于 Oppi，成本优势使其综合指数高 0.43 分。两者仍在同一个综合排名组。

**用固定基线比较产品版本。** [v0.1.24 变更记录](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/CHANGELOG.md#L56)给出了实际反例。RLM 拉低最低成本后，goose 的任务结果不变，综合指数却从 97.32 降到 73.14。跨期比较应优先用原始解题率、单次成本和稳定性。

### 怎样解释并列

单基准解题率的区间用 Wilson 方法，Macro 区间合并两个基准的 Agresti–Coull 方差。判定两家是否并列时，[评分器](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/scoring.py#L809)另按共同任务配对，在每个基准内有放回重采样 2,000 次，得到差值的 95% 百分位区间。区间包含 0 时视为无法区分。[分组规则](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/scoring.py#L1441)每轮只和未分组中的最高者比较，不能把组别当成所有两两比较的结论。

下表由本次从原始试次独立复算。固定 DeepSeek high，前三列依次为左侧在每题成功比例上更高、相同和更低的题数。分差来自两个基准等权平均，单位为百分点。

| 左侧减右侧 | 更高 | 相同 | 更低 | Macro 差 | 配对 95% 区间 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Oppi − Pi | 55 | 111 | 29 | +6.10 | +1.95 至 +10.25 |
| Oppi − Codex | 52 | 107 | 36 | +3.95 | −0.28 至 +8.23 |
| Oppi − Claude Code | 54 | 109 | 32 | +4.31 | +0.27 至 +8.30 |
| Codex − Claude Code | 47 | 103 | 45 | +0.35 | −4.00 至 +4.50 |

这解释了 Codex 与 Claude Code 的名次差异。两者分别与组首 Oppi 对照时，一个区间跨零，另一个刚好不跨零。直接互比时证据不足。以上是探索性比较，没有对多重比较作校正，区间包含零也不能证明等效。

换成 GLM-5.3-Flash high，同样的 Codex 减 Claude Code 变为 **−10.88 个百分点**，配对区间为 −16.16 至 −5.61。实际选型应把目标模型和推理档位写进结论。

## 4　社区参评与 AGI Stack 的接入路径

[官方 Lite 流程](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/space/static/lite.html#L187)从 [Harness Lens](https://huggingface.co/spaces/harness-hub/harness-lens) 建议项目开始。进入 Arena 投票并达到门槛后，由维护方做冒烟测试和 Lite 评测。Lite 与第一名并列的候选还需维护者批准全量运行，随正式版本发布。投票数不进入解题率。

| 区别 | [Lite 社区榜](https://harness-hub-harness-leaderboard.hf.space/lite) | 正式榜 |
| --- | --- | --- |
| 题量 | 87 道终端题、50 道仓库题 | 87 道终端题、108 道仓库题 |
| 执行规模 | 新参评者在 GLM low、DeepSeek low、Inkling 2 Mini max 各跑一遍，共 411 次 | 每个模型和推理档位各计划 585 次 |
| 对照 | 同题的正式榜参照行取自原有运行，每题最多三次 | 同一配置下比较各 harness |
| 总分 | [Lite 的 overall](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/lite.py#L215) 是三组 Macro 的平均，另列费用 | 同时报 Macro 和成本加权的 Overall 指数 |

本次 [Lite 接口](https://harness-hub-harness-leaderboard.hf.space/api/lite)有 13 个社区项目和 3 个参照行。Clippi 的 69.25% 是三个模型配置的平均解题率，未加入成本权重。Lite 每题只试一次，无法估计新参评项目的三次全过率。

**AGI Stack 的接入进度。** [评测原型](../evals/README.md)最初使用六道内部合成题，接入签名插件、Headless 会话、模型计量、脱敏 ATIF 和断网 Harbor 任务。评测中心现已支持四套行业子集共 55 题，首批真实模型结果见 [AGI Stack 与 Pi 的阶段对照](../evals/industry-pi-control.md)。OpenCode 对照、公开题库全量实验和社区参评仍待开展。以下为原始接入建议。

1. 复用 [Headless 入口](../apps/host/src/headless.rs#L64)，每次独立工作区、数据目录和会话。准备版本固定的签名插件，先确认真实工具可用。[本地示例](../scripts/headless.mjs)只显式安装两个包，不能直接代表完整编程能力。出现暂停时保留原因和轨迹，不能只读取标准输出判分。
2. 对照[社区清单示例](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/community/clippi/manifest.json)声明安装、版本、非交互入口、模型、推理档与轨迹。通过[允许回环推理服务的配置](../plugins/agistack.llm-router/backend/src/plugin/policy.rs#L26)连接计量代理，核实实际模型请求。记录主任务、子任务和监督调用，检查是否有不同模型参与。使用 [ATIF 或可转换的日志](https://huggingface.co/spaces/harness-hub/harness-leaderboard/blob/4fe4ebfdb23497808bc002429071e2c4bba62981/hlb/community.py#L46)还原每次尝试。
3. [Headless 默认配置](../profiles/headless.yaml)关闭工具网络，单工具超时 60 秒。提前验证沙箱内访问范围、命令时限与审批行为，保留安全约束。若网络或依赖不满足题目条件，单列内部实验，不宣称复现公开排名。
4. 首轮把 Pi、OpenCode 和 AGI Stack 作为对照，固定同一模型做终端与仓库题。分别报告榜单规则下的结果和相同费用上限的结果。将工具输出、压缩、重试、子任务逐项做受控实验，另用保留任务验证。记忆、跨日交接、权限与桌面交付仍需产品专项题。

## 5　数据与复核边界

- 官方 [Space 源码](https://huggingface.co/spaces/harness-hub/harness-leaderboard/tree/4fe4ebfdb23497808bc002429071e2c4bba62981)与[冻结索引](https://huggingface.co/buckets/harness-hub/harness-leaderboard/resolve/releases/v0.1.25/20261229T073602Z/index.json)对应本次核对时点。按[发布指针](https://huggingface.co/buckets/harness-hub/harness-leaderboard/resolve/releases/latest.json)核验索引校验值，再核验说明、汇总和原始试次文件。发布指针和实时接口会随版本移动。
- 从[原始试次](https://huggingface.co/buckets/harness-hub/harness-leaderboard/resolve/releases/v0.1.25/20261229T073602Z/trials.csv.gz)读取 165,425 行，其中 17,422 次基础设施排除，148,003 次计分，78,353 次通过。复算全部 506 个基准分项和 253 个组合的解题率，与[官方汇总](https://huggingface.co/buckets/harness-hub/harness-leaderboard/resolve/releases/v0.1.25/20261229T073602Z/cells.csv)和实时接口在公布精度内相符。正式数据包含已弃用模型的历史条目。
- 对 DeepSeek high 的 29 个条目还复算了 `pass@3`、`pass^3`、默认 Overall 和与解题率最高者的配对区间。采用官方随机种子 `20261020:{benchmark}:{n}` 及按题名排序的配对差。原始 CSV 的费用有舍入，综合指数复算差异小于 0.01 分。
- 分析沿用发布方的验收、异常和违规判定，未逐份复审所有会话，也未自行部署这些 harness。配套 CSV 将正式榜实时接口中的 253 个非汇总组合整理为可筛选的中文列，保留官方名次和区间。来源为 Niklaus 与 Belkada 的 Harness Leaderboard v0.1.25，Apache-2.0。
- CSV 按模型和推理档位分组。各组最高者的“与最高者差”和上下限填 0，表示自身对照。Prime Agent 在 Mistral 5 Nano Preview high 有一次费用未知，总参考费用沿用官方空值，不能按零计。计分试次的平均费用仍可用。
