# Terminal-Bench 2.1 离线子集

中心使用 [Terminal-Bench 2.1 固定提交](https://github.com/harbor-framework/terminal-bench-2-1/tree/d49e28f1e4ddd13d289e85a5f312a66750951932/tasks) 中的十道题。保留原始题面、数据源与 Python 测试，替换依赖下载、启动脚本和基础镜像。结果仅用于当前受限环境中横向比较，不能当成官方榜单成绩。

在专用 Linux x86-64 节点上安装 Docker、gVisor 和 Python 3.12。先检查磁盘和运行时。十个运行镜像的逻辑大小合计约 3 GiB，另需为下载、导入和运行预留数 GiB。Docker 的 VFS 存储驱动会复制文件系统，建议先串行运行。

```sh
export PYTHONPATH="$PWD/evals"
df -h .
docker info --format '{{.Runtimes.runsc.Path}}'
docker pull python@sha256:8ecf205d1da0963036b80808e1d91b2a92c6eb305ecf9e663b5b4934e33d0f1f
python3 -m unittest isolation.test_terminal
python3 -m isolation.terminal
python3 -m isolation.terminal_controls
```

第一次准备需要联网下载 Debian 软件包、Python 包及官方题目数据。文件逐个比对 `terminal.lock.json` 里的 SHA-256。首批 261 项去重输入已包含其他题目用到的字体库和 kiwisolver。Cython v2 再加入 libgl1、libglx0 和 libglvnd0 三个 Debian 包，当前共 **264 项**，约 380 MiB。全部输入已在持久目录核验，无临时文件系统链接。缓存完整后加 `--offline` 强制禁止下载。默认任务根目录是 `target/eval-datasets`，由 `AGISTACK_EVAL_DATASETS` 覆盖。下载存放在同级 `terminal-build`，包含供对照验证使用的参考解，保持仅限运维访问。对照验证不访问网络或调用模型。以下命令仅准备或复测指定题目。

```sh
python3 -m isolation.terminal --offline --only constraints-scheduling cancel-async-tasks
python3 -m isolation.terminal_controls --only constraints-scheduling cancel-async-tasks --control both
```

单独准备 Cython v2 时，若仅有首批 261 项输入，先运行一次 `python3 -m isolation.terminal --only build-cython-ext` 下载三个新增包。已具备完整缓存与基础镜像时，使用下面两条命令离线安装并验证。已存在的标签会复用。安装会切换同一任务下的镜像引用，应与进行中的正式试次错开。

```sh
python3 -m isolation.terminal --offline --only build-cython-ext
python3 -m isolation.terminal_controls --only build-cython-ext --control both --timeout 1200
```

编译、安装和输入生成均在断网 runsc 中执行。脚本只向 Docker 导入预设构建流程生成的文件系统，不执行用户配置的构建指令。主镜像以单层导入，Cython v2 额外导入图形库、kiwisolver 和只信任仓库及其 .git 路径的 Git 配置。每题的本地镜像标签写入 `terminal-bench@2.1/<题号>/task.toml`。只将准备完成的题面、测试、环境配置提供给评测服务。真实运行必须使用镜像内的 `/app`，以 UID 65534 执行候选操作，HOME 为 `/home/agent`，禁止联网和绑定宿主目录。验收阶段单独提供 `/tests` 并运行 `bash /tests/test.sh`。pytest 正常退出写入 1，断言失败写入 0，测试框架自身出错则不生成有效奖励。stdout 打印每项测试名和结果。

| 题号 | 离线环境与差异 |
| --- | --- |
| build-cython-ext | NumPy 2.3.0、Cython 3.1.3、GCC 和 Git。官方 0.5.3 源码压缩包在镜像内生成仅含快照的本地 Git 仓库，原 clone 地址自动映射到该仓库。该题允许写入临时镜像内全局 Python 安装目录 |
| cancel-async-tasks | Python 3.13，保留官方计时和 SIGINT 测试。高负载下应复核时间相关失败 |
| chess-best-move | 原始脚本使用 Noto 字体生成棋盘，配备 Pillow、python-chess 和 Stockfish |
| cobol-modernization | GnuCOBOL 3.2 及原始 src 和 data 文件 |
| constraints-scheduling | 直接复制三份原始 ICS 日历 |
| financial-document-processor | 原始文档和随机改名脚本，提供 Tesseract、PyMuPDF、pandas 2.3.2。重新构建时名称可能变化 |
| gcode-to-text | 解压原始 G-code 并安装 OpenCV headless、Matplotlib、Tesseract |
| log-summary-date-ranges | 使用上游固定日期生成器，保留测试中的固定计数。日期与容器真实系统日期可能不同 |
| multi-source-data-merger | `/data` 提供原数据。运行器和测试均使用 pandas 2.3.3 和 pyarrow 22 |
| path-tracing | GCC 用上游 C 源码渲染参考图，使用原始像素验收，无需联网或 ffmpeg |

对照脚本分别在新容器内运行空操作与参考解。正向对照跳过上游在线安装语句，文档处理题改用预装了依赖的 Python 执行。任一对照未获得预期奖励、未收集测试或容器失败，命令以非零状态结束。不要用参考解输出替代真实评测。

## 实测方法和解释

每道题的空操作与正向对照均在不同的全新断网容器中执行。正向对照只给 UID 65534 运行上游参考解。对照默认按顺序运行，单容器总时限为 600 秒，包含 Docker 创建、参考解、测试和退出。用 `--timeout 1200` 可给慢速节点更多准备时间。不会由此放宽上游测试内部的时间限制。操作记录中的 `elapsed_s` 是墙钟时间，包含排队和运行时争用，不代表模型延迟。

**10 题均完成两项对照。** 每题空操作得 0，参考解得 1，参考解通过合计 43 项上游 Python 测试。表格显示最终有效结果。

以下为当前共享 Linux 节点上的控制验证，Docker 使用 VFS 与 runsc，未调用任何模型。节点总 CPU 配额相当于 4 核。部分对照与多个独立的正式评测同时运行。高负载下，VFS 复制文件系统、Python 启动、编译与 OCR 均可能显著变慢。最早几项只保留一对容器的合计墙钟秒数。超时、验收启动失败和断言失败都需要单独检查，不能自动计成 Agent 能力问题。

| 题号 | 空操作 / 参考解奖励 | 测试项 | 验证耗时（秒） |
| --- | --- | ---: | --- |
| constraints-scheduling | 0 / 1 | 3 | 合计约 45 |
| multi-source-data-merger | 0 / 1 | 3 | 合计约 100 |
| chess-best-move | 0 / 1 | 1 | 合计约 98 |
| cobol-modernization | 0 / 1 | 3 | 18.69 / 36.30 |
| path-tracing | 0 / 1 | 5 | 58.29 / 159.98 |
| gcode-to-text | 0 / 1 | 2 | 44.89 / 283.81 |
| build-cython-ext v2 | 0 / 1 | 11 | 18.73 / 363.42 |
| financial-document-processor | 0 / 1 | 7 | 85.26 / 45.83 |
| cancel-async-tasks | 0 / 1 | 6 | 7.21 / 17.58 |
| log-summary-date-ranges | 0 / 1 | 2 | 35.57 / 184.90 |

取消题第一次对照总计约 56 秒，空操作与参考解均得 0。参考解的 6 项测试中，有 3 项在子进程尚未输出启动消息时即发出 SIGINT。当前启动脚本会先预热 argparse、asyncio 和 typing，保留官方 0.5 秒时间窗与原判分代码。暂停其他任务并在低负载时复测，参考解已通过 6 项测试。若真实运行失败集中于这三项，应检查系统负载和子进程是否已启动。

财务题首次空操作收集 7 项测试并得 0，用时 85.26 秒。正向对照运行到 366.78 秒时，4 线程的 Tesseract 仍有 15 份文档未处理。为减少共享节点 CPU 争用，主动停止这一次对照。此后仅对参考解设置 `OMP_THREAD_LIMIT=1`，不修改题面与验收程序。该设置下已核实 OCR 使用单线程，参考解通过 7 项测试。两次对照的并发负载不同，不宜将耗时差异完全归因于线程数。

Cython 旧镜像的空操作在 36.86 秒内收集 11 项测试并得 0。其参考解完成四项原生扩展编译，但离线 pip 安装缺少 kiwisolver，458.78 秒后终止。单独导入 `pyknotid.spacecurves` 还会因 Vispy 找不到 fontconfig 而失败。v2 使用不同的镜像标签，补齐了 kiwisolver、fontconfig、FreeType、libGL 和 GLX 加载库。已用 UID 65534 验证原始 clone 命令、pip check、Vispy 导入和动态库加载。这里使用 Debian trixie 的无头图形库，不提供上游 Bookworm 桌面 Mesa 驱动与显示服务器。旧版不具备有效的参考解基线。采用 `agistack-terminal:build-cython-ext-d0ef296e47f2-v2-410f65ee` 重新跑对照后才切换，参考解通过全部 11 项测试。不同版本的试次需分开统计。

日志题在第一次正向对照运行 139.06 秒后被主动停止，以优先验证 Cython v2。重新运行后两项测试均通过。表中 184.90 秒包含为取消题低负载复测暂停容器的 24.91 秒。
