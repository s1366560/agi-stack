import { useId, useState } from 'react';
import { ArrowLeft } from 'lucide-react';
import { useBotI18n, type BotMessageKey } from './i18n';
import type { routineTargets, useRoutines } from './useRoutines';
import type { BotRoutine } from '@agistack/bot-contracts/generated/BotRoutine';
import type { BotSchedule } from '@agistack/bot-contracts/generated/BotSchedule';

export const scheduleKindKeys: Record<BotSchedule['kind'], BotMessageKey> = {
  once: 'bot.routines.kind.once',
  interval: 'bot.routines.kind.interval',
  daily: 'bot.routines.kind.daily',
  weekly: 'bot.routines.kind.weekly',
  monthly: 'bot.routines.kind.monthly',
  cron: 'bot.routines.kind.cron',
};

const weekdayKeys: readonly BotMessageKey[] = [
  'bot.routines.weekday.1',
  'bot.routines.weekday.2',
  'bot.routines.weekday.3',
  'bot.routines.weekday.4',
  'bot.routines.weekday.5',
  'bot.routines.weekday.6',
  'bot.routines.weekday.7',
];

export function byKind(kind: BotSchedule['kind'], before?: BotSchedule): BotSchedule {
  const time_zone = before && 'time_zone' in before ? before.time_zone : Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
  const time = before && 'time' in before ? before.time : '09:00';
  switch (kind) {
    case 'once': return { kind, date: '', time, time_zone };
    case 'interval': return { kind, minutes: 60 };
    case 'daily': return { kind, time, time_zone };
    case 'weekly': return { kind, weekdays: [1], time, time_zone };
    case 'monthly': return { kind, day: 1, time, time_zone };
    case 'cron': return { kind, expression: '0 9 * * 1-5', time_zone };
  }
}

export function draftRoutine(conversation: string, report: boolean): BotRoutine {
  return { id: '', conversation_id: conversation, version: 0, report, name: '', objective: '', enabled: false,
    schedule: byKind('daily'), last_error: '', next_run_at: null, exhausted: false };
}

