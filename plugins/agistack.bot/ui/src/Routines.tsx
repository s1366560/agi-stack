import { useState, type ReactNode } from 'react';
import { CalendarClock, CalendarPlus, ChevronRight, ListChecks, Pause, PenLine, Play, RotateCw, Trash2 } from 'lucide-react';

import { FailureNotice } from './FailureNotice';
import { isActive, type BotClient } from './client';
import { draftRoutine, nextLabel, RoutineEditor, scheduleKindKeys } from './RoutineEditor';
import { useRoutines } from './useRoutines';
import { useBotI18n } from './i18n';
import { Modal, StateLabel } from './shared';
import { useBotPage } from './useBotPage';

import type { BotRoutine } from '@agistack/bot-contracts/generated/BotRoutine';
import type { BotRoutineAction } from '@agistack/bot-contracts/generated/BotRoutineAction';
import type { BotRun } from '@agistack/bot-contracts/generated/BotRun';
import type { BotSnapshot } from '@agistack/bot-contracts/generated/BotSnapshot';
import type { BotTask } from '@agistack/bot-contracts/generated/BotTask';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import './Routines.css';

interface Props {
  sdk: PluginUiSdk;
  conversation: string;
  tasks: BotTask[];
  inspect: (task: BotTask) => void;
  data: BotSnapshot;
  refresh: () => void;
  controlledOpen?: boolean;
  startCreating?: boolean;
  initialObjective?: string;
  onControlledClose?: () => void;
  hideTrigger?: boolean;
}

function RunHistory({ item, sdk, history, inspect, client }: {
  item: BotRoutine; sdk: PluginUiSdk; history: BotTask[]; inspect?: Props['inspect']; client?: BotClient;
}) {
  const { bt, locale } = useBotI18n();
  const [opened, setOpened] = useState(false);
  const [selected, setSelected] = useState('');
  const page = useBotPage<BotRun>(sdk, opened ? '/runs?routine_id=' + encodeURIComponent(item.id) : '', 0,
    client?.runs ? (before, signal) => client.runs(item.id, before, signal) : undefined);
  const runs = new Map<string, BotTask>();
  for (const { task } of page.entries) {
    if (task.routine_id === item.id && task.conversation_id === item.conversation_id && !runs.has(task.task_id)) {
      runs.set(task.task_id, task);
    }
  }
  const live = new Set(history.map(task => task.task_id));
  for (const task of history) runs.set(task.task_id, task);
  const sorted = [...runs.values()].sort((a, b) => b.created_at - a.created_at);
  return <details onToggle={event => { if (event.currentTarget.open) setOpened(true); }}>
    <summary>{bt('bot.routines.runHistory')}</summary>
    {sorted.map(task => {
      const active = inspect && live.has(task.task_id);
      const expanded = !active && selected === task.task_id;
      return <div key={task.task_id}>
        <button className="bot-entry bot-row" aria-expanded={active ? undefined : expanded}
          onClick={() => active && inspect ? inspect(task) : setSelected(expanded ? '' : task.task_id)}>
          <time>{new Date(task.created_at).toLocaleString(locale)}</time>
          <StateLabel state={task.state} /><ChevronRight size={14} />
        </button>
        {expanded && <div className="bot-stack bot-run-detail">
          <strong className="bot-text">{task.objective}</strong>
          {task.state === 'failed' ? <FailureNotice compact failure={task.failure} source={task.source_failure} />
            : task.result && <p className="bot-text">{task.result}</p>}
          <small>{!live.has(task.task_id) && bt('bot.routines.archivedRun') + ' · '}{task.tokens} tokens</small>
        </div>}
      </div>;
    })}
    {page.busy && <p>{bt('bot.routines.loadingRuns')}</p>}
    {page.error && <p role="alert">{page.error}</p>}
    {page.more && <button className="btn sm ghost" onClick={page.next} disabled={page.busy}>
      {page.error ? bt('bot.common.retry') : bt('bot.routines.olderRuns')}</button>}
    {!sorted.length && !page.busy && !page.error && <p>{bt('bot.routines.noRunsYet')}</p>}
  </details>;
}

