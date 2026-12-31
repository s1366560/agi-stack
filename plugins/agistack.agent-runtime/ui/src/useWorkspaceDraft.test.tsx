import { act, cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { LocalRecovery, RecoveryStore } from '@agistack/plugin-ui-sdk';
import type { AgentPorts } from './ports';
import { RecoveryProvider } from './recovery';
import { useWorkspaceDraft, type LocalSession } from './useWorkspaceDraft';
import { useSessionStore } from './sessionStore';

const selection = (path = 'project') => ({
  workspace_id:path, revision:1, folders:[{path,source_root:path,branch:null,head:null}],
});
const workspace = {
  draft: selection, prepare: vi.fn(), files: async () => [], reload:async()=>{}, ensureRoot:async()=>null,
} satisfies AgentPorts['workspace'];
const original:LocalSession = {
  id:'sess-' + crypto.randomUUID(), selection:selection(), preset:'reviewer', mode:'plan', prepared:selection(),
};

function storage(initial = JSON.stringify(original)) {
  let value:LocalRecovery = {draft:initial, operations:[{id:'receipt',kind:'send'}]};
  const save = vi.fn<RecoveryStore['saveDraft']>(async (draft,edit,expected)=>{
    if ((value.edit?.revision ?? '') !== expected) throw Error('conflict');
    value = {...value, draft, edit};
  });
  const load = vi.fn(async () => value);
  const index:RecoveryStore = {
    load, saveDraft:save, clearDraft:async()=>{}, forget:async()=>false, remember:async()=>false, onForget:()=>()=>{},
  };
  const resolve = (id:string) => id === 'draft/workspace' ? index : {
    ...index, load:async()=>({draft:id===original.id?'body':'',operations:[]}), saveDraft:vi.fn(),
  };
  const mount = () => renderHook(() => useWorkspaceDraft(workspace,1), {
    wrapper: ({children}) => <RecoveryProvider value={resolve}>{children}</RecoveryProvider>,
  });
  return {mount, load, save, latest:()=>value};
}

afterEach(() => { cleanup(); useSessionStore.getState().reset(); vi.clearAllMocks(); });

it('restores an old prepared draft, serializes creation before an outstanding read and keeps the receipt', async () => {
  const {mount,load,save,latest} = storage();
  let finish!: (value:LocalRecovery)=>void;
  load.mockReturnValueOnce(new Promise(resolve=>{ finish=resolve; }));
  const {result} = mount();
  const saved = result.current.restore(()=>false);
  const fresh = result.current.start('project');
  await waitFor(()=>expect(load).toHaveBeenCalled());
  expect(save).not.toHaveBeenCalled();
  await act(async()=>{ finish(latest()); await Promise.all([fresh,saved]); });
  const next = result.current.session!;
  expect(next.id).not.toBe(original.id);
  expect(result.current.drafts).toEqual([original,next]);
  expect(latest().operations).toEqual([{id:'receipt',kind:'send'}]);
  expect(save.mock.calls[0][2]).toBe('');
  const reopened = mount();
  await act(async()=>{ await reopened.result.current.restore(()=>false); });
  await act(async()=>{ await reopened.result.current.start(undefined,undefined,original.id); });
  expect(reopened.result.current.session).toEqual(original);
  expect(workspace.prepare).not.toHaveBeenCalled();
});

it('merges two windows by draft id and removes only the completed reference', async () => {
  const {mount} = storage('');
  const a = mount().result, b = mount().result;
  await act(async()=>{ await Promise.all([a.current.restore(()=>false),b.current.restore(()=>false)]); });
  await act(async()=>{ await Promise.all([a.current.start('one'),b.current.start('two')]); });
  const one = a.current.session!, two = b.current.session!;
  expect(one.id).not.toEqual(two.id);
  const third = mount().result;
  await act(async()=>{ await third.current.restore(()=>false); });
  expect(third.current.drafts).toEqual(expect.arrayContaining([one,two]));
  await act(async()=>{ await a.current.finish(one.id); });
  const fourth = mount().result;
  await act(async()=>{ await fourth.current.restore(()=>false); });
  expect(fourth.current.drafts).toEqual([two]);
});

it('keeps the original visible on a failed or oversized write', async () => {
  const {mount,save} = storage();
  const {result} = mount();
  await act(async()=>{await result.current.restore(()=>false);});
  save.mockRejectedValueOnce(Error('unavailable'));
  await act(async()=>{await result.current.start('other');});
  expect(result.current.session).toEqual(original);
  expect(result.current.writeFailed).toBe(true);
  const before = save.mock.calls.length;
  await act(async()=>{await result.current.start('a'.repeat(262145));});
  expect(save).toHaveBeenCalledTimes(before);
  expect(result.current.session).toEqual(original);
  expect(result.current.drafts).toEqual([original]);
});

it('skips a pending index write after its account resets', async () => {
  const {mount,load,save,latest} = storage();
  let finish!: (value:LocalRecovery)=>void;
  load.mockReturnValueOnce(new Promise(resolve=>{ finish=resolve; }));
  const {result} = mount();
  const fresh = result.current.start('other');
  await waitFor(()=>expect(load).toHaveBeenCalled());
  act(()=>useSessionStore.getState().reset());
  await act(async()=>{finish(latest()); await fresh;});
  expect(save).not.toHaveBeenCalled();
  expect(result.current.session).toBeNull();
});

it('does not overwrite changes to the same draft from a second window', async () => {
  const {mount} = storage();
  const a = mount().result, b = mount().result;
  await act(async()=>{await Promise.all([a.current.restore(()=>false),b.current.restore(()=>false)]);});
  await act(async()=>{a.current.edit({preset:'new'});});
  await act(async()=>{b.current.edit({preset:'stale'});});
  expect(b.current.writeFailed).toBe(true);
  const reopened = mount().result;
  await act(async()=>{await reopened.current.restore(()=>false);});
  expect(reopened.current.session?.preset).toBe('new');
});

it('allows retrying a failed edit without silently switching drafts', async () => {
  const {mount,save} = storage();
  const {result} = mount();
  await act(async()=>{await result.current.restore(()=>false);});
  save.mockRejectedValueOnce(Error('unavailable'));
  await act(async()=>{result.current.edit({preset:'next'});});
  expect(result.current.writeFailed).toBe(true);
  await act(async()=>{result.current.edit({preset:'retry'});});
  expect(result.current.writeFailed).toBe(false);
  const reopened = mount().result;
  await act(async()=>{await reopened.current.restore(()=>false);});
  expect(reopened.current.session?.preset).toBe('retry');
});

it('reuses an empty default draft only for the same workspace and keeps explicit starts separate', async () => {
  const {mount} = storage('');
  const {result} = mount();
  await act(async()=>{await result.current.start();});
  const first = result.current.session!;
  await act(async()=>{await result.current.start();});
  expect(result.current.session?.id).toBe(first.id);
  await act(async()=>{await result.current.start('project');});
  expect(result.current.session?.id).not.toBe(first.id);
  await act(async()=>{await result.current.start();});
  expect(result.current.session?.id).toBe(first.id);
});
