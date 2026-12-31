import '@testing-library/jest-dom/vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import { UiSurfaceProvider, type UiSurface } from '@agistack/plugin-ui-sdk';
import { en } from '../locale';
import { assembleTimeline } from './timelineAssembler';
import { TimelineTurnView } from './TimelineTurnView';

const dictionary: Record<string, string> = en;
const surface: UiSurface = {
  i18n: {locale:'en', t:key => dictionary[key] ?? key, formatDuration:String, formatRelativeTime:String},
  Outlet: ({children, fallback}) => children ?? fallback ?? null,
};
const ev = (seq:number, payload:SessionEventDto['payload']):SessionEventDto => ({
  seq, payload, event_type:payload.type, timestamp_ms:100 + seq, text:null,
});
const start = ev(1, {type:'turn_start', data:{turn:1}});
const input = ev(2, {type:'user_message', data:{message_id:'m1', source:{kind:'user'},
  content:[{kind:'text', text:'Original task'}]}});
const tool = ev(3, {type:'tool_call', data:{
  turn:1, step:1, name:'bash', call_id:'c1', raw_arguments:'{"command":"private"}',
}});
const result = ev(4, {type:'tool_result', data:{
  turn:1, step:1, call_id:'c1', is_error:false, content:[{kind:'text', text:'{"timed_out":true}'}],
}});
const partial = ev(6, {type:'assistant_message', data:{
  turn:1,step:2,content:[{kind:'text', text:'Work so far'}], tool_calls:[], stream:[], interrupted:true,
}});
const error = ev(8, {type:'turn_end', data:{turn:1, reason:'error'}});
const completed = ev(8, {type:'turn_end', data:{turn:1, reason:'completed'}});
function attempt(code:string, step:number, text:boolean) {
  return ev(5, {type:'assistant_attempt',data:{
    turn:1, step, stream:text ? [{kind:'text_delta', text:'Work so far'}] : [],
    failure:{code, domain:'model', severity:'error', effect:'unknown', diagnostic_id:'output', actions:[]},
  }});
}

function receipt(outcome:string, remaining:string, turn=1, evidence=[4]) {
  return ev(7, {type:'plugin_custom', data:{
    plugin_id:'agistack.agent-runtime', event_type:'delivery.v1',
    payload:{turn,delivery:{outcome, remaining, evidence}},
  }});
}

function mount(events:SessionEventDto[], latest=true, openSettings?: () => void) {
  const [turn] = assembleTimeline(events);
  const send = vi.fn();
  render(<UiSurfaceProvider value={surface}>
    <TimelineTurnView turn={turn} isLatestTurn={latest} onRetry={send} onOpenModelsSettings={openSettings}/>
  </UiSurfaceProvider>);
  return {turn, send};
}

afterEach(cleanup);

it('distinguishes a model policy failure from a service failure and prevents blind replay', () => {
  const settings = vi.fn();
  const {send} = mount([start,input,tool,result,attempt('MODEL_POLICY_UNAVAILABLE',2,true),partial,error],true,settings);
  expect(screen.getByText(en['timeline.failure.MODEL_POLICY_UNAVAILABLE'])).toBeInTheDocument();
  expect(screen.getAllByText('Work so far')).toHaveLength(1);
  expect(screen.queryByRole('button',{name:'Regenerate'})).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:en['timeline.network.models']}));
  expect(settings).toHaveBeenCalledOnce();
  expect(send).not.toHaveBeenCalled();
});

it('keeps a late child receipt on its interrupted parent without showing it as user guidance', () => {
  const notification = ev(9,{type:'inbox_spliced',data:{
    target:'next_step',start:0,delete_count:0,inserted:[{
      message_id:'child-report',content:[{kind:'text',text:'private child message'}],
      source:{kind:'subagent_settled',sender_session_id:'child',summary:'private',stop_reason:'error'},
    }],
  }});
  const turns = assembleTimeline([start,input,attempt('PROVIDER_FAILURE',2,false),error,notification]);
  expect(turns).toHaveLength(1);
  expect(turns[0].status).toBe('failed');
  expect(turns[0].hasHumanInterruption).toBe(false);
  expect(JSON.stringify(turns)).not.toContain('private child message');
});