export function RoutineCard({ item, history, edit, act, inspect, busy, sdk, client, name, active, children }: {
  name?: string; active: boolean; children?: ReactNode;
  item: BotRoutine; history: BotTask[]; edit: () => void; act: (action: BotRoutineAction) => void;
  inspect?: Props['inspect']; client?: BotClient; busy: boolean; sdk: PluginUiSdk;
}) {
  const { bt, locale } = useBotI18n();
  const [confirm, setConfirm] = useState<number>();
  const running = history.some(isActive);
  const next = item.next_run_at;
  const done = item.exhausted;
  return <section className="bot-routine-card bot-stack">
    <div className="bot-row">
      {item.report ? <ListChecks size={16} /> : <CalendarClock size={16} />}
      <strong className="bot-cut">{item.name}</strong>
      <span className="pill">{bt(scheduleKindKeys[item.schedule.kind])}</span>
    </div>
    {name && <p>{bt('bot.console.routineConversation', { name })}</p>}
    {!active && <p>{bt('bot.routines.targetUnavailable')}</p>}
    <p>{item.enabled && next
      ? bt('bot.routines.nextRun', { when: nextLabel(item, locale) })
      : done ? bt('bot.routines.ended') : bt('bot.routines.paused')}</p>
    {item.last_error && <div className="bot-banner" role="status">{bt('bot.routines.lastRunIncomplete')}</div>}
    <div className="bot-row bot-wrap">
      <button className="btn sm" disabled={busy || running || !active} onClick={() => act('run')}>
        <Play size={13} />{running ? bt('bot.routines.inProgress') : bt('bot.routines.runNow')}
      </button>
      {!done && <button className="btn ghost sm" disabled={busy || (!active && !item.enabled)} onClick={() => act(item.enabled ? 'pause' : 'resume')}>
        {item.enabled ? <Pause size={13} /> : <RotateCw size={13} />}{item.enabled ? bt('bot.routines.pause') : bt('bot.routines.resume')}
      </button>}
      <button className="btn ghost sm" disabled={busy || !active} onClick={edit}><PenLine size={13} />{bt('bot.common.edit')}</button>
      <button className="btn ghost sm" disabled={busy} onClick={() => setConfirm(confirm === item.version ? undefined : item.version)}><Trash2 size={13} />{bt('bot.common.remove')}</button>
      {children}
    </div>
    {confirm === item.version && <div className="bot-row bot-wrap">
      <p>{bt('bot.routines.removeConfirm')}</p>
      <button className="btn sm ghost" onClick={() => setConfirm(undefined)}>{bt('bot.common.cancel')}</button>
      <button className="btn sm" disabled={busy} onClick={() => act('remove')}>{bt('bot.common.confirmRemoval')}</button>
    </div>}
    <RunHistory client={client} item={item} history={history} sdk={sdk} inspect={inspect} />
  </section>;
}

export function Routines(props: Props) {
  return <ConversationRoutines key={props.conversation} {...props} />;
}

function ConversationRoutines({
  sdk, conversation, data, tasks, inspect, refresh,
  controlledOpen, onControlledClose, hideTrigger = false, startCreating = false, initialObjective = '',
}: Props) {
  const { bt, locale } = useBotI18n();
  const [innerOpen, setInnerOpen] = useState(false);
  const open = controlledOpen ?? innerOpen;
  const { items, targets, editing, edit, post, error, busy, reload, conflict } =
    useRoutines({ sdk, data, conversation, open, hideTrigger, refresh,
      initialDraft: startCreating ? () => ({ ...draftRoutine(conversation, false), objective: initialObjective }) : undefined,
    });
  const active = targets.some(target => target.key === conversation);
  const enabled = items.filter(r => r.enabled);
  const next = enabled[0]?.next_run_at;
  const title = bt('bot.routines.title');
  function close() {
    if (busy) return;
    if (controlledOpen === undefined) setInnerOpen(false);
    onControlledClose?.();
    edit(null);
  }
  return <>
    {!hideTrigger && <button className="bot-entry bot-routine-preview" onClick={() => setInnerOpen(true)}>
      <span className="bot-row"><CalendarClock size={15} /><strong>{title}</strong>
        {enabled.length > 0 && <span className="count-badge">{enabled.length}</span>}<ChevronRight size={14} />
      </span>
      <span className="bot-cut">{next ? enabled[0].name + ' · ' + nextLabel(enabled[0], locale)
        : items.length ? bt('bot.routines.schedulesAndHistory') + ' · ' + items.length : bt('bot.routines.scheduleTaskOrReport')}</span>
    </button>}
    {open && <Modal title={title} close={close}>
      {error && <div className="bot-banner" role="alert">{error}
        {!editing && <button className="btn sm" onClick={reload}>{bt('bot.common.retry')}</button>}</div>}
      {editing ? <RoutineEditor initial={editing} conflict={conflict} targets={targets} busy={busy} back={() => edit(null)}
        save={item => void post(item)} /> : <div className="bot-stack bot-form">
        <div className="bot-row bot-wrap">
          <button className="btn primary sm" disabled={busy || !active} onClick={() => edit(draftRoutine(conversation, false))}>
            <CalendarPlus size={15} />{bt('bot.routines.newRoutine')}</button>
          <button className="btn sm" disabled={busy || !active} onClick={() => edit(draftRoutine(conversation, true))}>
            <ListChecks size={15} />{bt('bot.routines.newReport')}</button>
        </div>
        {!items.length && <div className="bot-empty"><CalendarClock size={25} />
          {bt('bot.routines.emptyHint')}</div>}
        {items.map(item => <RoutineCard key={item.id} item={item} busy={busy} active={active} edit={() => edit(item)}
          sdk={sdk} history={tasks.filter(t => t.routine_id === item.id && t.conversation_id === conversation)}
          act={action => void post({ id: item.id, version: item.version, action })}
          inspect={task => { close(); inspect(task); }} />)}
      </div>}
    </Modal>}
  </>;
}
