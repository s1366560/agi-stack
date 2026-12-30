import { useLayoutEffect, useRef } from 'react';
import { useI18n, type PluginUiSdk, type RightbarTabProps } from '@agistack/plugin-ui-sdk';

const en = {
  load: 'Could not load the workspace.',
  check: 'Workspace changes are unconfirmed. Check the current folders before making more changes.',
  review: 'Check workspace',
  checked: 'I checked the workspace',
  retry: 'Refresh',
  close: 'Close',
  folder: 'Could not open the folder. Check access and try again.',
  files: 'Could not load the file list.',
  preview: 'Could not open the file. Check access and try again.',
  open: 'Could not open the file in the selected app.',
  copy: 'Could not copy the file path.',
  remove: 'Folder removal is unconfirmed. Refresh the workspace before trying again.',
  removeImpact: 'Removing folders may stop terminals started in them.',
  unmount: 'Remove folder',
  directory: 'Folder creation is unconfirmed. Check the parent folder before trying again.',
  recent: 'Could not confirm the change to recent folders.',
  git: 'Could not load branches and worktrees.',
  readOnly: 'Read only',
  chooseWorkspace: 'Choose another workspace',
  useBranch: 'Use existing branch',
  branchTaken: 'This local branch tracks a different target. Rename the new branch or explicitly choose the local one.',
  copyUnavailable: 'A folder is no longer available in this workspace.',
  tree: 'Worktree creation is unconfirmed. Refresh the list before trying again.',
  sessions: 'Could not search sessions.',
  terminal: 'Could not load terminals.',
  start: 'Terminal creation is unconfirmed. Refresh the list before starting another.',
  end: 'Terminal termination is unconfirmed. Refresh the list before trying again.',
  actions: 'Terminal actions',
  removeTerminal: 'Remove terminal',
  startDirectory: 'Started in',
  liveTerminal: 'The shell is running. Ending it can interrupt commands and removes its output.',
  exitedTerminal: 'The shell has exited. Removing it clears its output.',
  changedTerminal: 'This terminal has changed. Refresh the list to check its status.',
  offline: 'Terminal disconnected.',
  focus: 'Open panel',
  remote: 'Connection unconfirmed. Check the MCP server list.',
  connected: 'Workspace connected.',
  rescan: 'Rescan unconfirmed. Check the rules and skills list.',
  execdAdvancedTitle: 'Mount remote execd workspace (advanced)',
  execdSubtitle: 'Manage connected workspaces in MCP Servers.',
  execdMountName: 'Mount name',
  execdMountPlaceholder: 'Mount name (e.g. devbox)',
  execdTransportMode: 'Execd transport mode',
  execdTargetLabel: 'Execd target',
  execdTargetDocker: 'Container ID or name',
  execdTargetSsh: 'user@host',
  execdWorkspaceRoot: 'Execd workspace root',
  execdWorkspacePlaceholder: 'Workspace path (e.g. /workspace)',
  execdMountAction: 'Mount',
  execdModeLocal: 'Local',
};

const zh: typeof en = {
  load: '未能加载工作区。',
  check: '工作区更改结果尚未确认，请先核对当前文件夹。',
  review: '核对工作区',
  checked: '我已核对工作区',
  retry: '刷新',
  close: '关闭',
  folder: '无法打开文件夹，请检查访问权限后重试。',
  files: '无法加载文件列表。',
  preview: '无法打开文件，请检查访问权限后重试。',
  open: '无法在所选应用中打开文件。',
  copy: '未能复制文件路径。',
  remove: '尚未确认文件夹是否已移除，请先刷新工作区。',
  removeImpact: '移除文件夹可能会结束从这些目录启动的终端。',
  unmount: '移除文件夹',
  directory: '尚未确认文件夹是否已创建，请先检查上级目录。',
  recent: '未能确认最近使用的文件夹是否已更新。',
  git: '无法加载分支和工作树。',
  readOnly: '只读',
  chooseWorkspace: '选择其他工作区',
  useBranch: '使用已有分支',
  branchTaken: '同名本地分支与所选远端不匹配。请改名或明确选用本地分支。',
  copyUnavailable: '此工作区中已有目录不可用。',
  tree: '尚未确认工作树是否已创建，请先刷新列表。',
  sessions: '未能搜索会话。',
  terminal: '无法加载终端列表。',
  start: '尚未确认终端是否已创建，请先刷新列表。',
  end: '尚未确认终端是否已结束，请先刷新列表。',
  actions: '终端操作',
  removeTerminal: '移除终端',
  startDirectory: '启动目录',
  liveTerminal: '终端进程仍在运行。结束进程可能中断命令，并会清除终端输出。',
  exitedTerminal: '终端进程已退出。移除后将清除终端输出。',
  changedTerminal: '终端已发生变化，请刷新列表核对状态。',
  offline: '终端连接已断开。',
  focus: '打开面板',
  remote: '尚未确认连接，请检查 MCP 服务器列表。',
  connected: '工作区已连接。',
  rescan: '尚未确认工作区是否已重新扫描，请检查规则和技能列表。',
  execdAdvancedTitle: '挂载远程 execd 工作区（高级）',
  execdSubtitle: '已连接的工作区可在 MCP 服务器中管理。',
  execdMountName: '挂载名称',
  execdMountPlaceholder: '挂载名称（例如 devbox）',
  execdTransportMode: '传输方式',
  execdTargetLabel: '连接目标',
  execdTargetDocker: '容器 ID 或名称',
  execdTargetSsh: 'user@host',
  execdWorkspaceRoot: '工作区路径',
  execdWorkspacePlaceholder: '工作区路径（例如 /workspace）',
  execdMountAction: '挂载',
  execdModeLocal: '本地',
};

export const useFeedbackCopy = () => useI18n().locale.startsWith('zh') ? zh : en;

/** Keep a live issue until a confirmed recovery. Retiring its owner is not a recovery. */
export function useWorkspaceNotice(
  sdk: PluginUiSdk | undefined, id: string, title: string | undefined, inline: boolean,
  label: string, open?: () => void | Promise<void>, sessionId?: string | null, viewId?: string,
) {
  const callback = useRef(open);
  const raised = useRef(false);
  useLayoutEffect(() => { callback.current = open; }, [open]);
  useLayoutEffect(() => () => {
    if (raised.current) sdk?.ui.withdrawNotice?.(id,'removed');
    raised.current = false;
  }, [sdk, id, sessionId]);
  const actionable = !!open;
  useLayoutEffect(() => {
    if (!sdk?.ui.publishNotice) return;
    if (!title) {
      if (raised.current) sdk.ui.withdrawNotice?.(id,'resolved');
      raised.current = false;
      return;
    }
    let current = true;
    raised.current = true;
    sdk.ui.publishNotice({
      id, title, inline, sessionId:sessionId ?? undefined, viewId, suppressWhenVisible:!!viewId,
      action: actionable ? { id: 'open_record', label, run: () => { if (current) return callback.current?.(); }} : undefined,
    });
    return () => { current = false; };
  }, [sdk,id,title,inline,sessionId,viewId,actionable,label]);
}

export function useTabIssue(
  sdk:PluginUiSdk | undefined, tab:RightbarTabProps | undefined, sessionId:string|null|undefined,
  area:'terminal'|'files', title?:string, local = true, reveal?: () => void,
) {
  const copy = useFeedbackCopy();
  useWorkspaceNotice(sdk, JSON.stringify([area,sessionId,tab?.id]), title,
    local && tab?.visible !== false, copy.focus, tab?.focus && (() => {
      tab.focus?.();
      reveal?.();
    }), sessionId);
}