it.each([
  ['blocked', 'Verify installation', 'Task blocked'],
  ['partial', 'Check remaining files', 'Partially delivered'],
  ['unverified', 'Confirm effects', 'Delivery unverified'],
  ['delivered', '', 'Delivered'],
])('displays the agent verdict %s and cited result separately from turn status', (outcome, remaining, label) => {
  const {turn} = mount([start,input,tool,result,receipt(outcome,remaining),completed]);
  expect(turn.status).toBe('completed');
  expect(screen.getByTestId('turn-fold-1')).toHaveTextContent(label);
  const details = screen.getByTestId('turn-delivery-1');
  expect(details).toHaveTextContent('#4 bash');
  if (remaining) expect(details).toHaveTextContent(remaining);
});

it.each([
  [],
  [receipt('delivered','',2)],
  [receipt('delivered','',1,[8])],
  [receipt('delivered','',1,[4,4])],
  [receipt('delivered',''),ev(7,{type:'step_end',data:{turn:1,step:2}})],
])('keeps legacy or invalid reports unverified', (...events) => {
  mount([start,input,tool,result,...events,completed]);
  expect(screen.getByTestId('turn-fold-1')).toHaveTextContent('Delivery unverified');
});

it.each(['OUTPUT_LIMIT','INCOMPLETE_TOOL_CALL'])('S14/S18 offers safe review after %s without text or prompt', code => {
  const {send} = mount([start,tool,result,attempt(code,2,false),error]);
  fireEvent.click(screen.getByRole('button',{name:'Continue answer'}));
  expect(send).not.toHaveBeenCalled();
  const edit = screen.getByRole('textbox') as HTMLTextAreaElement;
  expect(edit.value).toContain('verify the effects');
  expect(edit.value).not.toContain('private');
  fireEvent.click(screen.getByRole('button',{name:'Send new request'}));
  expect(send).toHaveBeenCalledExactlyOnceWith(edit.value);
});

it('S14 retains the matching failure behind interrupted text and avoids replaying writes', () => {
  const {send} = mount([start,input,tool,result,attempt('OUTPUT_LIMIT',2,true),partial,error]);
  expect(screen.getAllByText('Work so far')).toHaveLength(1);
  expect(screen.queryByRole('button',{name:'Regenerate'})).toBeNull();
  expect(screen.getByText(en['timeline.failure.OUTPUT_LIMIT'])).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button',{name:'Continue answer'}));
  const edit = screen.getByRole('textbox') as HTMLTextAreaElement;
  expect(edit.value).not.toContain('Original task');
  expect(edit.value).not.toContain('Work so far');
  fireEvent.click(screen.getByRole('button',{name:'Keep current answer'}));
  expect(send).not.toHaveBeenCalled();
});

it('does not reuse an earlier failed attempt after a different interrupted step', () => {
  mount([start,input,attempt('OUTPUT_LIMIT',1,true),partial,error]);
  expect(screen.queryByRole('button',{name:'Continue answer'})).toBeNull();
});

it('keeps partial prose at max_tokens stopped and offers a reviewed text-only continuation', () => {
  const {turn,send} = mount([start,input,partial,ev(8,{type:'turn_end',data:{turn:1,reason:'max_tokens'}})]);
  expect(turn.status).toBe('stopped');
  expect(screen.getAllByText('Output limit reached')).toHaveLength(1);
  fireEvent.click(screen.getByRole('button',{name:'Continue answer'}));
  const edit = screen.getByRole('textbox') as HTMLTextAreaElement;
  expect(edit.value).toContain('Work so far');
  expect(send).not.toHaveBeenCalled();
});

it('never offers continuation for an older failure', () => {
  mount([start,input,attempt('OUTPUT_LIMIT',2,false),error], false);
  expect(screen.queryByRole('button',{name:'Continue answer'})).toBeNull();
});

it('keeps the no-text max_tokens continuation available without a tool history', () => {
  const {send} = mount([start, input, ev(8, {type:'turn_end',data:{turn:1,reason:'max_tokens'}})]);
  fireEvent.click(screen.getByRole('button',{name:'Continue answer'}));
  expect((screen.getByRole('textbox') as HTMLTextAreaElement).value).toContain('verify the effects');
  expect(send).not.toHaveBeenCalled();
});

it('keeps normal text-only answers free of a tool-delivery warning', () => {
  mount([start,input,completed]);
  expect(screen.queryByText('Delivery unverified')).toBeNull();
});
