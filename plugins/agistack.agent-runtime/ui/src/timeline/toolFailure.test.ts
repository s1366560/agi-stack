import { expect, it } from 'vitest';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionEventPayloadDto } from '@agistack/plugin-contracts/generated/SessionEventPayloadDto';
import { IncrementalTimelineAssembler } from './incrementalTimeline';
import { assembleTimeline } from './timelineAssembler';

function event(seq: number, payload: SessionEventPayloadDto): SessionEventDto {
  return {seq, timestamp_ms: seq, event_type: payload.type, text: null, payload};
}
const start = event(1, {type:'turn_start', data: {turn:1}});
const user = event(2, {type:'user_message',data:{message_id:'op-legacy',source:{kind:'user'},content:[]}});
const call = event(3, {type:'tool_call',data:{name:'write',turn:1,step:2,call_id:'c',raw_arguments:'{}'}});
const result = event(4, {type:'tool_result',data:{turn:1,step:2,call_id:'c',is_error:true,
  error:{name:'write',code:'EXECUTION_FAILED',effect:'unknown'},content:[]}});
const end = event(5, {type:'turn_end',data:{reason:'completed',turn:1}});

it.each([
  [start, user, call, result, end],
  [start, user, result, end],
  [start, call, result, end],
])('shows the tool error without overriding a completed turn, including paged history', (...events) => {
  const [turn] = assembleTimeline(events);
  const tool = turn.items.find(t => t.kind === 'process_group')?.tools[0];
  expect(tool).toMatchObject({step:2, callId:'c', name:'write', status:'failed', isError:true});
  expect(turn.status).toBe('completed');
  expect(new IncrementalTimelineAssembler().assemble('s',events)).toEqual([turn]);
});

it.each(['TOOL_TIMEOUT', 'TOOL_CANCELLED', 'EXECUTION_FAILED', 'TOOL_CALL_INTERRUPTED', 'TOOL_OUTCOME_UNKNOWN'])(
  'renders legacy %s as a regular tool error', code => {
    const legacy = event(4, {type:'tool_result',data:{turn:1,step:2,call_id:'c',is_error:true,
      error:{name:'write',code},content:[]}});
    const [turn] = assembleTimeline([start,user,call,legacy,end]);
    expect(turn.status).toBe('completed');
    expect(turn.items.find(t => t.kind === 'process_group')?.tools[0]?.status).toBe('failed');
  });
