# AGI Stack 体验修复计划

[审查结论](README.md) · [插件分析](plugins.md) · [实测截图](walkthrough.md)

**先让用户可以放心地按下按钮。** 第一轮同时做四件事，急停反馈说清楚、同名新建不覆盖、关标签不结束进程、已有目标能看见。macOS 构建单独修复，Web 和数据保护可以同步开工。已有数据、计划频率、插件权限和安装组合默认保持原样。

实施记录见[首轮防误操作](implementation.md)、[第二轮高频路径](round-two.md)、[第三轮十组合并](round-three.md)和[第四轮跨端体验](#8-第四轮补齐跨端体验)。每一行代表可单独审查的改动，涉及客户端和服务端的部分按下文顺序拆分。原始风险和源码见[逐项分析](plugins.md)。

## 1. 首轮怎么开工

| 并行方向 | 第一个改动 | 后续顺序 | 首次验收 |
|---|---|---|---|
| 构建支持 | 0 修复 macOS 音频编译 | 支持原生急停、审批及签名包测试 | 合入修复后可直接构建，无需临时补丁 |
| A 设备与接管 | A1 纠正急停反馈 | A2 补停止回执。A3 审批、A4 屏幕与流程、A5 远程执行可并行 | 释放失败时不显示已安全。急停不受其他操作阻塞 |
| B 防误覆盖 | B1 技能同名新建保护 | B2 工作流、B3 Bot 批量修改、B4 记忆隔离可分头做 | 两个窗口同时新建同名技能，最多一个成功，原文不变 |
| C 保护当前工作 | C1 终端和会话删除 | C2 间接影响、C3 草稿恢复可并行 | 关闭或取消发出零次删除请求，终端可重连 |
| D 正确展示与调度 | D1 修正目标和任务字段 | D2 调度默认值，D3 失败和空态。D1 与 D2 顺序修改同一测试文件 | 真实响应展示目标、验收条件和任务名，空态有依据 |

**依赖只约束相关改动。** 0 影响原生验收和依赖 Host 的集成测试。A1、C1、D1 的前端回归可以先写。B1 的创建保护无需等待完整编辑器。后面的导航、模型入口可与第一轮并行开发。跨插件合并等各自写入和恢复行为可靠后分组落地。

## 2. 设备与接管

**0　恢复构建。** 在[音频采样](../../crates/desktop-control/src/native_audio_in.rs#L318)使用转换的模块引入 `cpal::Sample`，保留现有类型约束。验证当前 macOS 的 Host、插件进程和原生助手均能构建，覆盖输入格式转换。只处理编译问题，不调整录音权限、默认设备或采样策略。

**A1　先让急停反馈可信。** [工作台](../../plugins/agistack.opensky/ui/src/OpenskyWorkbench.tsx#L387)和实时面板共享一次停止请求的反馈。按钮从普通忙碌状态中独立出来，立即中断，永远无需二次确认。旧版仅返回 `stopped` 时最多显示“已请求停止 Opensky”。丢包显示“停止结果待核实”，保留急停入口。模拟正在录制、其他操作未返回、旧版成功响应和断连。

**A2　分开中断和清理。** [原生入口](../../crates/desktop-control/src/companion_supervisor_io.rs#L93)先使在途操作与旧审批失效，清理异步执行。沿用[进程测试](../../crates/desktop-control/tests/opensky_ui_process_e2e.rs#L373)的中断耗时小于 10 毫秒要求，清理完成另计。同步覆盖[工作台接口](../../plugins/agistack.opensky/backend/src/routes.rs#L198)和[文本命令](../../plugins/agistack.opensky/backend/src/commands.rs#L173)。

1. 在[停止逻辑](../../plugins/agistack.opensky/backend/src/plugin/state_ops.rs#L272)为本次请求记录范围和代次，逐项记录输入、语音、录制、隔离浏览器、代理任务的处理结果。优先发起输入释放，避免等待录制收尾。一个清理失败仍继续其他清理。
2. [输入驱动](../../crates/desktop-control/src/port_input.rs#L102)现有回执只证明修饰键释放调用的结果。不能据此宣称整机键鼠都已释放，也不能用空闲状态推断。扩展插件契约供只读复核。部分失败要让只认成功响应的旧端也能识别失败。旧请求的回执不得覆盖后续操作。
3. 注入驱动拒绝、超时、重复急停、录制保存失败及跨租户并发。核对各自提示、[录制隔离](../../plugins/agistack.opensky/backend/tests/in_host_recordings.rs)和后台清理。停止任务、暂停浏览器、停止 Opensky 各自说明影响，恢复时不重放旧输入。

**A3　打通原生审批。** [文字布局](../../apps/opensky-ui/src/render/text.rs#L69)和[卡片视口](../../apps/opensky-ui/src/render/approval.rs#L169)共同计算实际可见范围。让[分发层](../../apps/opensky-ui/src/dispatch.rs#L226)使用真实纵向滚动量，拒绝水平滚动解锁。短文完整可见时直接允许手动审阅，长文需看到末尾。换请求、缩放、换行或尺寸变化后重新核对。保留防误触等待、显式批准、随时拒绝及宿主一次性授权。扩展[分发测试](../../apps/opensky-ui/src/dispatch_tests.rs)，禁止只向状态机注入“已到底”。在 macOS、Windows、X11、Wayland 分别走鼠标和键盘，覆盖超时、断线与切换请求。

审批的输入范围单独验证。保留[400 毫秒防误触](../../apps/opensky-ui/src/state_input.rs#L22)。全局 Enter 和 Esc 不替用户作审批决定，按[产品规范](../../PRODUCT.md#L125)区分全局按键和卡片内显式操作。专用急停始终可达。并发审批按请求 ID 排队，旧消息只能取消对应请求，不能替换当前正在阅读的内容。

**A4　分两次修正切屏与流程保护。** 先在[显示器设置](../../plugins/agistack.opensky/ui/src/OpenskySettingsPanel.tsx#L180)分别反馈偏好保存和实际目标，拔屏后保留未生效状态，不在替代屏幕继续执行。再将流程删除移到次级操作，明确流程名、运行状态与影响，服务端阻止覆盖[学习记录](../../plugins/agistack.opensky/backend/src/plugin/state.rs#L681)。学习中可审阅、保存或放弃，显示剩余时间和步数。急停优先，保持现有敏感数据清理边界。测试重名、连续点击、过期和取消。

**A5　区分主机、下次执行目标和正在运行的任务。** 非聊天页[状态栏](../../apps/web/src/host/WorkspaceStatusBar.tsx#L96)只说明当前主机及连接。聊天由[目标选择器](../../plugins/agistack.cloud-edge/ui/src/ExecutionTargetSelector.tsx#L81)展示当前会话的已确认目标。Cloud 主机上的本地执行标明云端。切换只影响后续任务，已派发任务按原目标核对。读取失败、远端掉线、授权变更、附件不支持时保留草稿，阻止受影响的派发，不自动换机。远端审批仍由有权设备处理。[现有用例](../../plugins/agistack.cloud-edge/ui/src/client.test.tsx)补 A、B 会话乱序、确认时掉线、断线后查原任务。这里发现的是跨页表达风险，尚未证实发生过错派。

## 3. 防止写错对象或覆盖内容

**B1　技能分开新建和编辑。** 先修[落盘](../../plugins/agistack.skills-rules/backend/src/skills_fs.rs#L303)。新建使用不会替换已存在目标的原子提交，冲突返回 409，清理自己的临时文件。保留根目录和符号链接检查。已有同名文件、两窗口竞写、写入中断都要验证文件内容。

随后修[编辑入口](../../plugins/agistack.skills-rules/backend/src/plugin.rs#L312)。主根的[三个技能目录](../../plugins/agistack.skills-rules/backend/src/skills.rs#L367)都可能标为可编辑，但写入只去 `.agents`，次级仓库默认只读。第一步仅允许编辑与实际写入位置一致的来源。随后把读写绑定到同一授权工作区、原文件和内容版本，开关修订号只管启停。提交时重验权限和来源，串行处理受控写入并复核原内容。原件无法核实、外部已改或旧稿只有开关版本时，保留正文供对比、另存。测试多目录同名、两个仓库、缓存失败、只读来源和旧包。扩展[技能集成测试](../../tests/snapshots/tests/integration/skill_v2_scenarios.rs)。

**B2　工作流先只创建，再提供显式更新。** [注册入口](../../plugins/agistack.workflows/backend/src/plugin.rs#L493)保留平台管理员校验。普通新建自动分配 ID，兼容旧客户端提交未使用的显式 ID。先经[服务](../../plugins/agistack.workflows/backend/src/service.rs#L184)和[持久化接口](../../plugins/agistack.workflows/contracts/src/services.rs#L102)实现条件插入，[SQLite](../../crates/storage-sqlite/src/state_store.rs#L486)以受影响行数区分冲突，持久化成功后才更新缓存。内存实现同样保证互斥。拒绝与已挂载定义冲突，保留已有加载优先级。

更新单独展示全局影响、差异和预期版本，提交时校验版本。旧请求不能隐式替换。测试重启后同 ID、双写、存储失败、挂载同名、无权访问及[在途工作流恢复](../../apps/host/src/plugins/workflow_intervention_tests.rs)。跨实例先核实定义是否共享同一存储，单机唯一约束无法证明多实例唯一。未具备共同写入边界时保持受限。

**B3　Bot 批量设置只改用户选定的字段。** 在[批量面板](../../plugins/agistack.bot/ui/src/TeamConsoleOpsPanels.tsx#L87)里把模型组合和推理强度分别设为“保持”，允许显式设置、清除。无变化不能提交。后端增加明确的部分更新语义，在[同一次存储更新](../../crates/bot-runtime/src/inbox.rs#L197)中核对对象版本并逐个反馈。旧版空字符串请求存在歧义，拒绝可能清空原值的组合并提示更新，禁止将部分更新发给只支持全量覆盖的服务端。测试两个模型不同的 Bot 只调强度、显式跟随默认、归档、重复 ID、并发编辑及部分失败。只重新核对失败对象。

在[运行时测试](../../crates/bot-runtime/tests/integration/search_side_usage/usage_and_batch_model.rs)补两项断言。只改推理强度不能清除模型阻塞标记，零变化不能增加版本。旧宿主缺少部分更新能力时，先要求明确选定模型或显式恢复默认，不能用省略字段表示保留。

**B4　记忆草稿按对象隔离。** [记忆弹窗](../../plugins/agistack.bot/ui/src/MemoryModal.tsx#L229)按身份、Bot 或团队、可见范围保存各自的内存输入。切范围同时切正文和主题，按钮标明写到哪里。提交捕获原目标，迟到结果仅更新原稿，退出或撤权清理。删除前提示可能中断执行，仅有精确历史记录且支持逆操作时显示撤销。恢复内容不能恢复已中断的执行。用“私有输入 → 团队 → 切回 → 原请求晚到”验证，无隐式写入，无跨范围泄露。

## 4. 保住正在做的事

**C1　终端结束与会话删除分开提交。** 改写[单击即删除的现有测试](../../plugins/agistack.dev-workspace/ui/src/rightbar/TerminalDockTab.test.tsx#L71)。关标签只断开，结束运行中的终端放到次级菜单，窄栏内联确认，焦点默认取消。确认绑定会话、终端和创建时间。隐藏、切换或目标退出后失效。显示启动目录和进程是否存活，不能推断没有任务。取消零请求，快速双击确认仅一次，重开可读之前的输出。

在[会话菜单](../../plugins/agistack.agent-runtime/ui/src/SessionMenu.tsx#L41)提示删除会取消当前工作、清理待办并可能结束关联终端。可归档时优先提供归档。按[服务端回执](../../plugins/agistack.agent-runtime/backend/src/plugin/routes.rs#L285)核对目标与 `deleted`。明确未删除或超时只重读列表，不把 HTTP 成功当成已删除，不自动重试。用[并发删除测试](../../apps/host/src/plugins/session_delete_race_tests.rs)覆盖同 ID 重建、切到其他会话和晚到回执。

**C2　准确提示间接影响。** 当前用户可见的终端列表不能代表[实际清理范围](../../plugins/agistack.dev-workspace/backend/src/terminals.rs#L113)。先用条件提示，只有服务端能提供完整且有权披露的影响摘要时才显示数量。通过现有受权插件通信查询，确认时发现影响扩大需重新核对。撤挂工作区、正式卸载、热更新、回滚分开测。权限收回时仍须及时收回访问，不泄露其他用户的路径或进程。

**C3　按三个小改动恢复草稿。**

1. [会话草稿](../../plugins/agistack.agent-runtime/ui/src/useWorkspaceDraft.ts#L46)从单个引用扩为带版本的索引。读取旧 `draft/workspace` 时把原记录作为第一项，保留正文、附件 ID、预设、已准备的环境及独立回执。通过[恢复存储](../../apps/web/src/host/useRecoveryStore.ts#L72)按版本提交，冲突重读并按草稿 ID 合并。写入失败或达到上限时留在原稿，明确提示，绝不静默淘汰非空稿。
2. 在聊天里有其他未发稿时才显示找回入口。从已存会话“新建”恢复已有草稿，确实新建时复用同范围空稿。指定工作区或复制环境沿用新 ID、空正文，保留旧稿。按身份、租户、项目和工作区隔离。发送成功只清已确认的那一版，恢复时不自动发送、不重复创建工作树。
3. [待上传的本地文件](../../plugins/agistack.agent-runtime/ui/src/composer/useComposerDraft.ts#L60)放到切页仍在的会话提供组件内，按身份和草稿分开管理。卸载、退出、删稿释放引用。重启后无法访问的附件标明需重选，不持久化文件字节。旧索引已经丢失且只有[散列文件名](../../apps/desktop/electron/recoveryStore.ts#L16)的草稿不保证能找回。

回归覆盖[原有新建语义](../../plugins/agistack.agent-runtime/ui/src/workspaceDraftNavigation.test.tsx#L95)、[启动恢复](../../apps/web/src/integration/agent-runtime/ComposerStartup.test.tsx)、[桌面存储](../../apps/desktop/tests/recoveryStore.test.mjs)、双窗口、读完旧稿前新建、删除最后一个会话、切页带附件返回，以及提交期间继续输入。

## 5. 展示正确结果，避免意外重复执行

**D1　先修两条已复现的错误。** [现有组件测试](../../plugins/agistack.orchestration/ui/src/SchedulesPanel.test.tsx#L58)的模拟字段与服务端不同。把两条临时复现转成正式回归用例，再改[目标](../../plugins/agistack.orchestration/contracts/src/services.rs#L7)和[任务](../../plugins/agistack.orchestration/backend/src/service.rs#L130)的共享类型。将纯数据类型放入默认可导出的插件 contracts，保留 Rust 原导入路径和现有 JSON，毫秒使用数字。通过 `make export-ts` 生成前端类型，删除面板手写类型。后台通知继续使用脱敏的 `JobIssueDto`。

| 测试输入 | 应有结果 |
|---|---|
| 目标含 `title`、两项 `acceptance_criteria` 和更新时间 | 显示标题与两项验收条件。只有成功返回空目标时显示“尚未设置” |
| 任务含 `job_id`、`label`、`status` | 优先展示任务名，ID 放详情。通知里不新增正文或输出 |
| 未选会话、403、404、503、响应损坏、内存读锁失败 | 未选时不请求。其余按不可访问、不可用或失败处理，避免误报为空。已撤权数据立即移除 |
| 切换会话，旧响应最后到达 | 只保留新会话数据，重查不提交写入 |

额外核查发现，仓库内直接调用 `register_job` 和 `settle_job` 的位置只见于测试。单独跟踪真实任务从创建、完成到查询的路径。缺少生产数据来源时收起无内容的任务区，保留已有记录、错误与恢复入口。用受权会话启动一次可控的真实后台工作并查到同一任务，才算完成端到端验收。

**D2　只改变新任务的默认行为。** [新建表单](../../plugins/agistack.orchestration/ui/src/schedulePlan.ts#L14)默认单次，要求明确时间，主动开启重复才可设频率。保留七种时间类型、已存在计划和历史草稿。恢复旧重复草稿时显式展示重复频率并重新预览。时间、时区、目标或权限变化令旧预览失效。保留[旧工具协议与新版预览](../../plugins/agistack.orchestration/backend/src/schedules/planning.rs#L130)，409 重新预览后再确认，丢回执不重新创建。模型拟标题仅在用户主动要求且已授权时执行。

把取消写成“停止后续运行”，说明已触发的工作不会因此自动撤回。保留取消结果分支，未启用的不再展示取消，也不一律称“暂停”。列表只有设备时区时标“本地时间”。真正的暂停、恢复和立即运行另按[自动化规范](../../PRODUCT.md#L126)补齐授权、版本、幂等回执和真实执行链后开放。回归覆盖夏令时、时区变化、旧计划重启不补跑、快速双击、未授权、失联和显式每五分钟重复。

**D3　读取失败时不显示零。** 从[设备页](../../plugins/agistack.cloud-edge/ui/src/DevicesAndTasksView.tsx#L96)开始，再处理[管理员列表](../../apps/web/src/host/HostSecurityAdminPanel.tsx#L88)及审计。各区域分别显示加载、已确认空、有数据、无权、失败。连接失败时仅在仍有权限且同一对象下保留标明时间的旧值。只重查失败区。实测第 12 步需同时覆盖真正零设备、单项失败、撤权和恢复。

## 6. 第二轮让常用操作一步走通

以下按用户路径拆分。每项同时覆盖中文、英文、键盘、权限撤回和原位置返回。编号对应[实测截图](walkthrough.md)。

| 路径 | 改动位置与做法 | 验收 |
|---|---|---|
| 01、05 开始任务 | [首屏](../../apps/web/src/host/HostAppShell.tsx#L526)与[模型提示](../../plugins/agistack.agent-runtime/ui/src/composer/ModelNotice.tsx)使用实际可推理状态和配置权限。只有回显时允许写稿，有权限直达配置，否则可复制不含私人内容的请求说明。模型选择标注全局或单个 Bot | 已配置用户不见向导。连接测试不传草稿、不启用付费推理，配置完成仍由用户发送。访问页面不算任务完成 |
| 02 工具面板 | [右栏](../../apps/web/src/host/rightbar/useRightbar.tsx#L84)分别计算右侧、底部的可用内容和待恢复项。保留布局控制器，用同一条件驱动按钮、命令、快捷键 | 默认七插件无内容时不占宽度。新增首个工具只出现入口，再按可收回。移除最后一个工具后保留布局、输入和可修复故障 |
| 03、04 搜索 | [命令面板](../../apps/web/src/host/usePaletteActions.ts#L61)复用[侧栏名称](../../apps/web/src/host/layout/viewLabels.ts)，原名保留为别名。仅同一目的地的纯跳转去重，带事件的动作保持独立 | 可见名称原文搜索全部命中，聊天跳转唯一，自定义标题不被改名。中文选词不执行命令，关闭后恢复焦点 |
| 06、07 查目标 | [调度页面](../../apps/web/src/plugins/packages/ScheduleSurfaces.tsx)先拆可见面板，后补工作流独立入口。保留各自后台观察、作用域、租约和通知。查目标时不挂载无关编辑表单 | 单装任一插件仍可进入。来回切换不重复订阅，旧链接能返回原位置，失效链接不误跳到其他对象 |
| 09、14 协作 | [团队看板](../../plugins/agistack.subagent-team/ui/src/TeamBoardPanel.tsx)先显示谁在做、等谁和需要什么。分派准备可编辑草稿。Bot 入口依据访问权限，区分未授权和临时故障 | 普通用户不必理解 DAG。无权限不提供无效主动作，有可恢复错误时仍可检查，连带停止保留影响说明 |
| 12、13 环境与文件 | 仓库和分支合并显示，固定环境只读。并列说明文件范围与工具审批。按[提供方能力](../../plugins/agistack.cloud-sandbox/backend/src/durable_mode_tests.rs#L198)限制持久卷选项。工作区不可用时保留交付物 | 切分支、改授权、持久化降级都不会静默发生。文件回退使用当前版本重新核对 |
| 15 通知 | [通知中心](../../apps/web/src/host/notifications/NotificationCenter.tsx#L424)把检查中、需处理、已解决和检查失败分开。重查留在原处，按记录和版本定位 | 后台更新不切页、不抢输入法焦点。相同事项只提示一次。旧审批不操作新请求，批准不发送草稿 |

## 7. 第三轮合并十组重复操作

顺序按依赖安排。沿用现有四组导航，保留 25 个插件的安装身份。先在同一插件内共用组件和操作状态，再通过受权 SDK 打通跨插件入口。旧入口重定向到同一对象，保留返回位置。任何一组都要测配套插件停用、旧客户端和授权变化。

| 顺序与前提 | 交付内容 | 独立性验收 |
|---|---|---|
| 1　技能与 MCP，B1 后 | [连接页](../../apps/web/src/plugins/packages/McpView.tsx#L29)先列服务器和连接结果，按需展开新增。技能只留摘要和直达。LSP、浏览器桥接复用连接诊断 | 实测 08 首屏见连接，停用技能仍能管理 MCP。断开不删配置，索引中不显示找不到 |
| 2　记忆与审计，D3 后 | 记忆先搜索，按需新增和查看图谱。[审计](../../plugins/agistack.observability/ui/src/ObservabilityPanel.tsx#L91)带入授权会话，提炼由记忆插件提交，显示模型和写入位置 | 实测 10、11 来回切换只执行一次，筛选不丢。无记忆插件仍能查审计 |
| 3　Bot 两处日程，D2 后 | 在现有时间字段之上复用编辑器、历史和状态，保留 Bot 的报告限制、版本、默认停用及独立预览 | 多目标不预选首项，两个入口回读同一记录，Bot 与普通定时任务不互相代提交 |
| 4　会话列表与工作区树，C3 后 | 共用会话行、搜索、草稿和待办标志，树只增加仓库分组 | 卸载开发工作区仍可从基础会话恢复原稿。搜索失败可重试 |
| 5　计划与待办，通知定位完成后 | 复用[审批状态](../../plugins/agistack.plan-todo/ui/src/provider.tsx#L167)。当前计划只留一组可提交操作，另一处可定位 | 双击只提交一次，停用右栏仍可审批。新版本不沿用旧反馈 |
| 6　文件审查，环境状态修正后 | 主视图与窄栏共享所选文件、版本、复制路径和回退结果 | 两处往返选择不丢，旧版本不能覆盖新内容。交付物可独立查看 |
| 7　自动化与远端执行，A5、B2、D1、D2 后 | 优先按任务和记录串联计划、工作流、团队与远程运行。内部 ID 自动带入，手输 ID 和 YAML 放高级操作 | 先打通读和定位，各自执行与审批保持独立。无真实服务端支持时不新增可写动作 |
| 8　浏览器与电脑控制，A2 至 A5 后 | 统一显示当前对象、可用控制和缺少的系统授权。无画面时只称连接或状态 | 浏览器 A、浏览器 B、整机和 Opensky 各自明确。暂停不会被其他来源解除，急停始终可达 |
| 9　Bot 委派通道，B4 后 | 同一处选择工作区代理或外部代理，标明目的地、共享内容及限制 | 切换目标不继承凭据或授权，撤权不静默改派。保留历史和原任务取消路径 |
| 10　推荐、安装与更新，权限入口修正后 | 会话卡片和[插件中心](../../apps/web/src/components/PluginsPanel.tsx#L285)共用任务进度。区分仅桌面、版本不兼容、无权和缺依赖 | 重开不重复入队。签名、权限差异和回滚预览保留，安装完回原位置 |

## 8. 第四轮补齐跨端体验

- **桌面更新和恢复。** [原生菜单](../../apps/desktop/electron/main.ts#L387)与页面按钮使用相同可用条件。两处更新入口都在[停止主机前](../../apps/desktop/electron/updateManager.ts#L174)核对本地执行、终端和未保存编辑。仅有影响时列出对象并提供“稍后”。验证取消更新、页面崩溃、启动恢复和升级中审批，不承诺恢复已结束进程。
- **管理与设置。** 统一搜索、目标字段和返回位置，区分个人、项目、会话与全局设置。保留网络策略冲突校验、敏感变更确认和凭据隔离。管理员、成员、只读、权限中途撤回分别走完整流程。
- **无界面和运维。** Headless、ACP、插件 CLI、恢复控制器按[已有入口](README.md)区分已受理、完成、待处理和失败。人工使用时说明下一步，机器输出保持兼容。试运行不发布，诊断不显示密钥，不自动放宽网络权限或恢复、清理存储。
- **可访问性与工具执行。** 中英文、亮暗主题、输入法、读屏、键盘、系统缩放和窄屏分别验证。工具执行先显示对象、范围、进度和失败步骤。PTC 和电脑控制各自保留权限与限额，未确认是否写入时不重放步骤。

### 第四轮实现与兼容性

- [桌面重启检查](../../apps/web/src/host/desktopRestart.ts)只读取当前用户能访问的会话、启用插件的任务和终端，以及已登记保护的编辑状态。[主进程](../../apps/desktop/electron/restartReview.ts)只接收短标签和本次检查标识。有影响时默认选择“稍后”，确认后重新核对。状态不完整、页面被替换或审批正在提交时不交接安装。渲染器恢复只恢复可恢复的数据，不自动发送或审批。
- [设置搜索](../../apps/web/src/host/SettingsModal.tsx)按授权列出可到达的页面和字段，返回时恢复原搜索。网络检查可带入域名，是否发起检查和修改策略仍由用户决定。[管理列表](../../apps/web/src/host/useAdminList.ts)独立重查，同一权限范围内可保留上次成功的快照。失去权限后移除对应数据。
- [Headless](../../apps/host/src/headless.rs)只把明确完成视为成功。自动化脚本应核对退出码，遇到暂停或结果不明先查原会话。[ACP](../../crates/harness/src/acp_frames.rs)重载待处理事项时不回显审批原始参数，缺少调用号或明确决定返回 `-32602`。[目录发布](../plugin-cli.md)覆盖同名不同内容需显式指定 `--overwrite`。本地开发市场保留原替换行为。`--dry-run` 不发布，也不验证远端写权限。
- [恢复控制器](../../apps/operator/src/controllers/restore_phases.rs)在已经启动的恢复或迁移作业消失时停止自动重建，保留维护保护并提示核实写入情况。不要根据作业消失推断存储尚未修改。
- [执行详情](../../plugins/agistack.agent-runtime/ui/src/timeline/ToolViews.tsx)区分会话程序和电脑控制。进度按[主机实际观察到的步骤](../../crates/harness/src/ptc_receipts.rs)显示。程序中断仍保留已收到的步骤，未确认的写入单独提示。查看源码、输出或从通知定位都不会重放操作。插件独立的授权、限额和隔离保持不变。

自动化验收入口包括[原生菜单与页面恢复](../../apps/desktop/tests/isolatedRestart.mjs)、[设置定位与返回](../../apps/web/src/host/SettingsModal.test.tsx)、[程序回执](../../crates/harness/src/ptc_receipts_tests.rs)和[签名客户端交互](../../tests/e2e/plugin_notifications.mjs)。安装交接使用模拟更新器，输入法和辅助技术覆盖浏览器组合输入与可访问性树。系统级读屏、真实升级和生产灾备仍需单独验证。

## 9. 测试、发布与回退

[发布与回退操作](release.md)包含跨版本写入、重启、签名包切换及市场核验方法。

**审查时的基线。** 当时复跑 21 个前端测试文件，185 项通过，覆盖 Web 外壳及涉及 P0 的八个插件。Bot 测试出现 `localStorage` 和 React `act` 警告。现有测试仍包含“终端单击删除”“默认每 300 秒重复”和错误的模拟字段，实施时要保留原本的终止、显式重复、按需加载覆盖，并增加相反场景。上轮两条临时复现尚未纳入正式套件。该记录早于四轮实现，不能作为发布结果。

**回归测试入口。** 大型构建前执行 `df -h .` 和 `make disk-usage`。下列为实施时按模块选择的命令。新增用例放回[现有 CI 作业](../ci-performance.md)，保留签名用例、构建预算和失败条件。

```sh
make plugin-test-host
cargo test -p agistack-desktop-control --test opensky_ui_process_e2e
cargo test -p agistack-opensky-ui -p agistack-opensky-plugin
pnpm --filter @agistack/opensky-ui test
pnpm --filter @agistack/skills-rules-ui test src/SkillsPanel.test.tsx
pnpm --filter @agistack/dev-workspace-ui test src/rightbar/TerminalDockTab.test.tsx
pnpm --filter @agistack/agent-runtime-ui test src/workspaceDraftNavigation.test.tsx src/composer/useComposerDraft.test.ts
pnpm --filter @agistack/orchestration-ui test src/SchedulesPanel.test.tsx src/SchedulesProvider.test.tsx
```

| 范围 | 回归与上线条件 |
|---|---|
| 读写与契约 | Rust 单测覆盖真实序列化、并发冲突、失败回执。契约变化后执行 `make export-ts` 和 `make check-export-ts`。按改动选择 `make test-plugin-tools-e2e`、`make test-plugin-sessions`、`make test-plugin-automation` 及 `make test-plugin-catalog`。涉及存储时分别测 SQLite 和实际启用的云存储 |
| 客户端 | `make test-web`、`make test-desktop`、`make test-plugin-clients`，按[15 步](walkthrough.md)复测隔离 Cloud 七插件、十七插件及真实 Electron。覆盖 1440、1280、1100 和小于 768 像素宽度。原生驱动按 A3 另验 |
| 用户可观察结果 | 在上述场景内，侧栏原名搜索命中率 100%，可见主动作因已知无权而失败 0 次，关闭或取消引发不可逆操作 0 次，未知结果导致重复写入 0 次，旧回包清除新稿 0 次。对比前后截图、真实回执和存储结果 |

**发布顺序。** 先提供兼容的服务端保护，再发布依赖它的客户端。旧端遇到歧义写入时拒绝并保留输入，新端不向旧服务发送可能被误解的请求。插件改动按[版本治理](../plugin-version-governance.md)提交变更声明，沿用统一发布流程。主机内置适配器改动一并验证 Host 升级。主观推荐和语义选择继续通过有审计的结构化 Agent 调用，权限、版本、时区与能力检查由系统执行。

**出现回归时。** 入口合并影响操作就恢复原入口，保留同一任务和回执。新写入出现覆盖、串范围或重复执行，先限制受影响写入，保留安全校验与只读核对。草稿索引保留原数据，回退不删新版记录。急停未确认时保持急停和拒绝可用，暂停受影响的自动操作。插件降级不等于恢复用户数据。
