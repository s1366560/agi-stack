# 四轮体验改动的发布与回退

[修复计划](repair-plan.md#9-测试发布与回退) · [版本治理](../plugin-version-governance.md#372-stage-4b-正式切换运行手册与旧分支迁移步骤) · [修复前的工作台](walkthrough.md)

## 在隔离环境复测

使用临时数据目录、测试发布者签名和本地回显模型。在安装依赖、检查磁盘空间后执行下列命令。跨套件复用时仅缓存同一次构建的未签名输入。每个测试独立生成密钥并验证签名。

```sh
make plugin-test-host
make check-export-ts test-web test-desktop
make test-plugin-tools-e2e test-plugin-sessions test-plugin-automation test-plugin-catalog
make test-plugin-clients
```

- [工作台](../../tests/e2e/plugin_ux_journey.mjs)先安装七个插件，再扩到十七个，验证导航原名搜索、草稿、只读权限和通知。可设置 `AGISTACK_REVIEW_DIR` 保存截图。用户输入留在会话，预览和关闭不能提交消息。
- [技能回退](../../tests/e2e/plugin_ux_rollback.mjs)让两个同名创建竞争，只有一个能成功。切到新版后写入、停用，再退回旧包并重启。原件、文件版本和停用状态都要保持。旧格式覆盖、过时编辑和重复创建均应返回冲突。
- [工作流保护](../../tests/e2e/plugin_opensky_upgrade.mjs)在更新和回退前后核对对象。旧主机缺少保护能力时保留查看和急停，隐藏可能覆盖学习草稿或删除工作流的操作。旧端发送的无条件删除应被拒绝。
- [云端会话](../../tests/e2e/plugin_cloud_state.mjs)确认原面板仍绑定同一会话和插件版本。SQLite 随进程更换代次，PostgreSQL 的共享代次跨进程保持。切换插件版本不得改变仍有效的原面板代次。

云存储测试使用空的专用 PostgreSQL 数据库和回环 MinIO。由测试环境注入 `TEST_DATABASE_URL`、`AGISTACK_MINIO_FIXTURE_ENDPOINT`、`AGISTACK_MINIO_FIXTURE_ACCESS` 和 `AGISTACK_MINIO_FIXTURE_SECRET`。同一轮会话测试只初始化一个管理员，各项目和桶独立。再次运行或测试[市场偏好恢复](../../tests/e2e/plugin_local_market_ui.mjs)时使用另一套空库。无云端测试环境时核对跳过项，不能把 SQLite 通过算作云存储验收。

## 按依赖关系发布

1. 先验证包含新写入保护的 Host。旧端对已存在的技能和工作流发起覆盖时应返回冲突。新版向旧主机发送的字段不能被解释成旧版覆盖请求。原生适配器、桌面菜单和 Web 外壳需要对应的应用构建。
2. 业务 PR 只提交源码和变更声明。主线通过后按[统一发布流程](../plugin-version-governance.md)读取已验签的市场基线并生成 Release PR。确认客户端与原生平台覆盖，保留延后发布项。禁止重打已发布的同版本包。
3. 在正式发布后取得线上 v2 索引与签名，使用 `agistack-host plugin index-verify` 和仓库受信任的发布者公钥验签。逐项核对发布目标版本、下载资产与签名，确认复用项仍可用。按版本治理刷新发布后状态。市场上架、应用构建、生产环境升级分别确认。

## 分情况回退

- **入口或布局故障**　恢复上一个受信任的界面版本。重开原会话、同一审批和原任务，确认草稿仍可读。保留新版草稿及其索引，切勿自动发送、再次审批或重建任务。
- **写入状态不明、范围异常或发生覆盖**　先暂停相关写入，保留查询、拒绝和急停。按原操作号、对象版本和真实存储核对是否生效。保留新版服务端保护，旧主机与旧客户端同时恢复可能重新允许覆盖。
- **急停未确认**　继续限制自动控制，逐项检查真实停止回执和受影响进程。不得把面板消失视为已停止。
- **已发布的包有缺陷**　已安装环境可从插件详情退回上一份兼容的已签名包。核对版本、任务和数据后再恢复写入。市场修复经新变更声明和前向版本发布，保留已有签名和资产。插件回退不会还原数据，也不会还原已经结束的进程。
