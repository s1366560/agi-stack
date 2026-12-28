import { useLayoutEffect, useRef } from 'react';
import { ArrowRight } from 'lucide-react';

import type { PluginTaskDto } from '@/generated/PluginTaskDto';
import { inProgress } from '@/host/notifications/pluginTasks';
import { useI18n } from '@/i18n/localeRuntime';
import type { PluginSubTab } from './PluginPanelHeader';

export type RenderTask = (id: string) => React.ReactNode;

// Store only navigation state. Leaving a list must still dispose any permission
// reviews, outstanding previews and sensitive fields owned by that tab.
export function usePluginListNavigation(tab: PluginSubTab, ready: boolean, select: (tab: PluginSubTab) => void) {
  const root = useRef<HTMLDivElement>(null);
  const lastItem = useRef<string | undefined>(undefined);
  const task = useRef<string | undefined>(undefined);
  const lastTab = useRef<PluginSubTab | undefined>(undefined);
  const returning = useRef<{ tab: PluginSubTab; top: number; item?: string } | undefined>(undefined);
  const remember = (event: React.SyntheticEvent) => {
    const item = (event.target as Element).closest<HTMLElement>('[data-plugin-item]');
    if (item) lastItem.current = item.dataset.pluginItem;
  };
  const choose = (next: PluginSubTab, taskId?: string) => {
    if (next === tab) return;
    task.current = taskId;
    const scroller = root.current?.closest('.workspace-body');
    if (next === 'tasks' && (tab === 'installed' || tab === 'market')) {
      returning.current = { tab, top: scroller?.scrollTop ?? 0, item: lastItem.current };
    }
    lastItem.current = undefined;
    select(next);
  };
  useLayoutEffect(() => {
    const list = root.current;
    const scroller = list?.closest('.workspace-body');
    const entered = tab !== lastTab.current;
    lastTab.current = tab;
    if (tab === 'tasks') {
      if (!entered) return;
      if (scroller) scroller.scrollTop = 0;
      const target = task.current && Array.from(list?.querySelectorAll<HTMLElement>('[data-plugin-task]') ?? [])
        .find(row => row.dataset.pluginTask === task.current);
      task.current = undefined;
      if (target) {
        target.focus({preventScroll:true});
        target.scrollIntoView?.({block:'nearest', behavior:'instant'});
        return;
      }
      if (returning.current) list?.querySelector<HTMLElement>('[role="tab"][aria-selected="true"]')?.focus({preventScroll:true});
      return;
    }
    const position = returning.current;
    if (!position || !list || !ready) return;
    returning.current = undefined;
    if (position.tab !== tab) return;
    const row = Array.from(list.querySelectorAll<HTMLElement>('[data-plugin-item]'))
      .find(item => item.dataset.pluginItem === position.item);
    const control = row?.querySelector<HTMLElement>('[data-list-control]:not(:disabled)')
      ?? list.querySelector<HTMLElement>('input[type="search"]');
    if (scroller) scroller.scrollTop = position.top;
    control?.focus({preventScroll:true});
    control?.scrollIntoView?.({block:'nearest', behavior:'instant'});
    lastItem.current = position.item;
  }, [tab, ready]);
  return { root, choose, remember };
}

export function taskRenderer(tasks: PluginTaskDto[], latest: PluginTaskDto[] | undefined, open: (id:string) => void): RenderTask {
  const submitted = new Set(latest?.map(task => task.id));
  const byPlugin = new Map<string, PluginTaskDto>();
  for (const task of tasks) {
    if ((inProgress(task) || submitted.has(task.id)) && !byPlugin.has(task.plugin_id)) {
      byPlugin.set(task.plugin_id, task);
    }
  }
  return id => {
    const task = byPlugin.get(id);
    return task && <RowTask task={task} open={open} />;
  };
}

function RowTask({task,open}: {task:PluginTaskDto; open:(id:string)=>void}) {
  const { t } = useI18n();
  const status = t(`plugin.ops.task.${task.status}`);
  const progress = t('plugin.ops.progress', { status, progress:task.progress });
  return <button type="button" className="btn ghost sm" onClick={() => open(task.id)}
    data-testid={'plugin-row-task-'+task.id}
    aria-label={`${t('plugin.task.view')} · ${task.plugin_id} · ${progress}`}>
    {progress} <ArrowRight size={12} aria-hidden />
  </button>;
}

export function TaskReceipt({ count, open }: { count: number; open: () => void }) {
  const { t } = useI18n();
  return (
    <div className="plugin-summary" role="status" data-testid="plugin-task-receipt">
      {t('plugin.task.received', { count })}
      <button type="button" className="btn ghost sm" onClick={open}>{t('plugin.task.view')}</button>
    </div>
  );
}
