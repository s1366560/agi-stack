import { cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { connectFrame } from './bridge';
import { skillsFrame, useSkillsPage } from './skillsPage';

afterEach(cleanup);

function fixture() {
  const open = vi.fn();
  const publishNotice = vi.fn();
  const withdrawNotice = vi.fn();
  const fetch = vi.fn().mockResolvedValue([]);
  const fetchWithHeaders = vi.fn().mockResolvedValue({data:[],headers:new Headers({
    'x-agistack-skills-scan':'{"invalid_frontmatter":1}', 'x-internal':'ignored',
  })});
  let changed!:()=>void;
  let workspaceGeneration = 1;
  const sdk = {
    pluginId:'agistack.skills-rules', execution:{id:'lease',generation:'a'},
    ui:{publishNotice,withdrawNotice,translate:(key:string)=>key},
    scope:{
      getSnapshot:()=>({workspaceGeneration}),
      subscribe:(cb:()=>void)=>{changed=cb;return ()=>{};},
    },
    routes:{fetch,fetchWithHeaders},
  } as unknown as PluginUiSdk;
  const view = {...sdk,ui:{...sdk.ui},execution:{...sdk.execution!, id:'new-view'}};
  renderHook(()=>useSkillsPage(sdk,open,()=>view));
  return {sdk,view,open,publishNotice,withdrawNotice,fetch,fetchWithHeaders,next:()=>{workspaceGeneration++; changed();}};
}

it('shares workspace protection with the new leased Skills view but keeps scan destinations private',async()=>{
  const {sdk,view,next,fetchWithHeaders,fetch}=fixture();
  const signal=new AbortController().signal;
  expect(skillsFrame(view,'views','other',signal)).toBeUndefined();
  expect(skillsFrame({...view,pluginId:'other.plugin'},'views','skills',signal)).toBeUndefined();
  const editor=skillsFrame(view,'views','skills',signal)!;
  const settings=skillsFrame(sdk,'settings','skills',signal)!;
  expect(editor.slot).toBe(false);
  const scan='{"workspace_token":"first"}';
  fetchWithHeaders.mockResolvedValueOnce({data:[],headers:new Headers({'x-agistack-skills-scan':scan})});
  await expect(editor.scan()).resolves.toEqual({data:[],scan});
  const create={method:'POST',body:JSON.stringify({operation:'create',workspace_token:'first'})};
  await expect(settings.routes.fetch('/skills',create)).rejects.toMatchObject({status:409});
  await editor.routes.fetch('/skills',create);
  next();
  await expect(editor.routes.fetch('/skills',create)).rejects.toMatchObject({status:409});
  expect(fetch).toHaveBeenCalledOnce();
});

it('keeps an unconfirmed write after its document closes, resolving only after both reads on the same page', async () => {
  const {sdk,open,publishNotice,withdrawNotice,fetch} = fixture();
  const lifecycle = new AbortController();
  const panel = skillsFrame(sdk,'slot','SkillsPanel',lifecycle.signal)!;
  let fail!:(e:Error)=>void;
  fetch.mockImplementationOnce(()=>new Promise((_,reject)=>{fail=reject;}));
  const writing = panel.routes.fetch('/skills/example',{method:'PUT',body:'{"enabled":false}',signal:lifecycle.signal});
  await waitFor(()=>expect(fetch).toHaveBeenCalledOnce());
  lifecycle.abort();
  expect(fetch.mock.calls[0][1].signal).toBeUndefined();
  const editor = skillsFrame({...sdk},'settings','skills',new AbortController().signal)!;
  const reading = editor.scan();
  fail(Error('unconfirmed'));
  await expect(writing).rejects.toThrow('unconfirmed');
  const warning = publishNotice.mock.calls[0][0];
  expect(warning.action.id).toBe('open_record');
  warning.action.run();
  expect(open).toHaveBeenCalledWith('section:agistack.skills-rules');
  expect(await reading).toEqual({data:[],scan:'{"invalid_frontmatter":1}'});
  expect(withdrawNotice).not.toHaveBeenCalled();
  await editor.routes.fetch('/rules',{method:'GET'});
  expect(withdrawNotice).toHaveBeenCalledWith('skills-workspace','resolved');
});

it('uses a fixed action for the skills warning, drops it on workspace change and ignores stale receipts',async()=>{
  const {sdk,publishNotice,withdrawNotice,open,next} = fixture();
  const frame = skillsFrame(sdk,'settings','skills',new AbortController().signal)!;
  const guest = vi.fn();
  expect(frame.publish({id:'skills-workspace',title:'Refresh',action:{id:'open_record',label:'Show',run:guest}})).toBe(true);
  publishNotice.mock.calls[0][0].action.run();
  expect(open).toHaveBeenCalledOnce();
  expect(guest).not.toHaveBeenCalled();
  next();
  expect(withdrawNotice).toHaveBeenCalledWith('skills-workspace','removed');
  const writing = frame.write(async()=>{throw Error('late');});
  await Promise.resolve();
  next();
  await expect(writing).rejects.toThrow('late');
  expect(publishNotice).toHaveBeenCalledOnce();
});

it('permits workspace rescan only in the leased resource slot after a user gesture',async()=>{
  const {sdk} = fixture();
  const rescan = vi.fn();
  const countWorkflows = vi.fn().mockResolvedValue(4);
  for (const [slot,gesture] of [['other',true],['workspace.resources',false],['workspace.resources',true]] as const) {
    const send = vi.fn();
    const lifecycle = new AbortController();
    const port = {close:vi.fn()} as unknown as MessagePort;
    connectFrame({sdk,surface:'slot',slot,name:'SkillsPanel',gesture:()=>gesture,props:()=>({rescan,countWorkflows}),
      send,fail:vi.fn(),width:vi.fn()},port,lifecycle.signal);
    for (const method of ['rescan','countWorkflows']) {
      port.onmessage!(new MessageEvent('message',{data:{id:1,method,args:['ignored']}}));
    }
    await waitFor(()=>expect(send).toHaveBeenCalledTimes(2));
    if (slot === 'workspace.resources') expect(send).toHaveBeenCalledWith({id:1,result:4});
    lifecycle.abort();
  }
  expect(rescan.mock.calls).toEqual([[]]);
  expect(countWorkflows.mock.calls).toEqual([[],[]]);
});

it('shares the active scan when the editor restores while workspace scope is being published', async () => {
  const {sdk,fetchWithHeaders} = fixture();
  const page = skillsFrame(sdk,'settings','skills',new AbortController().signal)!;
  const results = await Promise.all([page.scan(),page.scan()]);
  expect(results[1]).toEqual(results[0]);
  expect(fetchWithHeaders).toHaveBeenCalledOnce();
  await page.scan();
  expect(fetchWithHeaders).toHaveBeenCalledTimes(2);
});

it('never serves a pre-edit scan to a reopened skills editor after a write', async () => {
  const {sdk,fetchWithHeaders} = fixture();
  const page = skillsFrame(sdk,'settings','skills',new AbortController().signal)!;
  let finish!:(result:unknown)=>void;
  fetchWithHeaders.mockImplementationOnce(()=>new Promise(resolve=>{finish=resolve;}));
  const before = page.scan();
  await page.write(async()=>true);
  await expect(page.scan()).resolves.toMatchObject({data:[]});
  expect(fetchWithHeaders).toHaveBeenCalledTimes(2);
  finish({data:[{name:'previous'}],headers:new Headers()});
  await expect(before).rejects.toMatchObject({name:'AbortError'});
});

it('lets a new workspace scan immediately without exposing the previous delayed response', async () => {
  const {sdk,fetchWithHeaders,next} = fixture();
  const page = skillsFrame(sdk,'settings','skills',new AbortController().signal)!;
  let finish!:(result:unknown)=>void;
  fetchWithHeaders.mockImplementationOnce(()=>new Promise(resolve=>{finish=resolve;}));
  const stale = page.scan();
  const concurrent = page.scan();
  expect(fetchWithHeaders).toHaveBeenCalledOnce();
  next();
  await expect(page.scan()).resolves.toMatchObject({data:[]});
  expect(fetchWithHeaders.mock.calls[0][1].signal.aborted).toBe(true);
  finish({data:[{name:'previous'}],headers:new Headers()});
  await expect(stale).rejects.toMatchObject({name:'AbortError'});
  await expect(concurrent).rejects.toMatchObject({name:'AbortError'});
  const run = vi.fn();
  const old = page.write(run);
  next();
  await expect(old).rejects.toThrow('Workspace changed');
  expect(run).not.toHaveBeenCalled();
});

it('binds an older editor create to its own completed scan and never upgrades an old edit into a create', async () => {
  const {sdk,fetch,fetchWithHeaders,next} = fixture();
  const page = skillsFrame(sdk,'settings','skills',new AbortController().signal)!;
  const create = {method:'POST',body:JSON.stringify({name:'demo',content:'draft'})};
  await page.scan();
  await expect(page.routes.fetch('/skills',create)).rejects.toMatchObject({status:409});
  expect(fetch).not.toHaveBeenCalled();
  fetchWithHeaders.mockResolvedValue({data:[],headers:new Headers({
    'x-agistack-skills-scan':JSON.stringify({workspace_token:'root-a'}),
  })});
  await page.scan();
  await page.routes.fetch('/skills',create);
  expect(JSON.parse(fetch.mock.calls[0][1].body)).toEqual({
    operation:'create',name:'demo',markdown:'draft',workspace_token:'root-a',
  });
  const edit = {method:'POST',body:JSON.stringify({name:'demo',content:'draft',expected_revision:1})};
  await expect(page.routes.fetch('/skills',edit)).rejects.toMatchObject({status:409});
  next();
  await expect(page.routes.fetch('/skills',create)).rejects.toMatchObject({status:409});
  expect(fetch).toHaveBeenCalledTimes(1);
});
