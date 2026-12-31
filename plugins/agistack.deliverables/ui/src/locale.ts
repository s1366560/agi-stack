export const en = {
  'rightbar.description.changes': 'Review changes and deliverables',
  'rightbar.tab.changes': 'Changes',
  'rightbar.changes.unified': 'Unified',
  'rightbar.changes.split': 'Split',
  'rightbar.changes.revert': 'Revert',
  'rightbar.changes.workspaceRequired': 'This environment cannot show local file changes.',
  'deliverables.localUnavailable': 'This environment cannot show local file changes.',
  'deliverables.retryArtifacts': 'Retry deliverables',
  'deliverables.versionMissing': 'Read only. File version unavailable.',
  'rightbar.changes.failed': 'Could not read changes. Check your workspace and Git repository.',
  'rightbar.changes.retry': 'Retry',
  'rightbar.changes.clean':
    'Working tree is clean. File edits from the agent will appear here for review.',
  'rightbar.changes.deliverables': 'Deliverables ({count})',
  'deliverables.title': 'Workspace Git Changes',
  'deliverables.ambiguous': 'This path exists in more than one folder. Select the file to review.',
  'deliverables.missing': 'This file is no longer in the current changes.',
  'deliverables.pick': 'Choose a file',
  'deliverables.readOnly': 'Read only',
  'deliverables.view': 'View {title}',
  'deliverables.older': 'Show older deliveries',
  'deliverables.latest': 'Latest delivery',
  'deliverables.history': 'Show history',
  'deliverables.loadingHistory': 'Loading history…',
  'deliverables.loadingLatest': 'Loading deliveries…',
  'deliverables.filesCount': '{count} files',
  'deliverables.refresh': 'Refresh',
  'deliverables.loading': 'Loading...',
  'deliverables.cleanFull':
    'Working tree is clean. Edits made by the agent will appear here for line-by-line review or single-file revert.',
  'deliverables.modifiedFiles': 'Modified Files',
  'deliverables.revert': 'Revert',
  'deliverables.openFile': 'Open file {path}',
  'deliverables.copyPath': 'Copy Path',
  'deliverables.noDiff': '(no textual diff)',
  'deliverables.sectionTitle': 'Session Deliverables',
  'deliverables.empty':
    'Reports and files from this session will appear here.',
  'deliverables.reverted': 'Reverted "{path}" to HEAD.',
  'deliverables.noRevertNeeded': 'No revert needed for "{path}".',
  'deliverables.revertFailed': 'Revert failed: {error}',
  'deliverables.copiedPath': 'Copied path "{path}".',
  'deliverables.diffViewMode': 'Diff view mode',
  'deliverables.confirmRevertTitle': 'Revert file changes?',
  'deliverables.confirmRevertDescription':
    'Discard uncommitted edits in "{path}" and restore the file to HEAD? This action cannot be undone.',
  'deliverables.confirmRevertAction': 'Revert File',
  'deliverables.deleteNew': 'Delete new file',
  'deliverables.deleteNewTitle': 'Delete this new file permanently?',
  'deliverables.deleteNewDescription': '"{path}" has no committed version. This permanently deletes the file from disk and cannot be undone.',
  'deliverables.deleteNewAction': 'Permanently delete new file',
  'deliverables.deleted': 'Deleted "{path}" from disk.',
  'deliverables.cancel': 'Cancel',
} as const;

export const zhCN: Record<keyof typeof en, string> = {
  'rightbar.description.changes': '审阅代码变更与交付物',
  'rightbar.tab.changes': '变更',
  'rightbar.changes.unified': '合并视图',
  'rightbar.changes.split': '分栏对比',
  'rightbar.changes.revert': '还原',
  'rightbar.changes.workspaceRequired': '当前环境不支持查看本地文件变更。',
  'deliverables.localUnavailable': '当前环境不支持查看本地文件变更。',
  'deliverables.retryArtifacts': '重新读取交付物',
  'deliverables.versionMissing': '无法核对文件版本，仅可查看。',
  'rightbar.changes.failed': '无法读取文件变更，请检查工作区和 Git 仓库。',
  'rightbar.changes.retry': '重试',
  'rightbar.changes.clean': '工作区很干净，智能体产生的文件变更会在此处呈现以便逐行评审。',
  'rightbar.changes.deliverables': '交付物 ({count})',
  'deliverables.title': '工作区 Git 变更',
  'deliverables.ambiguous': '多个文件夹里有同名文件，请选择要审查的文件。',
  'deliverables.missing': '此文件已不在当前变更中。',
  'deliverables.pick': '选择文件',
  'deliverables.readOnly': '只读',
  'deliverables.view': '查看{title}',
  'deliverables.older': '查看更多历史交付物',
  'deliverables.latest': '最新交付物',
  'deliverables.history': '查看历史交付物',
  'deliverables.loadingHistory': '正在读取历史交付物…',
  'deliverables.loadingLatest': '正在读取交付物…',
  'deliverables.filesCount': '{count} 个文件',
  'deliverables.refresh': '刷新',
  'deliverables.loading': '加载中...',
  'deliverables.cleanFull': '工作区很干净。智能体产生的文件修改会显示在这里，供逐行审阅或单文件还原。',
  'deliverables.modifiedFiles': '已修改文件',
  'deliverables.revert': '还原',
  'deliverables.openFile': '打开文件 {path}',
  'deliverables.copyPath': '复制路径',
  'deliverables.noDiff': '（无文本差异）',
  'deliverables.sectionTitle': '会话交付物',
  'deliverables.empty': '本次会话的报告和文件会出现在这里。',
  'deliverables.reverted': '已将 “{path}” 还原到 HEAD。',
  'deliverables.noRevertNeeded': '“{path}” 无需还原。',
  'deliverables.revertFailed': '还原失败：{error}',
  'deliverables.copiedPath': '已复制路径 “{path}”。',
  'deliverables.diffViewMode': '差异视图模式',
  'deliverables.confirmRevertTitle': '确认还原文件变更？',
  'deliverables.confirmRevertDescription': '将丢弃 “{path}” 中未提交的修改并恢复到 HEAD，此操作无法撤销。',
  'deliverables.confirmRevertAction': '还原文件',
  'deliverables.deleteNew': '删除新文件',
  'deliverables.deleteNewTitle': '永久删除这个新文件？',
  'deliverables.deleteNewDescription': '“{path}” 没有已提交的版本。文件将从磁盘永久删除，无法撤销。',
  'deliverables.deleteNewAction': '永久删除新文件',
  'deliverables.deleted': '已从磁盘删除 “{path}”。',
  'deliverables.cancel': '取消',
};

export type DeliverablesMessageKey = keyof typeof en;

const DICTIONARIES: Readonly<Record<string, Readonly<Record<string, string>>>> = {
  en,
  'zh-CN': zhCN,
};

export function lookupDeliverablesMessage(
  locale: string,
  key: DeliverablesMessageKey,
  params?: Record<string, string | number>,
): string {
  const normalized = locale.trim().toLowerCase();
  const dict =
    normalized === 'zh' || normalized.startsWith('zh-') || normalized.startsWith('zh_')
      ? zhCN
      : (DICTIONARIES[locale] ?? en);
  const template = dict[key] ?? en[key] ?? key;
  if (!params) return template;
  return template.replace(/\{(\w+)\}/g, (match, token) =>
    Object.hasOwn(params, token) ? String(params[token]) : match,
  );
}
