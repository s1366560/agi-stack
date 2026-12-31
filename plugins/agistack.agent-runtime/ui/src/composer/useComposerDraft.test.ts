import { act, cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { DraftEdit, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { useSessionStore } from '../sessionStore';
import { useComposerDraft } from './useComposerDraft';

const saved = vi.hoisted(() => new Map<string, string>());
const edits = vi.hoisted(() => new Map<string, DraftEdit>());
vi.mock('../recovery', () => ({
  useRecoveryStore: (key: string) => ({
    load: async () => ({ draft: saved.get(key) ?? '',edit:edits.get(key) }),
    saveDraft: async (draft: string, edit?:DraftEdit, expected?:string) => {
      if (expected !== undefined && (edits.get(key)?.revision ?? '') !== expected) throw Error('conflict');
      if (edit && (draft || edit.attachmentIds?.length)) edits.set(key,edit);
      else edits.delete(key);
      saved.set(key, draft);
    },
    clearDraft:async (rev:string)=>{
      if ((edits.get(key)?.revision ?? '')!==rev) return;
      saved.delete(key);
      edits.delete(key);
    },
  }),
}));

const files = (...names: string[]) => names.map(name => new File(['hello'], name)) as unknown as FileList;
function setup() {
  const fetch = vi.fn(async (path: string, init: RequestInit) => {
    const { session_id, filename } = JSON.parse(String(init.body));
    expect(path).toBe('/sessions/' + session_id + '/attachments');
    return { session_id, filename, id: 'remote-' + filename };
  });
  const routes = { fetch } as unknown as PluginUiSdk['routes'];
  const view = renderHook(({ sid, key }: { sid: string | null; key?: string }) =>
    useComposerDraft(sid, routes, 'en', key), { initialProps: { sid: null as string | null, key: 'pending' } });
  return { ...view, fetch };
}

afterEach(() => {
  cleanup();
  saved.clear();
  edits.clear();
  useSessionStore.getState().reset();
  vi.restoreAllMocks();
});

it('does not consume identical text typed again while a queue snapshot is being saved', async()=>{
  const {result}=setup();
  act(()=>result.current.setDraft('same'));
  const before=result.current;
  act(()=>{result.current.setDraft('');result.current.setDraft('same');});
  act(()=>{expect(before.takeDraft({text:'same',staged:[]})).toBeNull();});
  expect(result.current.text).toBe('same');
  expect(saved.get('pending')).toBe('same');
});

it('keeps a newer window draft and selection after a stale upload completes',async()=>{
  const {result,fetch,rerender}=setup();
  rerender({sid:'pending',key:'pending'});
  act(()=>result.current.setDraft('old text'));
  let complete!:(value:{session_id:string;filename:string;id:string})=>void;
  fetch.mockImplementationOnce(()=>new Promise(r=>{complete=r;}));
  let task!: Promise<void>;
  act(()=>{task=result.current.attachFiles(files('x'));});
  await waitFor(()=>expect(fetch).toHaveBeenCalledOnce());
  saved.set('pending','other window');
  edits.set('pending',{revision:'newer',selection:[1,3]});
  await act(async()=>{
    result.current.saveSelection(0,2,true);
    complete({session_id:'pending',filename:'x',id:'uploaded'});
    await task;
  });
  expect(result.current.staged[0].id).toBe('uploaded');
  expect(saved.get('pending')).toBe('other window');
  expect(edits.get('pending')).toEqual({revision:'newer',selection:[1,3]});
  expect(result.current.error).toBeTruthy();
});

it('preserves versioned writes through clear, retype, copy cancellation and a late send',async()=>{
  const {result}=setup();
  act(()=>result.current.setDraft('old'));
  act(()=>result.current.setDraft(''));
  act(()=>result.current.setDraft('same'));
  act(()=>result.current.editCopy('historic'));
  expect(saved.get('copy:pending')).toBe('historic');
  act(()=>result.current.cancelCopy());
  await act(()=>result.current.send(async()=>{
    result.current.setDraft('');
    result.current.setDraft('same');
    result.current.saveSelection(1,3,true);
    return true;
  },vi.fn()));
  expect(result.current.text).toBe('same');
  expect(saved.get('pending')).toBe('same');
  expect(edits.get('pending')?.selection).toEqual([1,3]);
  expect(saved.get('copy:pending')).toBeUndefined();
});

describe('new conversation draft', () => {
  it('keeps missing attachments on picker cancellation and replaces just the selected one', async () => {
    edits.set('pending',{revision:'previous',attachmentIds:['local-first','local-second']});
    saved.set('pending','saved input');
    const {result,fetch} = setup();
    await waitFor(()=>expect(result.current.missing).toHaveLength(2));
    await act(()=>result.current.attachFiles(null,'local-first'));
    expect(result.current.missing).toHaveLength(2);
    await act(()=>result.current.attachFiles(files('replacement.txt'),'local-second'));
    expect(result.current.missing).toEqual(['local-first']);
    const file = result.current.staged[0];
    expect(file.filename).toBe('replacement.txt');
    expect(edits.get('pending')?.attachmentIds).toEqual([file.id,'local-first']);
    expect(saved.get('pending')).toBe('saved input');
    expect(fetch).not.toHaveBeenCalled();
  });

  it('recovers text before creation and sends staged files only under the reserved session ID', async () => {
    saved.set('pending', 'draft text');
    const { result, fetch, rerender } = setup();
    await waitFor(() => expect(result.current.text).toBe('draft text'));
    await act(() => result.current.attachFiles(files('hello.txt')));
    expect(fetch).not.toHaveBeenCalled();
    const ids = result.current.staged.map(item => item.id);
    expect(ids[0]).toMatch(/^local-/);
    await expect(result.current.uploadStaged('other', ids)).rejects.toThrow();
    expect(fetch).not.toHaveBeenCalled();
    const accepted = vi.fn();
    await act(() => result.current.send(async () => {
      useSessionStore.getState().setActiveSession('pending');
      expect(await result.current.uploadStaged('pending', ids)).toEqual(['remote-hello.txt']);
      return true;
    }, accepted));
    rerender({ sid: 'pending', key: 'pending' });
    expect(result.current.staged).toEqual([]);
    expect(result.current.text).toBe('');
    expect(accepted).toHaveBeenCalledOnce();
    expect(useSessionStore.getState().attachmentsBySession.pending[0].filename).toBe('hello.txt');
  });

  it('keeps completed uploads, retries only the interrupted file and preserves a newer edit', async () => {
    const { result, fetch, rerender } = setup();
    await act(() => result.current.attachFiles(files('a', 'b')));
    act(() => result.current.setDraft('first'));
    fetch.mockResolvedValueOnce({ session_id: 'pending', id: 'remote-a', filename: 'a' })
      .mockRejectedValueOnce(new Error('offline'));
    const submit = async () => {
      await result.current.uploadStaged('pending', result.current.staged.map(file => file.id));
      return true;
    };
    await act(() => result.current.send(submit, vi.fn()));
    rerender({ sid: 'pending', key: 'pending' });
    expect(result.current.staged.map(a => a.id)).toEqual(['remote-a', expect.stringMatching(/^local-/)]);
    expect(result.current.text).toBe('first');
    expect(result.current.error).toMatch(/upload failed/i);
    await act(() => result.current.send(async () => {
      result.current.setDraft('second');
      return submit();
    }, vi.fn()));
    expect(fetch).toHaveBeenCalledTimes(3);
    expect(result.current.error).toBeNull();
    expect(result.current.staged).toEqual([]);
    expect(result.current.text).toBe('second');
  });

  it('isolates pending attachments across drafts and rejects removal before upload', async () => {
    const { result, fetch, rerender } = setup();
    await act(() => result.current.attachFiles(files('removed.txt')));
    const id = result.current.staged[0].id;
    rerender({ sid: null, key: 'another' });
    expect(result.current.staged).toEqual([]);
    rerender({ sid: null, key: 'pending' });
    act(() => result.current.removeAttachment(id));
    await expect(result.current.uploadStaged('pending', [id])).rejects.toThrow();
    expect(fetch).not.toHaveBeenCalled();
  });
});

it('keeps the live attachment list through removals, concurrent pastes and failed files', async () => {
  const { result, fetch, rerender } = setup();
  rerender({sid:'pending',key:'pending'});
  await act(() => result.current.attachFiles(files('a')));
  let reject!: (error:Error)=>void;
  fetch.mockImplementationOnce(() => new Promise((_,fail) => {reject=fail;}));
  let batch!: Promise<void>;
  act(() => { batch = result.current.attachFiles(files('b','d')); });
  await waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));
  await act(async () => {
    result.current.removeAttachment('remote-a');
    const later = result.current.attachFiles(files('c'));
    reject(Error('offline'));
    await Promise.all([batch,later]);
  });
  expect(result.current.failed.length).toBe(1);
  expect(result.current.staged.map(a=>a.filename)).toEqual(['b','d','c']);
  await act(() => result.current.retryAttachment(result.current.failed[0]));
  expect(result.current.staged.map(a=>a.id)).toEqual(['remote-b','remote-d','remote-c']);
  expect(fetch).toHaveBeenCalledTimes(5);
});

it('edits a history copy independently of the current message and attachment', async () => {
  const {result,rerender} = setup();
  rerender({sid:'pending',key:'pending'});
  act(()=>result.current.setDraft('new'));
  await act(()=>result.current.attachFiles(files('new.jpg')));
  act(()=>result.current.editCopy('old',['gone']));
  expect(result.current.missing).toEqual(['gone']);
  expect(result.current.staged).toEqual([]);
  act(()=>result.current.cancelCopy());
  expect(result.current.text).toBe('new');
  expect(result.current.staged[0].filename).toBe('new.jpg');
});
