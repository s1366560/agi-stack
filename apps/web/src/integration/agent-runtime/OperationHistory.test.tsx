import { act, cleanup, fireEvent, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { ChatWorkbench } from '@agistack/agent-runtime-ui';
import { useSessionStore } from '@agistack/agent-runtime-ui/testing';
import { localeRuntime } from '@/i18n/localeRuntime';
import { AgentBindings } from '@/integration/packages';
import { render, testSdk } from '@/integration/render';
import type { SessionEventPayloadDto } from '@/generated/SessionEventPayloadDto';
import type { SessionSnapshotDto } from '@/generated/SessionSnapshotDto';

afterEach(() => {
  cleanup();
  useSessionStore.getState().reset();
  localeRuntime.setLocale('en');
});

const info = {turn:3,step:8};
function custom(event_type:string, fields:Record<string,unknown>): SessionEventPayloadDto {
  return {type:'plugin_custom',data:{plugin_id:'agistack.agent-runtime',event_type,payload:{...info,...fields}}};
}
const bound = custom('operation.bound.v1',{message:'op-original'});
function seed(payloads:SessionEventPayloadDto[], reason: SessionSnapshotDto['last_turn_end_reason']='awaiting_human', pending:string[]=[]) {
  const store = useSessionStore.getState();
  store.setActiveSession('s');
  const events:SessionEventPayloadDto[] = [{type:'turn_start',data:{turn:3}}, ...payloads];
  if (reason === 'awaiting_human' || reason === 'error') events.push({type:'turn_end',data:{turn:3,reason}});
  store.hydrateSession('s',events.map((payload,seq)=>({
    seq, timestamp_ms:Date.now(), event_type:payload.type, text:null, payload,
  })),{
    session_id:'s',current_turn:3,active_surface_count:1,event_count:events.length,plugin_projections:{},
    total_usage:{prompt_tokens:0,completion_tokens:0,cache_write_tokens:0,cached_tokens:0},tool_cards:[],
    team_tasks:[],pending_inbox_next_turn:0,pending_inbox_next_step:0,pending_hitl_calls:pending,last_turn_end_reason:reason,
  });
}
function open(fetch = vi.fn().mockResolvedValue({session_id:'s', operation_id:'original', status:'failed', failure:{actions:[]}})) {
  const sdk = testSdk('agent-runtime');
  const props = { onSend:vi.fn(),onSteer:vi.fn(),onCancel:vi.fn(),onSelectSession:vi.fn(),onOpenModelsSettings:vi.fn(),onFork:vi.fn() };
  render(<AgentBindings><ChatWorkbench sdk={{...sdk,routes:{...sdk.routes,fetch}}} {...props}/></AgentBindings>);
  return {fetch,...props};
}
it('reloads a real missing approval without implying that an ordinary message approves it', async () => {
  seed([bound],null,['pending-1']);
  const {onSelectSession,fetch} = open();
  expect(screen.queryByText(/Type your approval/)).toBeNull();
  await act(async () => { fireEvent.click(screen.getByRole('button',{name:'Reload approval'})); });
  expect(onSelectSession).toHaveBeenCalledWith('s');
  expect(fetch).not.toHaveBeenCalled();
});

it('renders an interrupted tool as a failed turn without a second status control', async () => {
  seed([bound,{type:'tool_call',data:{...info,call_id:'c',name:'bash',raw_arguments:'{}'}},
    {type:'tool_result',data:{...info,call_id:'c',is_error:true,content:[],
      error:{code:'TOOL_CALL_INTERRUPTED',name:'ToolCallRecovery',effect:'unknown'}}}],'error');
  const {fetch} = open();
  expect(screen.getByText('Turn failed')).toBeVisible();
  await waitFor(() => expect(fetch.mock.calls).toEqual([['/operations/original?session_id=s']]));
  expect(screen.queryByRole('button',{name:/Inspect tool status|Stop tracking/})).toBeNull();
  expect(screen.getByRole('textbox')).toBeEnabled();
});

it.each(['paused','unavailable'])('shows a historical %s decision as a terminal failure and keeps the composer available', async decision => {
  seed([bound, custom('supervisor.review.v1', {decision})]);
  const {fetch, onSend, onSteer} = open();
  expect(screen.getByText('Turn failed')).toBeVisible();
  expect(screen.queryByTestId('hitl-takeover-gate')).toBeNull();
  expect(screen.getAllByRole('textbox')).toHaveLength(1);
  expect(screen.getByRole('textbox')).toBeEnabled();
  await waitFor(() => expect(fetch.mock.calls).toEqual([['/operations/original?session_id=s']]));
  expect(onSend).not.toHaveBeenCalled();
  expect(onSteer).not.toHaveBeenCalled();
});

it('keeps a pending approval in control when the same turn has an older decision', async () => {
  seed([bound, custom('supervisor.review.v1', {decision:'paused'})], 'awaiting_human', ['call-id']);
  const {fetch, onSend} = open();
  expect(await screen.findByRole('button',{name:'Reload approval'})).toBeVisible();
  expect(screen.queryByText('Turn failed')).toBeNull();
  const draft = screen.getByRole('textbox');
  fireEvent.change(draft, {target:{value:'Draft'}});
  fireEvent.keyDown(draft, {key:'Enter'});
  expect(onSend).not.toHaveBeenCalled();
  expect(fetch).not.toHaveBeenCalled();
});
