import type { UiSurface } from '@agistack/plugin-ui-sdk';
import type { TimelineToolItem } from './timelineExtractors';
import { scanTopLevelPartialStrings } from './partialJson';

type Translate = UiSurface['i18n']['t'];

export const executionEn = {
  'progress.returns': 'Tool results ({count})',
  'progress.unknown': 'Operations to verify ({count})',
  'progress.failed': 'Failed or skipped operations ({count})',
  'progress.children': 'Subagent reports ({count})',
  'progress.incomplete': 'Unfinished ({count})',
  'progress.policy': 'Model policy unavailable ({count})',
  'progress.pending': 'Remaining tasks ({count})',
  'progress.resume': 'On resume, the agent checks earlier changes before continuing the remaining work.',
  'execution.program': 'Program execution',
  'execution.desktop': 'Computer control',
  'execution.desktopScope': 'Per-app consent',
  'execution.sessionScope': 'Session tools',
  'execution.running': 'Running',
  'execution.completed': 'Completed',
  'execution.partial': 'Partial failure',
  'execution.skipped': '{count} skipped',
  'execution.failed': 'Execution failed',
  'execution.actions': '{count} completed',
  'execution.issue': 'Step {step} failed · {name}',
  'execution.moreFailures': '{count} failed',
  'execution.output': 'Execution output',
  'execution.steps': 'Recorded steps',
  'execution.read': 'File read',
  'execution.write': 'File write',
  'execution.edit': 'File edit',
  'execution.grep': 'Text search',
  'execution.bash': 'Shell command',
  'execution.returned': 'Tool returned',
  'execution.timeout': 'Process timed out',
  'execution.policyDenied': 'Blocked by policy',
  'execution.runnerFailed': 'Sandbox failed to start',
};
export const executionZh: Record<keyof typeof executionEn,string> = {
  'progress.returns': '工具已返回 {count} 次',
  'progress.unknown': '{count} 项操作结果待核实',
  'progress.failed': '{count} 项操作失败或跳过',
  'progress.children': '{count} 条子任务回执',
  'progress.incomplete': '{count} 项未完成',
  'progress.policy': '{count} 项受模型策略限制',
  'progress.pending': '待办 {count} 项',
  'progress.resume': '继续时，Agent 会先核实已有改动，再处理剩余工作。',
  'execution.program': '程序执行',
  'execution.desktop': '电脑控制',
  'execution.desktopScope': '按应用授权',
  'execution.sessionScope': '会话工具',
  'execution.running': '执行中',
  'execution.completed': '已完成',
  'execution.partial': '部分失败',
  'execution.skipped': '跳过 {count} 步',
  'execution.failed': '执行失败',
  'execution.actions': '已完成 {count} 步',
  'execution.issue': '第 {step} 步失败 · {name}',
  'execution.moreFailures': '共 {count} 步失败',
  'execution.output': '执行输出',
  'execution.steps': '已记录的步骤',
  'execution.read': '读取文件',
  'execution.write': '写入文件',
  'execution.edit': '编辑文件',
  'execution.grep': '搜索文本',
  'execution.bash': '终端命令',
  'execution.returned': '工具已返回',
  'execution.timeout': '进程超时',
  'execution.policyDenied': '策略拒绝',
  'execution.runnerFailed': '沙箱启动失败',
};

export function isProgram(tool:TimelineToolItem) {
  return tool.name === 'run_code' || tool.name === 'cua_run_code' || tool.subCalls.length > 0;
}

export function programTitle(tool: TimelineToolItem, t:Translate) {
  if (tool.name === 'cua_run_code') return t('execution.desktop');
  if (tool.name === 'run_code') return t('execution.program');
  return tool.name;
}

export function stepLabel(name: string, t:Translate) {
  switch (name) {
    case 'read': case 'write': case 'edit': case 'grep': case 'bash':
      return t('execution.'+name) + ' · ' + name;
    default: return name;
  }
}

function skipped(tool: TimelineToolItem) {
  return tool.status === 'skipped' || tool.resultCode === 'TOOL_BATCH_SKIPPED';
}

// Older desktop scripts return their own sanitized receipts rather than
// dispatch events. Do not count both sources or inspect script output.
function desktopSteps(tool: TimelineToolItem) {
  if (tool.name !== 'cua_run_code' || tool.status !== 'succeeded' || tool.subCalls.length || !tool.outputPreview) return;
  try {
    const reply: unknown = JSON.parse(tool.outputPreview);
    if (!reply || typeof reply !== 'object') return;
    if ('execution' in reply && reply.execution && typeof reply.execution === 'object') {
      const counts = reply.execution;
      if ('succeeded' in counts && 'failed' in counts && 'total' in counts) {
        const {succeeded, failed, total} = counts;
        if (typeof succeeded === 'number' && typeof failed === 'number' &&
            [succeeded, failed, total].every(Number.isSafeInteger) &&
            succeeded >= 0 && failed >= 0 && total === succeeded + failed && total > 0) {
          return {failed, completed:succeeded};
        }
      }
    }
    if (!('tool_records' in reply)) return;
    const records = reply.tool_records;
    if (!Array.isArray(records) || !records.length ||
        !records.every(row => typeof row?.is_error === 'boolean')) return;
    const failed = records.filter(row => row.is_error).length;
    return { failed, completed: records.length - failed };
  } catch { return; }
}

