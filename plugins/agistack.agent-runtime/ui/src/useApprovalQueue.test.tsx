import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import {createTestUiSdk} from '@agistack/plugin-testkit/ui';
import type {DraftPort, LocalRecovery} from '@agistack/plugin-ui-sdk';
import {useApprovalQueue} from './useApprovalQueue';

afterEach(cleanup);
const approvals=['a','b'].map(call_id=>({session_id:'one',tool_name:'bash',kind:'tool_approval',
  call_id,options:[],raw_arguments:'{}',reason:'Confirm',created_at_ms:12}));
async function setup(state='completed',withAttachment=false,planned=false,checkModel?:()=>Promise<boolean>,enqueue=true) {
  let saved:LocalRecovery={draft:'',operations:[]};
  const port:DraftPort={
    load:async()=>saved,
    saveDraft:async(draft,edit,revision)=>{
      if ((saved.edit?.revision??'')!==revision) throw Error('conflict');
      saved={draft,edit,operations:[]};
    },
    clearDraft:async rev=>{ if(saved.edit?.revision===rev) saved={draft:'',operations:[]}; },
  };
  const calls=vi.fn(async (_path:string,init?:RequestInit)=>{
    const body=JSON.parse(String(init?.body));
    return {operation_id:body.operation_id,session_id:'one',status:'completed'};
  });
  const sdk={...createTestUiSdk('agistack.agent-runtime',{fetch:calls}).sdk,drafts:{open:()=>port}};
  const draft={text:'/execute',staged:withAttachment ? [{id:'file',session_id:'one',filename:'file',mime_type:'text/plain',
    sha256:'digest',byte_size:42,url:'secret-url',created_at_ms:1}] : []};
  const restore=vi.fn((_draft:unknown,saved:()=>void)=>{saved();return true;});
  const take=vi.fn(()=>draft);
  let queue!:ReturnType<typeof useApprovalQueue>;
  function View({session='one',turnState=state,connected=true,version=1,approved,turn=3}:
    {session?:string;turnState?:string;connected?:boolean;version?:number;approved?:boolean;turn?:number}) {
    const plan=planned ? {session,version,state:approved===undefined?'pending_approval':approved?'approved':'rejected',
       approved,dispatch:approved===undefined?undefined:'dispatched',operation:'plan-id'} : undefined;
    queue=useApprovalQueue({sdk,session,created:10,turn,turnState,connected,preset:null,plan,approvals:planned?[]:approvals,pending:[],
      resolving:false,draft,canQueue:true,take,restore,attachments:[],locale:'en',checkModel});
    return queue.notice;
  }
  const view=render(<View/>);
  const queueButton=await screen.findByRole('button',{name:'Send after approval'});
  await waitFor(()=>expect(queueButton.hasAttribute('disabled')).toBe(false));
  if (enqueue) {
    await act(async()=>fireEvent.click(queueButton));
    expect(take).toHaveBeenCalledOnce();
  }
  const approve=(i:number)=>queue.decided(approvals[i],'approve_once',{status:'submitted',operationId:'proof-'+i});
  return {calls,take,restore,approve,view,View,port,original:queue,deny:()=>queue.decided(approvals[1],'deny',{status:'submitted'})};
}
it('never submits or takes the current draft simply because an approval succeeded',async()=>{
  const {calls,take,approve,port}=await setup('completed',true,false,undefined,false);
  await act(async()=>{approve(0);approve(1);});
  expect(take).not.toHaveBeenCalled();
  expect(calls).not.toHaveBeenCalled();
  expect((await port.load()).draft).toBe('');
});

it('does not release a queued follow-up for a reused call id with a different creation time',async()=>{
  const {calls,original,approve}=await setup();
  await act(async()=>{
    original.decided({...approvals[0],created_at_ms:99},'approve_once',{status:'submitted',operationId:'later'});
    approve(1);
  });
  expect(calls).not.toHaveBeenCalled();
  expect(screen.queryByText('Withdraw from queue')).not.toBeNull();
});

it('requires all matching approvals and submits once as a new message, even for a slash command',async()=>{
  const {calls,approve}=await setup();
  await act(async()=>approve(0));
  expect(calls).not.toHaveBeenCalled();
  await act(async()=>{approve(1);approve(1);});
  expect(calls).toHaveBeenCalledOnce();
  const [url,init]=calls.mock.calls[0];
  expect(url).toContain('/sessions/one/follow-up?');
  expect(url).toContain('turn=3');
  expect(JSON.parse(String(init?.body)).message).toBe('/execute');
});
it.each(['withdraw','restart','disconnect'])('does not commit an unsent message while checking the model on %s', async action=>{
  let finish!:(result:boolean)=>void;
  const check=vi.fn(()=>new Promise<boolean>(r=>{finish=r;}));
  const {calls,restore,approve,view,View,port}=await setup('completed',false,false,check);
  await act(async()=>{approve(0);approve(1);});
  expect(check).toHaveBeenCalledOnce();
  expect((await port.load()).edit?.revision).toMatch(/^wait-/);
  if (action==='withdraw') await act(async()=>fireEvent.click(screen.getByText('Withdraw from queue')));
  if (action==='restart') {
    view.unmount();
    await act(async()=>{render(<View/>);});
  }
  if (action==='disconnect') {
    await act(async()=>view.rerender(<View connected={false}/>));
    await act(async()=>view.rerender(<View/>));
  }
  await act(async()=>finish(true));
  expect(restore).toHaveBeenCalledOnce();
  expect(calls).not.toHaveBeenCalled();
});
it.each(['withdraw','reject','reopen'])('retains an unsubmitted queue on %s',async action=>{
  const {calls,restore,approve,deny,view,View}=await setup();
  await act(async()=>approve(0));
  if (action==='withdraw') await act(async()=>fireEvent.click(screen.getByText('Withdraw from queue')));
  if (action==='reject') await act(async()=>deny());
  if (action==='reopen') { view.unmount(); await act(async()=>{render(<View/>);}); }
  expect(restore).toHaveBeenCalledWith({text:'/execute',staged:[]},expect.any(Function));
  expect(calls).not.toHaveBeenCalled();
});
it('cannot submit after another window changed the queue revision',async()=>{
  const {calls,port,approve}=await setup();
  await port.clearDraft?.((await port.load()).edit!.revision);
  await act(async()=>{approve(0);approve(1);});
  expect(calls).not.toHaveBeenCalled();
});

