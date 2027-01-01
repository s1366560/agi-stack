# 自动化组件包

在支持 `package:automations-v1` 的宿主上，安装一个 `agistack.automations` 归档就能管理定时任务、后台任务、目标和工作流的版本。已有安装可以继续独立使用。选择接管后，两项功能同时更新或回滚，仍可分别启停和授权。

| 安装前的状态 | 接管后的行为 |
| --- | --- |
| 没装过任何组件 | 两个组件都关闭。按需启用，通知等可选权限需单独授权。 |
| 只装过一个组件 | 已有组件保留状态、配置与权限，新组件关闭。 |
| 两个组件均已安装 | 各自保留状态、配置与权限。任一组件不能安全接管时，整包安装失败。 |

宿主保留 `agistack.orchestration` 和 `agistack.workflows` 的执行身份、安装标识、存储、运行记录和检查点。外层包只负责版本管理，没有运行权限。无需复制数据库或改写旧记录。

## 在本机构建

在仓库根目录使用 `make plugin-local PLUGIN=agistack.automations`，命令会在开发环境的私有临时目录中构建并签名两个组件，最终向本地市场写入一个自动化包。开发密钥和本地市场的隔离规则见[插件 CLI](plugin-cli.md)。

首次构建会在本地开发目录的 `automation-inputs/` 保留未单独发布的签名组件。再次构建时优先验证已单独发布的同版本制品，再查找这个私有目录。签名者与内容一致时复用原签名，避免时间戳变化导致接管失败。发现同版本内容冲突时，原有自动化包保持不变。验证不同源码可以使用独立的开发工作树。

