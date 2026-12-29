import { afterEach, expect, it, vi } from 'vitest';
import { createPluginUiSdk, disposePluginUiSdk } from '@/host/PluginUiSdk';
import { MemoryReview } from './memoryReview';

const memory = 'agistack.memory-graph', audit = 'agistack.observability';
function pair() {
  let sessionId = 's 1';
  const active = [memory, audit, 'agistack.agent-runtime','agistack.llm-router'];
  const navigate = vi.fn();
  const principal = { tenant_id:'t', user_id:'u', auth_method:'jwt', email:'', role:'member',
    permissions:['agistack.agent-runtime:read','agistack.llm-router:read',memory+':read',memory+':write'] };
  const review = new MemoryReview();
  const opts = { getActivePlugins:()=>active, getPrincipal:()=>principal, navigate, notify:vi.fn(), memoryReview:review,
    sources:{ session:{ getSnapshot:()=>({sessionId,projections:undefined,teamTasks:undefined}),
      subscribe:()=>()=>{},getWorkspaceSummary:()=>undefined } } };
  return { navigate, active, principal, review, change:(id:string)=>{sessionId=id;},
    page:createPluginUiSdk(memory,opts), observer:createPluginUiSdk(audit,opts) };
}

afterEach(()=>vi.unstubAllGlobals());

it('opens memory review from audit without posting, follows one receipt and restores the original filter', async()=>{
  const {page,observer,navigate,change}=pair();
  const args={sessionId:'s 1',filter:'model_route'};
  let done!:(r:Response)=>void;
  const fetch=vi.fn(async (url:string)=>url.endsWith('/status')
    ? Response.json({llm_intelligence:true,model:'model-A',provider:'demo',base_url:'private'})
    : new Promise<Response>(resolve=>{done=resolve;}));
  vi.stubGlobal('fetch',fetch);
  await observer.commands.execute('memory.review', args);
  expect(navigate).toHaveBeenCalledWith(memory+':memory');
  expect(fetch).not.toHaveBeenCalled();
  expect(observer.commands.available('memory.submit')).toBe(false);
  expect(page.scope.getSnapshot().memoryReview?.reviewing).toBe(true);
  const model=await page.commands.execute('memory.model',args);
  expect(model).toEqual({model:'model-A',provider:'demo'});
  const submit=()=>page.commands.execute('memory.submit',{...args, model});
  const request=submit();
  await expect(submit()).rejects.toThrow();
  await vi.waitFor(()=>expect(done).toBeDefined());
  await page.commands.execute('memory.audit',args);
  expect(navigate).toHaveBeenLastCalledWith(audit+':observability');
  expect(observer.scope.getSnapshot().memoryReview).toMatchObject({phase:'pending',filter:'model_route'});
  change('s2');
  expect(observer.scope.getSnapshot().memoryReview?.phase).toBe('idle');
  await expect(observer.commands.execute('memory.review',args)).rejects.toThrow();
  done(Response.json({session_id:'s 1',skipped:false,memories_saved:1,graph_edges_upserted:2,latency_ms:40,rationale:'private'}));
  await request;
  change('s 1');
  const state=observer.scope.getSnapshot().memoryReview;
  expect(state).toMatchObject({phase:'done',memories:1,edges:2});
  expect(JSON.stringify(state)).not.toContain('private');
  expect(fetch.mock.calls.filter(([url])=>url.includes('/distill/'))).toHaveLength(1);
});

it('rechecks the active model, permissions and plugin before writing and fences ambiguous responses', async()=>{
  const {page,observer,active,principal}=pair();
  const fetch=vi.fn(async (url:string)=>url.endsWith('/status') ?
    Response.json({llm_intelligence:true,model:'current',provider:'demo'}) : Response.json({session_id:'other'}));
  vi.stubGlobal('fetch',fetch);
  const submit=(model='current')=>page.commands.execute('memory.submit',{sessionId:'s 1',model:{model,provider:'demo'}});
  await expect(submit('old')).rejects.toThrow();
  expect(fetch.mock.calls.filter(([url])=>url.includes('/distill/'))).toHaveLength(0);
  await expect(submit()).rejects.toThrow();
  expect(observer.scope.getSnapshot().memoryReview?.phase).toBe('uncertain');
  await expect(submit()).rejects.toThrow();
  expect(fetch.mock.calls.filter(([url])=>url.includes('/distill/'))).toHaveLength(1);
  principal.permissions.pop();
  expect(observer.commands.available('memory.review')).toBe(false);
  expect(observer.scope.getSnapshot().memoryReview?.phase).toBe('idle');
  active.shift();
  expect(observer.commands.available('capabilities.status')).toBe(true);
  disposePluginUiSdk(page);
  await expect(submit()).rejects.toThrow();
});

it('requires an authorized destination and keeps the audit readable independently',async()=>{
  const {review,page,observer,navigate}=pair();
  review.update([audit+':observability']);
  expect(observer.commands.available('memory.review')).toBe(false);
  expect(observer.commands.available('capabilities.status')).toBe(true);
  await expect(observer.commands.execute('memory.review',{sessionId:'s 1'})).rejects.toThrow();
  review.update([memory+':memory']);
  expect(page.commands.available('memory.model')).toBe(true);
  expect(page.commands.available('memory.audit')).toBe(false);
  expect(navigate).not.toHaveBeenCalled();
});
