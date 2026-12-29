export const en = {
  'team.statusUnavailable': 'Could not check subagent status.',
  'team.checkAgain': 'Check again',
  'team.failureTitle': 'Subagent failure',
  'team.viewTeam': 'View team',
  'team.blockedTitle': 'Team tasks blocked',
  'team.viewBlocked': 'View blocked tasks',
  'team.blockedNoticeSingle': 'Check dependencies for {count} blocked task',
  'team.failedSingle': '{failures} subagent failed. Check the execution record in this session.',
  'team.blockedNoticeCount': 'Check dependencies for {count} blocked tasks',
  'team.failedCount': '{failures} subagents failed. Check the execution record in this session.',
  'team.empty': 'No team tasks yet.',
  'team.noSession': 'Open a chat to see its team tasks.',
  'team.denied': 'You do not have access to team tasks.',
  'team.assigned': 'Assigned to {name}',
  'team.prepare': 'Prepare assignment',
  'team.hideDraft': 'Hide draft',
  'team.draft': 'Assignment draft',
  'team.template': 'Please assign the following work to the team.\nGoal: \nWhat each person should do: \nExpected result: ',
  'team.instructions': 'Review this draft, then paste it into the current chat to send it.',
  'team.copy': 'Copy draft',
  'team.copied': 'Copied. Paste the draft into the current chat.',
  'team.selected': 'Copy the selected text and paste it into the current chat.',
  'team.tasksCount': '{count} tasks',
  'team.activeCount': '{count} active',
  'team.blockedCount': '{count} blocked',
  'team.completedCount': '{count} completed',
  'team.filterAria': 'Filter team tasks',
  'team.filter.all': 'All',
  'team.filter.scoped': 'Write Scopes',
  'team.filter.blocked': 'Blocked',
  'team.col.pending': 'Pending',
  'team.col.in_progress': 'In Progress',
  'team.col.blocked': 'Blocked',
  'team.col.completed': 'Completed',
  'team.none': 'None',
  'team.done': 'done',
  'team.blockedBy': 'Waiting for {deps}',
  'team.scopes': 'Can edit {scopes}',
  'team.inspect': 'Inspect details',
  'team.detailTitle': 'Subagent Task Detail',
  'team.closeDetail': 'Close',
  'team.lineage': 'Dependency Lineage',
  'team.upstream': 'Upstream blockers',
  'team.downstream': 'Downstream dependents',
  'team.noDependencies': 'None',
  'team.owner': 'Assigned subagent',
  'team.unassigned': 'Unassigned',
  'team.status': 'Status',
  'team.revision': 'Revision',
  'team.cancelTask': 'Cancel subagent',
  'team.retryTask': 'Retry task',
  'team.actionNotice': 'Action "{action}" requested for task #{id}.',
} as const;

export type TeamI18nKey = keyof typeof en;

export const zhCN: Record<TeamI18nKey, string> = {
  'team.statusUnavailable': '暂时无法检查子代理状态。',
  'team.checkAgain': '重新检查',
  'team.failureTitle': '子代理执行失败',
  'team.viewTeam': '查看团队',
  'team.blockedTitle': '团队任务受阻',
  'team.viewBlocked': '查看受阻任务',
  'team.blockedNoticeSingle': '{count} 项任务需要检查依赖关系',
  'team.failedSingle': '{failures} 个子代理执行失败，请在当前会话中检查执行记录。',
  'team.blockedNoticeCount': '{count} 项任务需要检查依赖关系',
  'team.failedCount': '{failures} 个子代理执行失败，请在当前会话中检查执行记录。',
  'team.empty': '暂无团队任务。',
  'team.noSession': '打开会话后即可查看该会话的团队任务。',
  'team.denied': '你没有查看团队任务的权限。',
  'team.assigned': '由 {name} 负责',
  'team.prepare': '准备分派',
  'team.hideDraft': '收起草稿',
  'team.draft': '分派草稿',
  'team.template': '请将以下工作分派给团队。\n目标　\n分工　\n预期结果　',
  'team.instructions': '检查草稿后，粘贴到当前会话发送。',
  'team.copy': '复制草稿',
  'team.copied': '已复制，请粘贴到当前会话。',
  'team.selected': '请复制选中的内容，粘贴到当前会话。',
  'team.tasksCount': '{count} 个任务',
  'team.activeCount': '{count} 进行中',
  'team.blockedCount': '{count} 已阻塞',
  'team.completedCount': '{count} 已完成',
  'team.filterAria': '筛选团队任务',
  'team.filter.all': '全部',
  'team.filter.scoped': '写入范围',
  'team.filter.blocked': '已阻塞',
  'team.col.pending': '待处理',
  'team.col.in_progress': '进行中',
  'team.col.blocked': '已阻塞',
  'team.col.completed': '已完成',
  'team.none': '无',
  'team.done': '已完成',
  'team.blockedBy': '正在等待 {deps}',
  'team.scopes': '可修改 {scopes}',
  'team.inspect': '查看详情',
  'team.detailTitle': '子智能体任务详情',
  'team.closeDetail': '关闭',
  'team.lineage': '关联任务',
  'team.upstream': '前置任务',
  'team.downstream': '后续任务',
  'team.noDependencies': '无',
  'team.owner': '所属子智能体',
  'team.unassigned': '未分配',
  'team.status': '状态',
  'team.revision': '修订版本',
  'team.cancelTask': '取消子智能体',
  'team.retryTask': '重试任务',
  'team.actionNotice': '已为任务 #{id} 提交「{action}」请求。',
};

const DICTIONARIES: Readonly<Record<string, Readonly<Record<TeamI18nKey, string>>>> = {
  en,
  'zh-CN': zhCN,
};

export function translateTeam(
  key: TeamI18nKey,
  locale: string,
  hostT?: (k: string, params?: Record<string, string | number>) => string,
  params?: Record<string, string | number>,
): string {
  const fromHost = hostT?.(key, params);
  if (fromHost && fromHost !== key) return fromHost;
  const normalized = locale.trim().toLowerCase();
  const dict =
    normalized === 'zh' || normalized.startsWith('zh-') || normalized.startsWith('zh_')
      ? zhCN
      : (DICTIONARIES[locale] ?? en);
  let value = dict[key] ?? en[key] ?? key;
  if (params) {
    for (const [k, v] of Object.entries(params)) {
      value = value.replace(new RegExp(`\\{${k}\\}`, 'g'), String(v));
    }
  }
  return value;
}
