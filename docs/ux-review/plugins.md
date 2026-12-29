# 25 个插件逐项分析

[总方案](README.md) · [修复计划](repair-plan.md) · [15 步实测](walkthrough.md)

按用户要完成的工作归类。标题链接指向各自清单，正文链接指向实际实现。以下为建议，尚未修改产品。标有“实测”的现象见配图，“测试复现”指按服务端字段构造的组件测试，其余为源码审查。优先级取该插件最需要优先处理的一项。

## 开始工作、继续会话、交付

### 01　会话与任务 · [agent-runtime](../../plugins/agistack.agent-runtime/agistack-plugin.toml)

**P0　连续新建后仍能找回原草稿。** 有工作区时，从已保存会话点全局新建可回到草稿。在本地草稿上再次新建、指定根目录或复制环境会分配新 ID。[新建逻辑](../../plugins/agistack.agent-runtime/ui/src/useAgentRuntimeController.ts#L513)和[工作区草稿](../../plugins/agistack.agent-runtime/ui/src/useWorkspaceDraft.ts#L46)只有一份当前索引，[输入内容](../../plugins/agistack.agent-runtime/ui/src/composer/useComposerDraft.ts#L57)按 ID 保存。旧稿有失去入口的风险，尚无证据表明文本已被物理删除。

空稿复用，非空稿按当前账户、项目和工作区留在“草稿”里。换仓不带入正文，附件不能恢复时逐项标注。连续新建两次、复制环境、重启后仍能找回原稿，旧提交回执不能清掉新输入。保留[回显只检查连接](../../plugins/agistack.agent-runtime/ui/src/composer/ModelNotice.tsx#L21)的边界。

### 02　开发工作区与终端 · [dev-workspace](../../plugins/agistack.dev-workspace/agistack-plugin.toml)

**P0　关闭标签与结束进程分开。** [工具栏](../../plugins/agistack.dev-workspace/ui/src/rightbar/TerminalDockTab.tsx#L166)把垃圾桶放在刷新旁，单击直接[请求删除](../../plugins/agistack.dev-workspace/ui/src/rightbar/TerminalDockTab.tsx#L110)，[终端服务](../../crates/harness/src/terminal.rs#L276)会结束进程。[删除会话](../../plugins/agistack.agent-runtime/ui/src/SessionMenu.tsx#L41)也会触发[清理关联终端](../../plugins/agistack.dev-workspace/backend/src/terminals.rs#L113)。把结束运行中进程放进次级菜单，确认中列出目录、会话和影响数量。普通关标签只断开，取消发零次删除，确认只发一次。

[单 Git 仓库](../../plugins/agistack.dev-workspace/ui/src/WorkspaceSelector.tsx#L93)最多显示工作区、目录数、分支和工作树四个相邻入口。收成“仓库 · 分支”，多仓展开后再指定主仓。已固定的会话只读并允许复制环境。分支重名在选择时给“使用已有分支”或改名，不能自动切仓。本次 Cloud 未启用该插件，桌面路径待实机验证。

### 03　工作区读写与工具 · [tools-workspace](../../plugins/agistack.tools-workspace/agistack-plugin.toml)

**P1　一个说明区，两层约束。** [文件访问和执行配置](../../plugins/agistack.tools-workspace/agistack-plugin.toml#L229)与[全局工具审批](../../plugins/agistack.agent-runtime/ui/src/AgentSettings.tsx#L107)影响同一次操作。并排解释“允许访问哪些文件”和“哪些操作会再询问”，明确当前生效值及下次启动默认值。保留现有条件显示和高危确认。执行被拒后直达实际约束，修改审批不得扩大文件范围，普通会话不显示无关的 Bot 容器选项。

### 04　工具面板 · [rightbar](../../plugins/agistack.rightbar/agistack-plugin.toml)

**P1　实测 02。** Cloud 默认有面板容器，七个默认插件都不提供工具标签。[右栏可用性](../../apps/web/src/host/rightbar/useRightbar.tsx#L84)只检查容器就绪，底栏已检查可放入该处的条目。[空态](../../plugins/agistack.rightbar/ui/src/Guide.tsx#L129)把安装问题交给用户。

统一计算是否存在可用内容、可恢复标签或可修复故障。没有时同时隐藏顶栏入口、命令和快捷键动作。安装首个工具后自动出现入口，保持收起。停用最后一个工具时不清空用户布局，不影响正在输入的文字。

### 05　计划、待办与审批 · [plan-todo](../../plugins/agistack.plan-todo/agistack-plugin.toml)

**P1　一次决策，两个查看位置。** [输入区](../../plugins/agistack.plan-todo/ui/src/composer.tsx#L54)与[计划标签](../../plugins/agistack.plan-todo/ui/src/PlanPreviewTab.tsx#L39)重复进度和审批，正文展示、退回按钮层级不同。复用一套计划正文、反馈和操作组件。当前会话只保留一组可提交按钮，另一处显示摘要和“定位到审批”。任务进度与是否允许执行分别说明。

沿用[按版本校验与回读](../../plugins/agistack.plan-todo/ui/src/provider.tsx#L167)。打开侧栏不抢输入焦点，两端快速点击只提交一次。计划变更后保留旧反馈供对照，不把它预填到新审批，不把批准当成发送草稿。

### 06　文件变更与交付物 · [deliverables](../../plugins/agistack.deliverables/agistack-plugin.toml)

**P1　实测 13。** [主视图](../../plugins/agistack.deliverables/ui/src/ChangesDeliverablesPanel.tsx#L189)和[侧栏审查](../../plugins/agistack.deliverables/ui/src/ChangesReviewTab.tsx#L195)已有公共数据和回退确认，复制路径、打开文件、分栏与成功提示仍有差异。改为同一审查组件的宽窄布局，共享选中文件、版本和结果，交付版本保留独立入口。

没有工作区服务时保留能用的交付物，隐藏不可用的回退和无效刷新。空态写“报告和文件会出现在这里”，工具名移至详情。全屏与侧栏来回切换不丢选择，文件被别人修改后禁止用旧版本直接回退。

## 模型、自动任务与协作

### 07　模型和提供商 · [llm-router](../../plugins/agistack.llm-router/agistack-plugin.toml)

**P1　实测 01、05。** [模型入口](../../plugins/agistack.llm-router/ui/src/composer/ModelSelector.tsx#L109)更改全局默认，已有回读检查和可访问名称，视觉上容易只看到模型名。输入区常显“全局默认 · 模型名”，Bot 单独标“跟随默认”或“仅此 Bot”。[凭据编辑](../../plugins/agistack.llm-router/ui/src/LlmModelsSettingsPanel.tsx#L186)只保留在提供商处。

已配置且可推理时不展示设置向导。只能回显时，按配置权限提供“连接模型”或“复制给管理员的说明”。区分已保存、已验证连接、可执行。验证不发送草稿、不自动启用付费模型，切换失败原值可见，结果未知时只回读。

### 08　定时计划与后台任务 · [orchestration](../../plugins/agistack.orchestration/agistack-plugin.toml)

**P0　测试复现，实测 06、07。** [目标](../../plugins/agistack.orchestration/contracts/src/services.rs#L7)返回 title 和 acceptance_criteria，[任务](../../plugins/agistack.orchestration/backend/src/service.rs#L140)返回 job_id、label 和 status。[界面手写类型](../../plugins/agistack.orchestration/ui/src/SchedulesPanel.tsx#L15)与[渲染](../../plugins/agistack.orchestration/ui/src/SchedulesPanel.tsx#L356)分别查 summary 或 goal、title 或 name，已有目标显示为空，有名称的任务仅显示 ID。[现有测试](../../plugins/agistack.orchestration/ui/src/SchedulesPanel.test.tsx#L58)也用了界面期待的字段。改用 Rust 导出 DTO，验证标题、验收条件和任务名称。无会话、读取中、无权、失败、已读空分别显示。

[默认每 300 秒重复](../../plugins/agistack.orchestration/ui/src/schedulePlan.ts#L14)改为单次，用户明确打开重复才展开频率。保留[服务端预览](../../plugins/agistack.orchestration/ui/src/ScheduleEditor.tsx#L64)。[取消](../../plugins/agistack.orchestration/ui/src/SchedulesPanel.tsx#L176)实际[停用并清除下一次触发](../../plugins/agistack.orchestration/backend/src/schedules/shared.rs#L265)，文案改为“停止后续运行”，说明对本次执行的影响。停用后不再展示同一动作，服务端支持并验证恢复后才提供恢复。

### 09　多步工作流 · [workflows](../../plugins/agistack.workflows/agistack-plugin.toml)

**P0　实测 06、07 看到了表单，覆盖风险来自源码。** [注册表单](../../plugins/agistack.workflows/ui/src/WorkflowPanel.tsx#L186)要求手填 ID，[后端仅允许平台管理员注册全局定义](../../plugins/agistack.workflows/backend/src/plugin.rs#L493)，[服务按同 ID 替换](../../plugins/agistack.workflows/backend/src/service.rs#L184)，[SQLite 也会更新原记录](../../crates/storage-sqlite/src/state_store.rs#L486)。新建自动给 ID，发生冲突拒绝覆盖。更新单独入口，明确全局影响、旧版本与差异。没有权限时不展示注册表单，明确拒绝和结果未知分开处理。

[与定时计划的组合](../../apps/web/src/plugins/packages/ScheduleSurfaces.tsx#L16)使工作流依赖计划页面可见。提供独立可定位的工作流子页，默认从历史选运行，手输 ID、嵌套输入和 YAML 进高级操作。单独启用工作流应能进入，停用调度不撤销其他插件授权。

### 10　子智能体协作 · [subagent-team](../../plugins/agistack.subagent-team/agistack-plugin.toml)

**P1　实测 09。** [空态](../../plugins/agistack.subagent-team/ui/src/locale.ts#L59)让用户自己理解 DAG 和工具，[看板](../../plugins/agistack.subagent-team/ui/src/TeamBoardPanel.tsx#L164)把修订号与依赖标识带到日常使用。默认只显示谁在做、等谁、需要我做什么。能分派时“回到会话分派任务”带入上下文，准备可编辑的请求。无权限只给可行下一步。保留[连带停止数量确认](../../plugins/agistack.subagent-team/ui/src/TeamControls.tsx#L79)。任务 A 阻塞 B 时直接展示 A 的名称，技术标识放详情。

### 11　Bot 工作台 · [bot](../../plugins/agistack.bot/agistack-plugin.toml)

**P0　实测 14 仅覆盖无权访问。** 以下三条是独立的代码路径。

- [Bot 和团队记忆共用输入](../../plugins/agistack.bot/ui/src/MemoryModal.tsx#L229)。切范围不会自动写入，再提交会用新范围。按身份、范围和对象分开暂存，按钮写“添加到团队记忆”。[私有记忆删除](../../plugins/agistack.bot/ui/src/PrivateMemory.tsx#L113)与弹窗行为不同，[待确认项删除没有撤销日志](../../crates/bot-runtime/src/memory.rs#L537)。只为真正可恢复的项目提供撤销。切到团队后原稿不出现，切回可找回。
- [批量模型设置](../../plugins/agistack.bot/ui/src/TeamConsoleOpsPanels.tsx#L87)默认提交空提供商与模型，[运行时无条件写两项](../../crates/bot-runtime/src/inbox.rs#L248)。每个字段默认保持，清除覆盖和跟随全局需显式选择。零差异禁提交，按对象校验版本。只调推理强度后，不同 Bot 的原模型都不变。
- [会话日程](../../plugins/agistack.bot/ui/src/Routines.tsx#L132)与[团队日程](../../plugins/agistack.bot/ui/src/TeamConsoleRoutines.tsx#L192)操作同类记录。合并编辑器、历史和反馈，入口只传目标及权限。单一已绑定目标自动带入，团队多目标不预选首项。保留默认停用、暂停恢复和删除确认。与普通定时任务共用时间控件，保留各自执行主体和报告限制。

### 12　Bot 委派给工作区智能体 · [bot-agent-bridge](../../plugins/agistack.bot-agent-bridge/agistack-plugin.toml)

**P2　不新增页面。** [桥接插件](../../plugins/agistack.bot-agent-bridge/agistack-plugin.toml#L31)为 Bot 提供隔离的智能体会话通道，[Bot 依赖是可选的](../../plugins/agistack.bot/agistack-plugin.toml#L29)。在同一个委派选择器列出已授权对象和可用工作区。目标不可用时显示具体阻塞，不让用户先判断桥接协议。停用后不再发新任务，保留已发生的执行记录。

### 13　Bot 委派给外部代理 · [bot-acp](../../plugins/agistack.bot-acp/agistack-plugin.toml)

**P2　统一发现，独立授权。** [外部代理通道](../../plugins/agistack.bot-acp/agistack-plugin.toml#L28)与[访问设置](../../plugins/agistack.bot/ui/src/AcpAccess.tsx#L29)仍由各自负责方管理。用户看到外部目标名称、会传出的内容和工作区范围。第一次跨边界明确确认，改目标不继承原批准，撤权后不静默换用另一通道。外部代理、Bot 对话和子任务不能互相替代。

## 设备、环境、连接与执行

### 14　设备与远程执行 · [cloud-edge](../../plugins/agistack.cloud-edge/agistack-plugin.toml)

**P0　实测 01、12。** [设备页](../../plugins/agistack.cloud-edge/ui/src/DevicesAndTasksView.tsx#L96)用空数组初始化，失败后仍从数组长度显示零。[输入区](../../plugins/agistack.cloud-edge/ui/src/ExecutionTargetSelector.tsx#L81)按会话读目标，[宿主顶栏](../../apps/web/src/host/WorkspaceStatusBar.tsx#L96)由运行模式和事件推导位置，缺少当前会话维度。两者存在说法不一致的风险，未实测跨设备错派。

分别标明“服务连接”和“本次任务执行位置”。目标由一个会话级查询供各处展示。只有一个已确认目标时只显示名称，未知或设备失联时停止派发，保留草稿。切换 A、B 会话时旧回包不能污染新目标。确认期间掉线要撤下提交动作。[远端审批](../../plugins/agistack.cloud-edge/backend/src/task_dispatcher.rs#L651)在有权的目标处理，不代批、不自动转本机。

### 15　云端沙箱 · [cloud-sandbox](../../plugins/agistack.cloud-sandbox/agistack-plugin.toml)

**P1　配置前排除已知不支持的组合。** [配置界面](../../plugins/agistack.cloud-sandbox/ui/src/client.tsx#L430)与[持久化能力测试](../../plugins/agistack.cloud-sandbox/backend/src/durable_mode_tests.rs#L198)表明服务端已有持久工作区能力差异。选定不支持持久化的提供方后不再提供新建持久卷的选项。若已有配置依赖持久存储，明确解释冲突并阻止保存，不能悄悄切临时空间。用户只需知道文件是否保留，模板、代理及回退策略交给管理员。

### 16　浏览器 · [browser](../../plugins/agistack.browser/agistack-plugin.toml)

**P1　只呈现实际具备的观察能力。** [浏览器标签](../../plugins/agistack.browser/ui/src/BrowserLiveTab.tsx#L95)按需读取 URL 和预览图，[标准侧车状态](../../crates/plugins/src/execution/mcp_sidecar/status.rs#L81)不保证提供这些字段。仅有连接状态时称“浏览器连接”，有画面才称预览。桥接异常直接链接到对应连接设置。自动发现不扩大对现有浏览器的访问权限，暂停浏览器 A 不影响 B。

### 17　电脑控制 · [cua](../../plugins/agistack.cua/agistack-plugin.toml)

**P1　复用控制状态与授权引导。** [控制面板](../../plugins/agistack.cua/ui/src/CuaLiveTab.tsx#L85)展示驱动、平台、输入策略与会话数，标题应准确表明这是状态。默认显示当前电脑、是否可接管和缺少的授权。把驱动标识移至详情。[从系统设置返回后刷新](../../plugins/agistack.cua/ui/src/ComputerUseSettingsPanel.tsx#L152)值得沿用。已授权不再提示授权，未获准时准确指明要授权的进程。保留[再读确认暂停](../../packages/plugin-ui-sdk/src/automation.tsx#L110)和独立暂停来源。

### 18　Opensky 原生助手 · [opensky](../../plugins/agistack.opensky/agistack-plugin.toml)

**P0　四条高影响链路均需实机验证。**

1. [浏览器审批要求滚到底](../../plugins/agistack.opensky/backend/src/browser.rs#L562)，[状态机](../../apps/opensky-ui/src/state_input.rs#L397)依赖触底信号。[macOS](../../apps/opensky-ui/src/platform/macos/mod.rs#L478)、[Windows](../../apps/opensky-ui/src/platform/win32/wndproc.rs#L255)、[X11](../../apps/opensky-ui/src/platform/x11/input.rs#L114)、[Wayland](../../apps/opensky-ui/src/platform/wayland/input.rs#L246)均传 false，[分发层](../../apps/opensky-ui/src/dispatch.rs#L226)直接透传，[单测](../../apps/opensky-ui/src/state_tests.rs#L231)直接给 true。需要阅读的请求可能一直不能批准。按真实换行和视口判断是否已读到底，短文本无须制造滚动，缩放后重新核实。保留防误触等待，始终可拒绝，绝不自动批准。
2. [急停清理](../../plugins/agistack.opensky/backend/src/plugin/state_ops.rs#L355)忽略释放输入等错误，[接口](../../plugins/agistack.opensky/backend/src/routes.rs#L194)仍返回停止成功，[工作台](../../plugins/agistack.opensky/ui/src/OpenskyWorkbench.tsx#L387)提示已停止。紧急按钮永远一键生效，立即阻止新动作，分别核对输入释放、浏览器与录制结果。部分失败显示“已阻止新操作，仍在确认键鼠释放”，不承诺整机已安全。
3. [保存偏好](../../plugins/agistack.opensky/ui/src/OpenskySettingsPanel.tsx#L180)吞掉切屏异常，[目标显示器失联](../../plugins/agistack.opensky/backend/src/routes/desktop_env.rs#L129)会被拒绝。分别显示“偏好已保存”和“屏幕未切换”，回读实际屏幕，等待重新选择前不在其他显示器执行。
4. [运行旁的删除与学习操作](../../plugins/agistack.opensky/ui/src/OpenskyWorkbench.tsx#L589)可直接[移除流程](../../plugins/agistack.opensky/backend/src/workflows.rs#L578)，[再次学习会替换原记录](../../plugins/agistack.opensky/backend/src/plugin/state.rs#L681)。删除移到更多操作，明确名称和不可恢复性。学习版自动生成内部标识，名称允许中文，显示[剩余五分钟窗口与 32 步上限](../../plugins/agistack.opensky/backend/src/learning.rs#L19)。保存或明确放弃前拒绝覆盖，继续只在内存保存脱敏记录。

### 19　MCP 服务 · [mcp](../../plugins/agistack.mcp/agistack-plugin.toml)

**P1　实测 08。** [页面装配](../../apps/web/src/plugins/packages/McpView.tsx#L29)在服务器前插入 320–540 像素的完整技能区。[服务列表](../../plugins/agistack.mcp/ui/src/McpSettingsPanel.tsx#L242)成为第一屏主体，相关技能只留摘要或跳转。默认展示连接、工具数和可修复错误。点“添加连接”后才展开表单，可依据地址协议预填可用类型。保留只读说明、断开与删除的区别。共享凭据不暴露在诊断信息中。

### 20　代码智能 · [lsp](../../plugins/agistack.lsp/agistack-plugin.toml)

**P2　静默使用标准配置。** [配置清单](../../plugins/agistack.lsp/agistack-plugin.toml#L109)已有默认启动方式与旧路径兼容。保留自动选择，索引中显示进度或稍后自动重查，明确区分“仍在建立索引”和“找不到定义”。只在缺少程序或用户选择自定义时展示路径。与 MCP 共用连接诊断，代码导航仍留在文件上下文中。

### 21　技能和项目规则 · [skills-rules](../../plugins/agistack.skills-rules/agistack-plugin.toml)

**P0　新建不能覆盖已有文件。** [表单](../../plugins/agistack.skills-rules/ui/src/SkillsPanel.tsx#L231)新建不传旧版本，[写入检查](../../plugins/agistack.skills-rules/backend/src/plugin.rs#L312)使用[租户开关修订号](../../plugins/agistack.skills-rules/backend/src/overrides.rs#L75)，[临时文件重命名](../../plugins/agistack.skills-rules/backend/src/skills_fs.rs#L303)可能替换同名 SKILL.md。新建原子拒绝同名，编辑校验当前工作区、路径和实际内容版本，冲突提供“对比”和“另存”，保留本地正文。外部编辑后再保存不能覆盖对方修改。

完整编辑器留在“技能与项目规则”，会话和 MCP 只带入相关对象。云端先检查分项权限，再显示创建、启停和扫描。可自动发现的规则不要求用户反复扫描，保留故障重查。

### 22　插件发现与安装工具 · [plugin-tools](../../plugins/agistack.plugin-tools/agistack-plugin.toml)

**P2　共用一次安装任务。** [工具实现](../../plugins/agistack.plugin-tools/backend/src/plugin.rs#L100)和[插件中心](../../apps/web/src/components/PluginsPanel.tsx#L285)分别服务对话和管理。会话推荐卡片应沿用同一检查、权限差异、任务进度和结果，避免要求用户重新搜索、重新选包。缺少权限时仅展示可复制的请求摘要。重复打开不再入队，取消仅对应尚可取消的任务，不新增一级页面。

### 23　程序化工具调用 · [ptc-wasm](../../plugins/agistack.ptc-wasm/agistack-plugin.toml)

**P2　让执行细节留在工具内部。** [程序化调用](../../plugins/agistack.ptc-wasm/backend/src/plugin.rs#L298)对用户显示正在处理的对象、授权范围、进度和失败位置，代码及技术日志按需查看。与电脑控制的专用执行环境保留独立权限、限额和隔离，不能因同名工具直接合并。执行失败保留已完成步骤和待核实项，不自动重放可能写入的步骤。

## 记忆、审计和结果

### 24　项目记忆与图谱 · [memory-graph](../../plugins/agistack.memory-graph/agistack-plugin.toml)

**P1　实测 10。** [编辑与搜索](../../plugins/agistack.memory-graph/ui/src/MemoryGraphPanel.tsx#L266)同屏，先出现存储术语。默认搜索和最近结果，点击“新增记忆”才展开输入，按关联展开图谱。保留列表与图谱独立失败、重试和撤权清除。新记录标明保存项目。未确认写入先查回执或原记录，不清空当前查询，不凭相似标题判定成功。

[提炼操作](../../plugins/agistack.memory-graph/ui/src/MemoryGraphPanel.tsx#L234)统一呈现来源会话、调用模型及可能写入的项目，权限不足或无会话时不提供执行动作。Bot 私有、群组、团队和项目记忆只共享交互模式，禁止自动跨范围复制。

### 25　运行与审计 · [observability](../../plugins/agistack.observability/agistack-plugin.toml)

**P1　实测 11。** [审计页提炼](../../plugins/agistack.observability/ui/src/ObservabilityPanel.tsx#L91)经[宿主受限命令](../../apps/web/src/plugins/packages/uiServices.ts#L108)调用与记忆页相同的操作。查询保留在此，执行由记忆插件负责。审计页可用“在记忆中提炼”带入已授权会话，返回时保留原筛选。提炼进行中跨页显示同一进度，超时不重复请求。停用记忆插件不阻止查审计。

日常首先显示失败任务、等待用户或异常用量。KV 缓存、版本号和运行矩阵移到诊断，管理员仍能直达。检查失败不要显示为零次。普通用户只能看到其权限范围内的记录。