export function toolState(tool: TimelineToolItem, t:Translate) {
  if (skipped(tool)) return t('timeline.tool.skipped');
  if (tool.isAborted || tool.status === 'stopped') return t('timeline.stoppedBadge');
  if (tool.status === 'awaiting_human') return t(tool.name === 'ask_user' ? 'timeline.awaitingAnswer' : 'timeline.awaitingApproval');
  if (tool.isError || tool.status === 'failed') return t('execution.failed');
  if (desktopSteps(tool)?.failed) return t('execution.partial');
  if (tool.status === 'preparing') return t('timeline.tool.preparing');
  return t(tool.status === 'running' ? 'execution.running' : 'execution.completed');
}

// Summarize receipts, never the program text, requested grants or output.
// Dispatches record completed operations, not a total or an in-flight action.
export function programSummary(tool:TimelineToolItem,t:Translate) {
  const parts:string[] = [];
  if (tool.name === 'run_code') parts.push(t('execution.sessionScope'));
  if (tool.name === 'cua_run_code') parts.push(t('execution.desktopScope'));
  const desktop = desktopSteps(tool);
  if (desktop) {
    if (desktop.failed) parts.push(t('execution.partial'));
    parts.push(t('execution.actions',{count:desktop.completed}));
    if (desktop.failed) parts.push(t('execution.moreFailures',{count:desktop.failed}));
    return parts.join(' · ');
  }
  let omitted = 0;
  let completed = 0;
  let failures = 0;
  let firstFailure = -1;
  for (const [index, sub] of tool.subCalls.entries()) {
    if (skipped(sub)) omitted++;
    else if (sub.status === 'failed') {
      if (!failures) firstFailure = index;
      failures++;
    } else if (sub.status === 'succeeded') completed++;
  }
  if ((!completed && !failures && !omitted) || tool.status !== 'succeeded' || tool.isError) {
    parts.push(toolState(tool,t));
  }
  if (completed) parts.push(t('execution.actions',{count:completed}));
  if (firstFailure >= 0) {
    parts.push(t('execution.issue',{step:firstFailure+1,name:tool.subCalls[firstFailure].name}));
    if (failures > 1) parts.push(t('execution.moreFailures',{count:failures}));
  } else if (completed && completed === tool.subCalls.length) {
    parts.push(tool.subCalls[tool.subCalls.length-1].name);
  }
  if (omitted) parts.push(t('execution.skipped',{count:omitted}));
  return parts.join(' · ');
}

export function summarizeProcess(tools:TimelineToolItem[], active:TimelineToolItem|undefined,t:Translate) {
  const omitted = tools.filter(skipped).length;
  const omission = omitted ? t('execution.skipped',{count:omitted}) : '';
  const suffix = omitted ? ' · ' + omission : '';
  const problem = tools.find(item=> !skipped(item) && (item.status === 'failed' ||
    item.subCalls.some(step=>!skipped(step) && step.isError) || desktopSteps(item)?.failed));
  const item = problem ?? active ?? (tools.length===1 && isProgram(tools[0]) ? tools[0] : undefined);
  if (!item && omitted) {
    return omitted === tools.length ? omission : t('timeline.stepsCount',{count:tools.length-omitted}) + suffix;
  }
  if (!item) return tools.length ? t('timeline.stepsCount',{count:tools.length}) : '';
  if (skipped(item)) return omission;
  if (isProgram(item)) return programTitle(item,t) + ' · ' + programSummary(item,t) + suffix;
  if (problem) return item.name + ' · ' + toolState(item,t) + suffix;
  const fields = scanTopLevelPartialStrings(item.rawArguments ?? '');
  const path = fields.file_path ?? fields.path;
  return path ? item.name + ' · ' + path.slice(0,100) : item.name;
}


// A successful outer tool return says nothing about process termination.
// Read only the structured bash envelope, never stderr or command text.
export function processFacts(tool:TimelineToolItem) {
  const view = tool.card?.view;
  const denied = tool.isError &&
    (tool.resultCode === 'FS_PERMISSION_DENIED' || tool.resultCode === 'PLUGIN_POLICY_DENIED');
  const exitCode = view?.card === 'terminal' ? view.exit_code : null;
  if (tool.name === 'bash' && tool.status === 'succeeded' && tool.outputPreview) {
    try {
      const receipt:unknown = JSON.parse(tool.outputPreview);
      if (receipt && typeof receipt === 'object' &&
          'exit_code' in receipt && typeof receipt.exit_code === 'number' &&
          Number.isSafeInteger(receipt.exit_code) &&
          'timed_out' in receipt && typeof receipt.timed_out === 'boolean') {
        const denial = 'denial' in receipt ? receipt.denial : null;
        const kind = denial && typeof denial === 'object' && 'kind' in denial ? denial.kind : null;
        return {
          exitCode:exitCode ?? receipt.exit_code,
          timedOut:receipt.timed_out,
          denied:kind === 'policy_denied',
          runnerFailed:kind === 'runner_failed',
        };
      }
    } catch { /* A truncated or text-only result has no process receipt. */ }
  }
  return { exitCode, denied, timedOut:false, runnerFailed:false };
}
