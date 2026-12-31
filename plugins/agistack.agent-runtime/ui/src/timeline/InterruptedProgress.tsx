import { useMemo } from 'react';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { TeamTaskDto } from '@agistack/plugin-contracts/generated/TeamTaskDto';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { translateLocal, type I18nKey } from '../locale';

type Events = readonly SessionEventDto[];

// Walk only the explicit continuation chain. A nearby turn or a matching
// prompt is not sufficient evidence that two operations share progress.
function lineage(events: Events, turn: number) {
  const turns = new Set([turn]);
  let expected: string | undefined;
  for (let i = events.length - 1; i >= 0; i--) {
    const p = events[i].payload;
    if (p.type !== 'plugin_custom' || p.data.plugin_id !== 'agistack.agent-runtime' ||
      p.data.event_type !== 'operation.bound.v1') continue;
    const binding = p.data.payload;
    if (!binding || typeof binding !== 'object' || !('turn' in binding) || binding.turn !== turn) continue;
    if (expected && (!('message' in binding) || binding.message !== expected)) break;
    turns.add(turn);
    const parent = 'parent' in binding && binding.parent;
    if (!parent || typeof parent !== 'object' || !('turn' in parent) || !('message' in parent) ||
      typeof parent.turn !== 'number' || !Number.isSafeInteger(parent.turn) || parent.turn < 1 ||
      parent.turn >= turn || typeof parent.message !== 'string' || !parent.message) break;
    turn = parent.turn;
    expected = parent.message;
  }
  return turns;
}

function recordedProgress(events: Events, turn: number) {
  const turns = lineage(events, turn);
  const tasks = new Map<string, TeamTaskDto>();
  const children = new Map<string, string>();
  const unanswered = new Map<string, number>();
  let selected = false;
  let returned = 0;
  let unknown = 0;
  let failed = 0;
  for (const {payload: p} of events) {
    if (p.type === 'turn_start' || p.type === 'turn_end') selected = turns.has(p.data.turn);
    if ((p.type === 'tool_call' || p.type === 'tool_result') && turns.has(p.data.turn)) {
      const key = [p.data.turn, p.data.step, p.data.call_id].join('/');
      const pending = unanswered.get(key) ?? 0;
      if (p.type === 'tool_call') {
        unanswered.set(key, pending + 1);
        continue;
      }
      if (pending > 1) unanswered.set(key, pending - 1);
      else unanswered.delete(key);
      const {error, is_error} = p.data;
      if (error?.name === 'DesktopPermission' || error?.code === 'TOOL_ALREADY_COMPLETED' ||
        error?.code === 'TOOL_REPLAY_BLOCKED') continue;
      if (!is_error && !error) returned++;
      else if (error?.effect === 'none') failed++;
      else unknown++;
    }
    // A settlement may arrive after TurnEnd. Its summary and the tool
    // payloads are untrusted prose, never a verdict or an error category.
    if (!selected) continue;
    if (p.type === 'inbox_spliced') {
      for (const {source} of p.data.inserted) {
        if (source.kind === 'subagent_settled') children.set(source.sender_session_id, source.stop_reason);
      }
    } else if (p.type === 'team_task_updated') {
      const task = p.data.snapshot;
      if ((tasks.get(task.id)?.revision ?? -1) < task.revision) tasks.set(task.id, task);
    }
  }
  for (const count of unanswered.values()) unknown += count;
  const pending = [...tasks.values()].filter(t => t.status === 'pending' || t.status === 'in_progress');
  const reports = [...children.values()];
  const incomplete = reports.filter(r => r !== 'completed').length;
  const policy = reports.filter(r => r === 'model_policy_unavailable').length;
  return {returned, unknown, failed, pending, reports: reports.length, incomplete, policy};
}

export function InterruptedProgress({events, turn}: {events: Events; turn: number}) {
  const {locale, t} = useI18n();
  const tr = (key: I18nKey, count: number) => translateLocal(key, locale, t, {count});
  const p = useMemo(() => recordedProgress(events, turn), [events, turn]);
  const tools = [
    p.returned && tr('progress.returns', p.returned),
    p.unknown && tr('progress.unknown', p.unknown),
    p.failed && tr('progress.failed', p.failed),
  ].filter(Boolean);
  const children = [
    p.reports && tr('progress.children', p.reports),
    p.incomplete && tr('progress.incomplete', p.incomplete),
    p.policy && tr('progress.policy', p.policy),
  ].filter(Boolean);
  if (!tools.length && !children.length && !p.pending.length) return null;
  return <div className="turn-result-detail" data-testid="interrupted-progress">
    {tools.length > 0 && <div>{tools.join(' · ')}</div>}
    {children.length > 0 && <div>{children.join(' · ')}</div>}
    {p.pending.length > 0 && <details>
      <summary>{tr('progress.pending', p.pending.length)}</summary>
      <ul>{p.pending.map(task => <li key={task.id}>{task.subject}</li>)}</ul>
    </details>}
    {(p.returned > 0 || p.unknown > 0) && <div>{translateLocal('progress.resume', locale, t)}</div>}
  </div>;
}
