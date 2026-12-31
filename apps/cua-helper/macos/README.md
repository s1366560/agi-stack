# macOS 窗口输入

助手通过标准输入输出与宿主通信，要求 macOS 14 或更高版本。安装签名的
Computer Use 插件后，宿主会校验并加载包内助手。本地开发可用
`make cua-helper` 构建。需要辅助功能权限时，在“隐私与安全性”中授权系统列出的应用。
窗口截图、Vision 文字识别和坐标操作还需要屏幕录制权限。助手在发送事件前检查
`CGPreflightPostEventAccess()`。查询能力不会弹出授权对话框。

## 选择应用与恢复观察

只需查看时，使用 `await cua.getApp(id)`。需要操作时，首次选择就传
`{access:"control"}`。用户明确要求打开应用且 `caps.launchIfNeeded` 为真时，
可以传 `{access:"control", launchIfNeeded:true}`。只有经过本机授权并验证签名身份的
目标可以启动。助手复用唯一运行实例，或请求系统在后台打开唯一的安装项。
若返回 `launch_unconfirmed`，只读查询运行状态，避免重复启动。

只有 `desktopLocked` 为 `false` 才能确认当前用户的桌面可用。锁屏、用户切换或
无法核实控制台时，暂停操作，仍可查询状态和释放已按下的输入。已明确申请操作授权的
Electron 目标只有一个窗口且缺少内容树时，助手可请求该进程提供辅助功能树。
这项请求不修改 macOS 授权。

使用 `win.getSnapshot()` 检查 `truncated` 和 `observationStatus`。
`limit` 表示达到遍历上限，可以选取最新快照的 `rootElementId` 读取局部子树。
`refreshing` 表示读取不完整，`not_exposed` 表示未发现 Electron 内容树。
`win.waitForElement()` 会在原时限内对这两种情况最多追加两次只读检查。
每次读取都会更新控件标识。

已有算式或草稿应优先保留。确需覆盖时，先说明影响并取得这一次的确认。
支持 `caps.expectedField` 时，可通过 `win.invoke(buttonId, {expectedField})`
或 `win.setValue(inputId, text, {expectedField})` 检查同一窗口内的相关字段。
`expectedField` 包含最新快照中的 `elementId` 和已核实的完整字符串 `value`。
缺少值无法证明内容为空。字段变化后，助手拒绝写入。写入后还应独立核对界面上的结果。

## 在已授权的窗口内操作

先读取 `win.getInputCapabilities()`。它返回当前窗口可以尝试的指针、键盘、截图和浮层操作。
权限、窗口数量、前台控件和窗口位置发生变化后要重新查询。
以下示例中的 `win` 来自 `app.getWindow(windowId)`，坐标来自同一窗口刚返回的完整截图。

```js
const caps = await win.getInputCapabilities()
if (caps.pointer.move && caps.pointer.click) {
  await win.mouseMove([x, y])
  inspect(await win.click([x, y]))
}
```

- 完整截图提供一次手势的坐标映射，最多保留 30 秒。可在同一会话的新程序中重新选择
  同一应用的同一原生窗口。新截图会替换旧映射，区域截图和 OCR 会清除映射。
  `relative: true` 使用 0 到 999 的坐标。截图中的受保护区域和当前受保护区域都不可操作。
- `mouseMove` 可以配合 `toggleMouse("left", "down")`、再次移动和 `toggleMouse("left", "up")`。
  完成点击、滚动、拖动或释放按钮后，下一次手势需要重新截图。
  含修饰键的点击、右键、中键和双击都需要完整截图。按元素移动和带选项的元素点击
  还需要本次程序中的最新元素快照。
- 普通按钮点击优先执行已校验的 AXPress。滚动条支持按元素单步滚动。
  指针滚动接收整数行数。键盘按键使用美式布局并接受 `shift`、`control`、
  `alt` 和 `meta`。文字优先通过 AXSelectedText 写入，缺少该能力时才会在经过核实的
  可编辑窗口控件中尝试 Unicode 输入。不会读取或更改剪贴板。
- `sendKeyEvent` 和 `toggleMouse` 按住的输入属于原会话。通过 `getHeldInputs`
  查询，使用 `releaseHeldInputs` 逆序释放。停止或关闭助手时会尝试清理。
  原窗口或焦点无法确认时，助手不会向其他窗口补发抬起事件。此时应检查宿主的释放结果。

## 公开 API 的限制

CoreGraphics 的 `CGEvent.postToPid` 定向到进程。助手会同时检查授权的 AX 窗口、
当前可见窗口和截图中的窗口编号。存在多个候选窗口时拒绝合成事件。
键盘输入还要核实焦点及其祖先均不属于安全控件。可继续使用该窗口支持的 AX 控件操作。
助手不激活应用、不调用全局事件投递或移动系统指针的 API。

应用可能忽略后台事件，也可能因收到事件而自行改变焦点或打开其他窗口。
因此 `dispatched: true` 和 `effect: "unverified"` 只能确认助手已发送事件。
请重新读取目标状态确认效果，避免重复发送。

可见的虚拟指针是忽略鼠标事件的非激活 NSPanel。它按目标窗口排序，并在目标位置被遮挡、
窗口离开原位置或短时超时后隐藏。截图只包含目标窗口。
`virtualCursor` 使用截图像素，`overlayVisible` 表示助手浮层的可见状态。

## 验证

在空闲的 macOS 测试桌面上运行 `make test-cua-macos`。一次性 AppKit 夹具独立记录
画布点击、拖动、滚动、快捷键、前台应用和真实鼠标位置，同时检查安全输入框、
重叠窗口、失效坐标、会话清理和 AX 控件行为。Linux 的语法和离线测试无法证明
macOS 上的事件交付。