it('pauses while switched away, then uses the original session and matching receipt on return',async()=>{
  const {calls,restore,approve,view,View,original}=await setup();
  await act(async()=>approve(0));
  await act(async()=>view.rerender(<View session="other"/>));
  await act(async()=>original.decided(approvals[1],'approve_once',{status:'submitted',operationId:'late'}));
  expect(calls).not.toHaveBeenCalled();
  expect(restore).not.toHaveBeenCalled();
  await act(async()=>view.rerender(<View/>));
  expect(restore).not.toHaveBeenCalled();
  expect(calls).toHaveBeenCalledOnce();
  expect(calls.mock.calls[0][0]).toContain('/sessions/one/follow-up');
});

it('withdrawing before an approval response wins even while the storage write is pending',async()=>{
  const {calls,restore,approve,port}=await setup();
  const save=port.saveDraft;
  let finish!:()=>void;
  port.saveDraft=async(...args)=>{
    await new Promise<void>(r=>{finish=r;});
    return save(...args);
  };
  await act(async()=>approve(0));
  act(()=>fireEvent.click(screen.getByText('Withdraw from queue')));
  await act(async()=>approve(1));
  await act(async()=>finish());
  expect(calls).not.toHaveBeenCalled();
  expect(restore).toHaveBeenCalledOnce();
});

it('waits for the original turn and stays retractable after its last approval',async()=>{
  const {calls,restore,approve,view,View}=await setup('running');
  await act(async()=>{approve(0);approve(1);});
  expect(calls).not.toHaveBeenCalled();
  await act(async()=>fireEvent.click(screen.getByText('Withdraw from queue')));
  await act(async()=>view.rerender(<View turnState="completed"/>));
  expect(restore).toHaveBeenCalledOnce();
  expect(calls).not.toHaveBeenCalled();
});

it('restores an expired attachment as missing, without persisting its URL',async()=>{
  const {calls,port,restore,view,View}=await setup('running',true);
  expect((await port.load()).draft).not.toContain('secret-url');
  view.unmount();
  await act(async()=>{render(<View/>);});
  expect(restore).toHaveBeenCalledWith({text:'/execute',staged:[],missing:['file']},expect.any(Function));
  expect(calls).not.toHaveBeenCalled();
});

it('withdraws an unsent queue on disconnect without replaying it on reconnect',async()=>{
  const {calls,restore,approve,view,View}=await setup('running');
  await act(async()=>{approve(0);approve(1);});
  await act(async()=>view.rerender(<View connected={false}/>));
  await act(async()=>view.rerender(<View turnState="completed"/>));
  expect(restore).toHaveBeenCalledOnce();
  expect(calls).not.toHaveBeenCalled();
});

it.each(['approved','changed','denied'])('requires the exact successful plan operation for %s',async action=>{
  const {calls,restore,view,View}=await setup('completed',false,true);
  await act(async()=>view.rerender(<View approved={action!=='denied'} version={action==='changed'?2:1} turn={4}/>));
  if (action==='approved') {
    expect(calls).toHaveBeenCalledOnce();
    expect(calls.mock.calls[0][0]).toContain('parent=plan-id');
    expect(calls.mock.calls[0][0]).toContain('turn=4');
    expect(restore).not.toHaveBeenCalled();
  } else {
    expect(calls).not.toHaveBeenCalled();
    expect(restore).toHaveBeenCalledOnce();
  }
});

it('returns an expired queue to the original draft without sending when switching back',async()=>{
  const {view,View,restore,calls,port}=await setup('running');
  const {expires}=JSON.parse((await port.load()).draft);
  await act(async()=>view.rerender(<View session="other"/>));
  const now=vi.spyOn(Date,'now').mockReturnValue(expires+1);
  try {
    await act(async()=>view.rerender(<View/>));
    expect(restore).toHaveBeenCalledOnce();
    expect(calls).not.toHaveBeenCalled();
  } finally { now.mockRestore(); }
});

it('only checks the original receipt on restart after a lost response', async()=>{
  const {calls,port,approve,view,View,restore}=await setup();
  const request=JSON.parse((await port.load()).draft);
  calls.mockRejectedValueOnce(Error('response lost')).mockRejectedValueOnce(Error('offline'));
  await act(async()=>{approve(0);approve(1);});
  expect((await port.load()).edit?.revision).toMatch(/^sent-/);
  view.unmount();
  calls.mockResolvedValueOnce({operation_id:request.id,session_id:'one',status:'completed'});
  await act(async()=>{render(<View/>);});
  expect(calls.mock.calls.filter(([,init])=>init?.method==='POST')).toHaveLength(1);
  expect(calls.mock.calls.at(-1)?.[0]).toContain(request.id);
  expect((await port.load()).draft).toBe('');
  expect(restore).not.toHaveBeenCalled();
});