export function nextLabel(item: BotRoutine, locale: string) {
  if (!item.next_run_at) return '';
  const at = new Date(item.next_run_at);
  const timeZone = 'time_zone' in item.schedule ? item.schedule.time_zone : undefined;
  try {
    return at.toLocaleString(locale, { timeZone, month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit', timeZoneName: 'short' });
  } catch { return at.toLocaleString(locale); }
}

export function ScheduleFields({ value, report, change }: {
  value: BotSchedule; report: boolean; change: (schedule: BotSchedule) => void;
}) {
  const { bt } = useBotI18n();
  const listId = useId();
  const kinds = (Object.keys(scheduleKindKeys) as BotSchedule['kind'][]).filter(k => !report || k === 'daily' || k === 'weekly');
  function weekday(day: number) {
    if (value.kind !== 'weekly') return;
    const weekdays = value.weekdays.includes(day)
      ? value.weekdays.filter(d => d !== day)
      : [...value.weekdays, day].sort();
    change({ ...value, weekdays });
  }
  return <>
    <div className="bot-fields">
      <label>{bt('bot.routines.frequency')}
        <select value={value.kind} className="select-input" onChange={e => change(byKind(e.target.value as BotSchedule['kind'], value))}>
          {kinds.map(k => <option value={k} key={k}>{bt(scheduleKindKeys[k])}</option>)}
        </select>
      </label>
      {value.kind === 'once' && <label>{bt('bot.routines.date')}
        <input type="date" className="text-input" required value={value.date}
          onChange={e => change({ ...value, date: e.target.value })} /></label>}
      {value.kind === 'interval' && <label>{bt('bot.routines.minutes')}
        <input type="number" className="text-input" required min={1} max={4294967295} value={value.minutes || ''}
          onChange={e => change({ ...value, minutes: Number(e.target.value) })} /></label>}
      {value.kind === 'monthly' && <label>{bt('bot.routines.dayOfMonth')}
        <input type="number" className="text-input" required min={1} max={31} value={value.day || ''}
          onChange={e => change({ ...value, day: Number(e.target.value) })} /></label>}
      {'time' in value && <label>{bt('bot.routines.time')}
        <input type="time" className="text-input" required value={value.time}
          onChange={e => change({ ...value, time: e.target.value })} /></label>}
      {value.kind === 'cron' && <label>{bt('bot.routines.cronExpression')}
        <input className="text-input" required maxLength={128} value={value.expression}
          onChange={e => change({ ...value, expression: e.target.value })} /></label>}
      {'time_zone' in value && <label>{bt('bot.routines.timeZone')}
        <input className="text-input" required value={value.time_zone} list={listId} placeholder="Asia/Shanghai"
          onChange={e => change({ ...value, time_zone: e.target.value })} /></label>}
    </div>
    {value.kind === 'weekly' && <div className="bot-row bot-wrap">
      {weekdayKeys.map((key, i) =>
        <button type="button" className={'btn sm' + (value.weekdays.includes(i + 1) ? ' primary' : '')} key={key}
          aria-pressed={value.weekdays.includes(i + 1)} onClick={() => weekday(i + 1)}>
          {bt(key)}
        </button>)}
    </div>}
    {value.kind === 'monthly' && value.day > 28 && <p>{bt('bot.routines.monthlySkipHint')}</p>}
    {value.kind === 'cron' && <p>{bt('bot.routines.cronHint')}</p>}
    <datalist id={listId}>
      {['UTC', ...(Intl.supportedValuesOf?.('timeZone') ?? [])].map(zone => <option key={zone} value={zone} />)}
    </datalist>
  </>;
}

function applyRoutineEdits(base: BotRoutine, draft: BotRoutine, latest: BotRoutine): BotRoutine {
  return {
    ...latest,
    name: draft.name === base.name ? latest.name : draft.name,
    objective: draft.objective === base.objective ? latest.objective : draft.objective,
    enabled: draft.enabled === base.enabled ? latest.enabled : draft.enabled,
    schedule: JSON.stringify(draft.schedule) === JSON.stringify(base.schedule) ? latest.schedule : draft.schedule,
  };
}

export function RoutineEditor({ initial, save, back, busy, targets, selectTarget, conflict }: {
  conflict?: ReturnType<typeof useRoutines>['conflict'];
  targets: ReturnType<typeof routineTargets>; selectTarget?: boolean;
  initial: BotRoutine; save: (item: BotRoutine) => void; back: () => void; busy: boolean;
}) {
  const { bt } = useBotI18n();
  const [value, setValue] = useState(initial);
  const target = targets.find(option => option.key === value.conversation_id);
  const rule = value.schedule;
  const latest = conflict?.latest;
  const details = (rule: BotSchedule) => rule.kind === 'interval' ? bt('bot.routines.intervalMinutes', { count: rule.minutes })
    : [rule.kind === 'weekly' ? rule.weekdays.map(day => bt(weekdayKeys[day - 1])).join(', ')
      : rule.kind === 'monthly' ? bt('bot.routines.monthlyDay', { day: rule.day })
      : rule.kind === 'once' ? rule.date : rule.kind === 'cron' ? rule.expression : '',
      'time' in rule ? rule.time : '', rule.time_zone].filter(Boolean).join(' · ');
  const valid = !conflict && target && value.name.trim() && (value.report || value.objective.trim())
    && (!value.report || rule.kind === 'daily' || rule.kind === 'weekly')
    && (rule.kind !== 'weekly' || rule.weekdays.length > 0);
  return <form className="bot-stack bot-form bot-routine-form" inert={busy} onSubmit={e => {
    e.preventDefault();
    if (valid && !busy) save(value);
  }}>
    <div className="bot-row">
      <button type="button" className="btn ghost sm" disabled={busy} onClick={back}>
        <ArrowLeft size={15} />{bt('bot.common.back')}
      </button>
      <strong>{value.report ? bt('bot.routines.scheduledReport') : bt('bot.routines.routine')}</strong>
    </div>
    {selectTarget && <label>{bt('bot.console.routineTarget')}
      <select className="select-input" required value={target?.key ?? ''} disabled={!!value.id}
        onChange={e => setValue({ ...value, conversation_id: e.target.value })}>
        {!target && <option value="" disabled>{bt('bot.routines.chooseConversation')}</option>}
        {targets.map(option => <option key={option.key} value={option.key}>{option.label}</option>)}
      </select>
    </label>}
    {!target && value.conversation_id && <p role="alert">{bt('bot.routines.targetUnavailable')}</p>}
    <label>{bt('bot.routines.name')}
      <input className="text-input" required value={value.name} autoFocus={!!target} maxLength={64}
        placeholder={value.report ? bt('bot.routines.reportPlaceholder') : bt('bot.routines.routinePlaceholder')}
        onChange={e => setValue({ ...value, name: e.target.value })} />
    </label>
    {value.report && <p>{bt('bot.routines.reportHint')}</p>}
    <label>{value.report ? bt('bot.routines.reportFocus') : bt('bot.routines.instructions')}
      <textarea className="text-area" rows={3} required={!value.report} maxLength={4096} value={value.objective}
        onChange={e => setValue({ ...value, objective: e.target.value })} /></label>
    <ScheduleFields value={value.schedule} report={value.report}
      change={schedule => setValue({ ...value, schedule })} />
    <label className="bot-check">
      <input type="checkbox" checked={value.enabled} onChange={e => setValue({ ...value, enabled: e.target.checked })} />
      {bt('bot.routines.enableOnSave')}
    </label>
    {target && <output className="bot-text" aria-label={bt('bot.routines.preview')}>
      {target.label} · {bt(scheduleKindKeys[rule.kind])} · {details(rule)} · {bt(value.enabled ? 'bot.routines.enabled' : 'bot.routines.paused')}
    </output>}
    <p>{bt('bot.routines.hostHint')}</p>
    {conflict && <div className="bot-banner bot-stack" role="alert">
      <span>{bt('bot.routines.conflict')}</span>
      {conflict.loading ? <span>{bt('bot.console.routinesLoading')}</span>
        : !latest ? <button className="btn sm" type="button" onClick={conflict.retry}>{bt('bot.common.retry')}</button>
        : <>
          <strong>{latest.name}</strong>
          <span>{bt(scheduleKindKeys[latest.schedule.kind])} · {details(latest.schedule)} · {bt(latest.enabled ? 'bot.routines.enabled' : 'bot.routines.paused')}</span>
          {latest.objective && <span>{latest.objective}</span>}
          <button type="button" className="btn sm" onClick={() => {
            setValue(applyRoutineEdits(initial, value, latest));
            conflict.apply(latest);
          }}>{bt('bot.routines.reapply')}</button>
        </>}
    </div>}
    <div className="bot-row bot-routine-actions">
      <button type="button" className="btn ghost" disabled={busy} onClick={back}>{bt('bot.common.cancel')}</button>
      <button type="submit" className="btn primary" disabled={!valid || busy}>{bt('bot.common.save')}</button>
    </div>
  </form>;
}
