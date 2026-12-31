# SWE-bench Verified 的 Django 子集

平台预选了 10 个 Django 问题。题号见 [prepare.py](prepare.py) 中的 `SWE_TASKS`，题面、基线提交、参考补丁、测试补丁与判分清单来自 [Harbor 的固定快照](https://github.com/harbor-framework/harbor-datasets/tree/86723674f04e4209ac479d0fb75d9d9f44b4377e/datasets/swebench-verified)。该子集采用共享 Python 3.10、SQLite 和受限工具环境。比较时应保持题目、镜像、工具及预算一致。结果只代表本地适配的子集，不能换算成官方榜单成绩。

## 首次安装

在专用 Linux x86-64 节点上安装 Python 3.12、Docker 和注册名为 `runsc` 的 gVisor。执行账户需要 Docker 访问权限。正式调用 Agent 前还要完成[评测执行环境](README.md)的配置。下列安装和对照命令无需模型密钥，不产生推理请求。

从仓库根目录运行。已执行过 `isolation.prepare` 的节点可跳过下载快照这一步。该命令也会准备 Terminal-Bench 的来源文件，已有快照时会拒绝覆盖。

```sh
export PYTHONPATH="$PWD/evals"
export AGISTACK_EVAL_DATASETS="$PWD/target/eval-datasets"
docker info --format '{{.Runtimes.runsc.Path}}'
python3 -m isolation.prepare
python3 -m isolation.swe --shared
```

首次准备需连接 GitHub、Docker Hub、Debian 和 PyPI。构建器校验 [swe_inputs.py](swe_inputs.py) 固定的 Python 基础镜像摘要、Git 包、依赖 wheel、SWE-bench wheel 及 10 份 Django 源码的 SHA-256。下载物保存在数据根目录的 `.swe-cache/`，来源快照在 `sources/`。构建依赖安装和题目运行均禁用网络。

推荐 `--shared`。它只构建一个 `agistack-swe-django:3.10-v1` 镜像，逐题校验源码归档的路径及符号链接。每个通过对照的任务进入 `$AGISTACK_EVAL_DATASETS/swebench-verified@1.0/<题号>/`。启动时，执行器以 UID 65534 将该题的 `environment/repo.tar.gz` 去掉最外层目录后解压到 `/testbed`。源码对应题目指定的提交，不含 Git 历史。镜像和任务目录应由运维维护，对评测服务只读。正在评测时请保留原目录和镜像，另选节点或维护窗口重建。

省略 `--shared` 可为每题构建独立镜像并预装对应源码。Docker 使用 VFS 存储驱动时会复制各层，建议保留共享模式和默认单并发。可用 `--task django__django-15098` 只准备一道题，重复指定 `--task` 可以选择多道题。

## 断网重建和复验

保留 `sources/`、`.swe-cache/` 和本地基础镜像，可在断网节点重建。已备好共享镜像时用第二条命令即可。把数据迁移到另一台机器时，也要将所需镜像导出并载入该机 Docker。

```sh
python3 -m isolation.swe --shared --offline
# 复用本地共享镜像时
python3 -m isolation.swe --shared --offline --reuse-images
```

已安装的任务可直接复验。它会更新数据根目录下的对照摘要，不改任务目录。以下第二条命令只测准备逻辑和诊断规则，无需 Docker。

```sh
python3 -m isolation.swe --verify-only
python3 -m unittest -v isolation.test_swe
```

每道题在两个独立的断网 gVisor 容器中分别执行空白对照和参考补丁。只有参考补丁容器收到 `solution/`。真实任务在 Agent 完成后才注入 `tests/`。可在工作区运行 `PYTHONPATH=/testbed python tests/runtests.py --verbosity 2 --settings=test_sqlite --parallel 1 <测试模块>` 复现相关测试。

| 对照 | 期望奖励 | FAIL_TO_PASS | PASS_TO_PASS |
| --- | --- | --- | --- |
| 空白工作区 `nop` | 0 | 至少一项失败 | 全部通过 |
| 参考补丁 `oracle` | 1 | 全部通过 | 全部通过 |

验收器恢复测试补丁涉及的原始文件，应用官方测试补丁，按上游指定模块运行 Django 测试。它提取 [SWE-bench 4.0.3](https://pypi.org/project/swebench/4.0.3/) 的 Django 日志解析和评分函数。为兼容不同 Python 版本的 unittest 输出，保留原始日志，再补充换行文档字符串及重复方法名的等价标签。测试未成功启动时不能作为有效的负对照。

每题的两组结果在 `$AGISTACK_EVAL_DATASETS/.swe-<题号>.json`。本子集共 12 项需修复的测试和 625 项回归测试。两类数字均按题累计，和 Django 打印的测试用例总数可能不同。一次完整准备需要 20 次独立容器执行。命令返回非零时，查看失败题号，用 `--task <题号> --debug` 复查单题的对照日志。若首次准备失败，再次执行准备命令时仍需指定相同的镜像模式。

容器内的 `/logs/verifier/reward.txt` 为 0 或 1，`report.json` 记录分组判分结果。对外的 `details.json` 限制在 8 KiB，保留状态、退出码、清单统计和失败测试名。若显示 `truncated`，失败项清单只展示一部分。缺失标签计入 `missing`，已包含在对应分组的失败数中。遇到 `test_runner_error` 应先核查入口和依赖，再判断修改是否造成测试无法启动。
