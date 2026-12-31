import '@testing-library/jest-dom/vitest';
import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, expect, it } from 'vitest';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import { UiSurfaceProvider, type UiSurface } from '@agistack/plugin-ui-sdk';
import { InterruptedProgress } from './InterruptedProgress';

const surface: UiSurface = {
  i18n: {locale: 'zh-CN', t: key => key, formatDuration: String, formatRelativeTime: String},
  Outlet: ({children, fallback}) => children ?? fallback ?? null,
};
const ev = (seq: number, payload: SessionEventDto['payload']): SessionEventDto =>
  ({seq, payload, event_type: payload.type, timestamp_ms: seq, text: null});
const bound = (seq: number, turn: number, parent?: number) => ev(seq, {type: 'plugin_custom', data: {
  plugin_id: 'agistack.agent-runtime', event_type: 'operation.bound.v1',
  payload: {turn, message: 'op-' + turn, parent: parent ? {turn: parent, message: 'op-' + parent} : null},
}});
const begin = (seq: number, turn: number) => ev(seq, {type: 'turn_start', data: {turn}});
const end = (seq: number, turn: number) => ev(seq, {type: 'turn_end', data: {turn, reason: 'error'}});
const result = (seq: number, turn: number, failed = false) => ev(seq, {type:'tool_result', data: {
  turn, step: seq, call_id: 'same', is_error: failed, content: [{kind: 'text', text:'private-output'}],
  error: failed ? {name: 'write', code: 'TOOL_TIMEOUT', effect: 'unknown'} : undefined,
}});
const task = (seq: number, id: string, status: string) => ev(seq, {type: 'team_task_updated', data: {snapshot: {
  id, subject: id, status, description:'private-description', revision:seq, owner_name:null,
  owner_id:null, blocked_by:[], write_scopes:[],
}}});
const child = (seq: number, id: string, reason: string) => ev(seq, {type: 'inbox_spliced', data: {
  target: 'next_turn', start: 0, delete_count: 0, inserted: [{
    message_id: id, content: [], source: {kind:'subagent_settled', sender_session_id:id,
      summary:'private-child MODEL_POLICY_UNAVAILABLE', stop_reason:reason},
  }],
}});

function mount(events: SessionEventDto[], turn: number) {
  render(<UiSurfaceProvider value={surface}><InterruptedProgress events={events} turn={turn}/></UiSurfaceProvider>);
}

afterEach(cleanup);

it('keeps bound progress across a resumed turn and deduplicates late child reports without model access', () => {
  const events = [
    bound(1,1), begin(2,1), result(3,1), task(4,'unrelated','pending'), end(5,1),
    bound(6,2), begin(7,2), result(8,2), task(9,'done','pending'), task(10,'verify','in_progress'), end(11,2),
    bound(12,3,2), begin(13,3), task(14,'done','completed'), result(15,3,true), end(16,3),
    child(17,'a','model_policy_unavailable'), child(18,'b','error'), child(19,'c','completed'),
    child(20,'b','error'),
  ];
  mount(events,3);
  const region = screen.getByTestId('interrupted-progress');
  expect(region).toHaveTextContent('工具已返回 1 次');
  expect(region).toHaveTextContent('1 项操作结果待核实');
  expect(region).toHaveTextContent('3 条子任务回执');
  expect(region).toHaveTextContent('2 项未完成');
  expect(region).toHaveTextContent('1 项受模型策略限制');
  expect(region).toHaveTextContent('verify');
  expect(region).not.toHaveTextContent(/private|unrelated|done/);
  expect(screen.queryByRole('button')).toBeNull();
});

it('shows no fabricated progress for an empty or unrelated turn', () => {
  mount([begin(1,1), result(2,1), end(3,1), begin(4,2), end(5,2)],2);
  expect(screen.queryByTestId('interrupted-progress')).toBeNull();
});

it('leaves consent to the permission card and ignores suppressed duplicate writes', () => {
  const events = [begin(1,1)];
  for (const code of ['CUA_APP_CONSENT_REQUIRED', 'TOOL_ALREADY_COMPLETED', 'TOOL_REPLAY_BLOCKED']) {
    events.push(ev(events.length + 1, {type:'tool_result',data:{
      turn:1, step:1, call_id:'id', is_error:true, content:[],
      error:{name:code.startsWith('CUA_') ? 'DesktopPermission' : 'ToolCallRecovery', code, effect:'none'},
    }}));
  }
  mount([...events, end(5,1)], 1);
  expect(screen.queryByTestId('interrupted-progress')).toBeNull();
});

it('keeps an unanswered tool call visible without suggesting it should run again', () => {
  mount([begin(1,1),ev(2,{type:'tool_call',data:{
    turn:1, step:2, call_id:'call', name:'write', raw_arguments:'private',
  }}),end(3,1)],1);
  const region = screen.getByTestId('interrupted-progress');
  expect(region).toHaveTextContent('1 项操作结果待核实');
  expect(region).not.toHaveTextContent('private');
});
