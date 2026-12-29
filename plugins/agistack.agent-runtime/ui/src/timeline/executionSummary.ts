import type { UiSurface } from '@agistack/plugin-ui-sdk';
import type { TimelineToolItem } from './timelineExtractors';
import { scanTopLevelPartialStrings } from './partialJson';

type Translate = UiSurface['i18n']['t'];

export const executionEn = {
  'execution.program': 'Program execution',
  'execution.desktop': 'Computer control',
  'execution.desktopScope': 'Per-app consent',
  'execution.sessionScope': 'Session tools',
  'execution.running': 'Running',
  'execution.completed': 'Completed',
  'execution.failed': 'Execution failed',
  'execution.unconfirmed': 'Outcome unconfirmed',
  'execution.noReplay': 'Check the original action before continuing. It was not run again.',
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
};
export const executionZh: Record<keyof typeof executionEn,string> = {
  'execution.program': '程序执行',
  'execution.desktop': '电脑控制',
  'execution.desktopScope': '按应用授权',
  'execution.sessionScope': '会话工具',
  'execution.running': '执行中',
  'execution.completed': '已完成',
  'execution.failed': '执行失败',
  'execution.unconfirmed': '结果待核实',
  'execution.noReplay': '请先核对原操作的结果。系统没有再次执行。',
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

export function toolState(tool: TimelineToolItem, t:Translate) {
  if (tool.unknownOutcome) return t('execution.unconfirmed');
  if (tool.status === 'skipped') return t('timeline.tool.skipped');
  if (tool.isAborted || tool.status === 'stopped') return t('timeline.stoppedBadge');
  if (tool.status === 'awaiting_human') return t(tool.name === 'ask_user' ? 'timeline.awaitingAnswer' : 'timeline.awaitingApproval');
  if (tool.isError || tool.status === 'failed') return t('execution.failed');
  if (tool.status === 'preparing') return t('timeline.tool.preparing');
  return t(tool.status === 'running' ? 'execution.running' : 'execution.completed');
}

// Summarize receipts, never the program text, requested grants or output.
// Dispatches record completed operations, not a total or an in-flight action.
export function programSummary(tool:TimelineToolItem,t:Translate) {
  const parts:string[] = [];
  if (tool.name === 'run_code') parts.push(t('execution.sessionScope'));
  if (tool.name === 'cua_run_code') parts.push(t('execution.desktopScope'));
  let completed = 0;
  let failures = 0;
  let firstFailure = -1;
  for (const [index, sub] of tool.subCalls.entries()) {
    if (sub.unknownOutcome) continue;
    if (sub.status === 'failed') {
      if (!failures) firstFailure = index;
      failures++;
    } else if (sub.status === 'succeeded') completed++;
  }
  if ((!completed && !failures) || tool.status !== 'succeeded' || tool.isError || tool.unknownOutcome) {
    parts.push(toolState(tool,t));
  }
  if (completed) parts.push(t('execution.actions',{count:completed}));
  if (firstFailure >= 0) {
    parts.push(t('execution.issue',{step:firstFailure+1,name:tool.subCalls[firstFailure].name}));
    if (failures > 1) parts.push(t('execution.moreFailures',{count:failures}));
  } else if (completed && completed === tool.subCalls.length) {
    parts.push(tool.subCalls[tool.subCalls.length-1].name);
  }
  return parts.join(' · ');
}

export function summarizeProcess(tools:TimelineToolItem[], active:TimelineToolItem|undefined,t:Translate) {
  const problem = tools.find(item=>item.unknownOutcome) ??
    tools.find(item=>item.status === 'failed' || item.subCalls.some(step=>step.isError));
  const item = problem ?? active ?? (tools.length===1 && isProgram(tools[0]) ? tools[0] : undefined);
  if (!item) return tools.length ? t('timeline.stepsCount',{count:tools.length}) : '';
  if (isProgram(item)) return programTitle(item,t) + ' · ' + programSummary(item,t);
  if (problem) return item.name + ' · ' + toolState(item,t);
  const fields = scanTopLevelPartialStrings(item.rawArguments ?? '');
  const path = fields.file_path ?? fields.path;
  return path ? item.name + ' · ' + path.slice(0,100) : item.name;
}
