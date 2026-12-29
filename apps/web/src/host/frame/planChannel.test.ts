import { expect, it, vi } from 'vitest';
import { planChannel,decisionTargets } from './planChannel';

it('keeps a single operation owner for the lifetime of a session document', async () => {
  const resume = vi.fn();
  const update = vi.fn();
  const channel = planChannel('A',update);
  const lifetime = new AbortController();
  const send = vi.fn();
  channel.connect(send,lifetime.signal);
  channel.onResume(resume);
  channel.receive('resume','B');
  channel.receive('snapshot',{sessionId:'B',todos:[],mode:'execute'});
  expect(resume).not.toHaveBeenCalled();
  expect(update).not.toHaveBeenCalled();
  channel.receive('snapshot',{sessionId:'A',todos:[],mode:'plan'});
  expect(update).toHaveBeenCalledOnce();
  channel.receive('resume','A');
  expect(resume).toHaveBeenCalledWith('A');
  const call = channel.call('approve',true,3);
  expect(send).toHaveBeenCalledExactlyOnceWith({type:'plan',id:1,method:'approve',args:[true,3]});
  channel.receive('result',1,true);
  await call;
  const outstanding = channel.call('refreshTodos','A');
  lifetime.abort();
  await expect(outstanding).rejects.toThrow();
  await expect(channel.call('approve',true,3)).rejects.toThrow();
  expect(send).toHaveBeenCalledTimes(2);
});

it('locates only the mounted editor matching the current session and document',()=>{
  const focus=vi.fn();
  const mounted=new AbortController();
  const targets=decisionTargets();
  targets.bind('review',focus,mounted.signal);
  const snapshot={singleDecision:true,sessionId:'A',mode:'plan',todos:[],plan:{
    session_id:'A',title:'T',content_markdown:'Review',version:1,updated_at_ms:100,status:'pending_approval' as const,
  }};
  expect(targets.find({...snapshot,singleDecision:undefined})).toBeUndefined();
  const locate=targets.find(snapshot)!;
  locate('A',1,99);
  locate('B',1,100);
  expect(focus).not.toHaveBeenCalled();
  locate('A',1,100);
  expect(focus).toHaveBeenCalledOnce();
  mounted.abort();
  locate('A',1,100);
  expect(focus).toHaveBeenCalledOnce();
  expect(targets.find(snapshot)).toBeUndefined();
});
