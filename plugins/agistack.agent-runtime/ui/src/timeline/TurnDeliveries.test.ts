import { expect, it } from 'vitest';
import { turnDeliveries } from './TurnDeliveries';
import type { TimelineTurn } from './timelineAssembler';

const result = { id:'a', title:'Summary', kind:'markdown', session_id:'s', content:'first', path:null };
const tool = { name:'present_deliverable', status:'succeeded', outputPreview:JSON.stringify(result) };
const turn = (...tools: unknown[]) => ({ items:[{kind:'process_group',tools}] } as TimelineTurn);

it('keeps separately delivered versions even with matching titles and replayed results', () => {
  const second={...result,id:'b',content:'second'};
  expect(turnDeliveries(turn(tool,tool,{...tool,outputPreview:JSON.stringify(second)}),'s')).toEqual([result,second]);
});
it('never infers a delivery from input, another session, a failed call or a truncated result', () => {
  expect(turnDeliveries(turn(tool),'other')).toEqual([]);
  expect(turnDeliveries(turn(...[{name:'other'}, {status:'running'}, {effect:'unknown'}, {isError:true},
    {isAborted:true}, {outputPreview:'{', rawArguments:tool.outputPreview}].map(x=>({...tool,...x}))),'s')).toEqual([]);
});