有现成的已签名组件时，可以用下列命令离线合包。先将 `ORCHESTRATION_PKG` 和 `WORKFLOWS_PKG` 设为两个原始归档的路径，`RELEASE_VERSION` 设为外层包的版本，`PUBLISHER_KEY` 设为原发布者私钥路径，`TRUSTED_KEYS` 指向已核验的公钥表。签名和公钥表格式见[签名和验证](plugin-cli.md#签名和验证)。

```sh
set -eu
agistack-host plugin verify "$ORCHESTRATION_PKG" --trusted-keys "$TRUSTED_KEYS"
agistack-host plugin verify "$WORKFLOWS_PKG" --trusted-keys "$TRUSTED_KEYS"
agistack-host plugin bundle-automations \
  --version "$RELEASE_VERSION" --out-dir dist \
  --orchestration "$ORCHESTRATION_PKG" --workflows "$WORKFLOWS_PKG"
release="dist/agistack.automations-$RELEASE_VERSION.agipkg"
agistack-host plugin sign "$release" --key "$PUBLISHER_KEY"
agistack-host plugin verify "$release" --trusted-keys "$TRUSTED_KEYS"
```

外层包与每个组件必须由同一发布者签名。归档只接受两个指定身份的并行 Wasm 组件，并校验各自的清单与兼容性。外层签名覆盖两个完整归档的摘要。不要重新签署已发布的相同版本，时间戳变化也会改变归档。

## 预检与接管

1. 确认宿主信任发布者，且组件要求的依赖可用。当前两个组件均依赖 Agent Runtime。
2. 在插件管理页选择自动化包，检查各组件版本、必需权限和接管后的状态。API 客户端可调用 `POST /api/v1/plugins/inspect`，确认 `entries_valid` 和 `trusted` 后，将返回的 `package_sha256` 作为 `expected_sha256` 传至 `POST /api/v1/plugins/install`。等待安装任务完成。
3. 需要启用新功能时，单独打开对应组件。对一个组件授予的权限不会转移到另一个组件。外层包没有启停和授权开关。

首次安装可以[重复传入 `--plugin-package`](plugin-cli.md)，同时提供自动化归档和 Agent Runtime。即使先列出自动化归档，宿主也会先安装所需的运行时。缺少必需依赖或存在循环依赖时，整批在写入前停止。再次启动不会改变组件开关。

已有组件须有可验证的并行安装记录和原发布者签名。遇到旧式目录、损坏的制品、发布者变化、同版本不同内容、降级或新增必需权限时，先处理原组件的冲突，再重试接管。只补装缺失项的批处理不能接管旧组件，也不能同时选择外层和子组件。

## 更新、回滚与解除管理

- 升级时，宿主先准备两个组件及外层包，再一次性提交版本和配置。未完成的流程或仍在使用的面板占用旧版本时，保留现状，待工作结束再重试。
- 成功升级后可从外层包回滚到上一个完整签名版本，无需重新下载。首次接管没有上一份外层包可供回滚。若要恢复独立管理，请解除合包管理。
- 卸载外层包会保留两个独立本地组件及其数据。要删除组件，请在解除管理后分别卸载。已接管的组件不能单独升级、降级或卸载。
- 重启时会复核三份签名、摘要和选中版本。发现组件缺失或损坏时，宿主跳过整组加载并记录错误。请恢复完整的受信制品和对应安装记录后重启。

## 官方市场发布

统一发布计划为外层包分配独立版本。任一组件发布新版本时，计划会同时安排外层包更新。发布工作流使用计划选定的已签名组件。复用旧组件时按线上签名索引核验原归档摘要。所有待发布制品通过检查后，工作流才开始上传。

市场在 v2 和 v3 索引提供外层包。发布前须有满足能力要求的已发布客户端，旧版客户端继续获取独立组件。详情见[插件版本治理](plugin-version-governance.md)。

### 单独发布一个组件

当只有 Workflows 需要发布时，在 `$PUBLISHED` 中放入已签名的历史归档，在 `$CANDIDATES` 中放入同版本的候选归档。运行以下预览命令。

```bash
node scripts/plugin-governance/cli.mjs release-pr --plugin agistack.workflows \
  --published-dir "$PUBLISHED" --candidate-dir "$CANDIDATES" \
  --plugin-cli ./target/debug/agistack-plugin
```

也可选择 `--plugin agistack.orchestration` 单独发布调度组件。两个命令均会在组件实际升级时自动为 Automations 外层包分配补丁版本。另一个组件沿用原签名归档，无需提供其候选包。计划将未选中的组件标记为 `deferred_not_selected`，保留其待发变更及原发布记录。外层包在发布阶段由两个签名组件生成。

若变更声明指定了原子发布组，使用 `--release-group <组名>`。例如，两个组件同时声明 `release_group = "automations"` 时，应选择 `--release-group automations`。仅其中一个组件有独立变更时，无需声明发布组。创建正式发布 PR 及客户端证明的说明见[选择发布范围](plugin-independent-delivery.md#选择发布范围)。

### 复用组件在签名索引中缺失时

合包发布会停止，保留原发布计划。GitHub Release 的文件名和本地发布记录都不能替代线上签名索引。请先单独修复索引。

1. 根据计划中的组件 ID 和版本，从对应 GitHub Release 下载原始 `.agipkg`。运行 `agistack-host plugin verify <原归档> --trusted-keys market/trusted-publishers.json`，将输出的标签、签名者和 SHA-256 与 `market/release-state.json` 中同一版本的受信发布记录逐项比对。缺少记录、制品损坏或任何一项不符时，暂停发布并查明原因。不要重签同一版本或手改摘要。
2. 使用无待发布项的受信主线版本单独运行 [Plugin Market Index](../.github/workflows/plugin-market-index.yml)。有待发布计划时，可重跑计划合入前、仍适用的主线索引任务。确认调度结果为 `INDEX_ONLY_REUSE_PUBLISHED` 或 `PLAN_ALREADY_FULFILLED_INDEX_ONLY`，`publish_targets` 为空。工作流从原始签名制品重建索引，验签后部署到 Pages。只读预览不会部署。若无法保证保留所有已发布版本，停止修复。
3. 重新下载线上 `v3/index.json` 和同目录的 `index.json.sig`，运行 `agistack-plugin plugin index-verify v3/index.json --trusted-keys market/trusted-publishers.json`。尚未首次发布 v3 索引的市场可使用已签名的 v2 索引。确认组件版本唯一且摘要和签名者与原记录一致，再重跑合包发布。若发现版本漂移，重新制定发布计划。

### 动态 Cloud

工作副本在同一个期望修订上检查发布者、组件版本、授权及服务依赖。三份已验签归档分别存为内容寻址制品，再在一个 PostgreSQL 事务中激活制品并提交包、行和配置。回退从保留的外层签名包读取两个原始归档，按当前信任重新验证。字节未变的已接管组件不会推进修订或改写回退槽。

每个副本先验证选中的组件与签名外层相符，再发布本地运行代。组件的修订号随自己的安装递增，不能拿来与外层修订号相比较。客户端等待任务完成后还要确认所有在线副本均已同步。解除管理只修改成员归属和修订号，版本、配置、授权和业务数据保持不变。旧版 Cloud 如仅写入外层记录，副本启动时会在校验可信外层归档后按期望修订补齐缺失组件。两个副本并发启动时以一次提交为准。已有组件与归档冲突时先解除旧包管理。
