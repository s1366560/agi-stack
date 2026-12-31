import { act, renderHook, waitFor } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { useChanges } from './useChanges';

it('waits for a workspace snapshot and retries only a conflicted read, never a revert', async () => {
  const conflict = Object.assign(new Error('Workspace busy'), { status: 409 });
  const fetch = vi.fn().mockRejectedValueOnce(conflict)
    .mockResolvedValueOnce([{ can_revert:true, path: 'lib.rs', revision: 2, file_version: 'v2' }])
    .mockRejectedValueOnce(conflict)
    .mockResolvedValueOnce([{ can_revert:true, path: 'lib.rs', revision: 2, file_version: 'v3' }]);
  const host = createTestUiSdk('agistack.deliverables', { fetch });
  const { result, unmount } = renderHook(() => useChanges(host.sdk));
  expect(result.current.inspection).toBe('unavailable');
  expect(fetch).not.toHaveBeenCalled();
  await act(async () => host.setScope({ workspaceRevision: 2, folderCount: 1 }));
  await waitFor(() => expect(result.current.inspection).toBe('ready'));
  await act(async () => {
    await expect(result.current.revert(result.current.changes[0])).rejects.toThrow('Workspace busy');
  });
  expect(fetch.mock.calls.map(([path]) => path)).toEqual(['/changes', '/changes', '/revert', '/changes']);
  unmount();
});

it('rejects stale reviews after a workspace switch and preserves exact reviewed file identity', async () => {
  const requests: unknown[] = [];
  const entry = { path: 'README.md', folder_root: '/repo', revision: 3, file_version: 'token-1' };
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path === '/changes') return [{...entry,can_revert:true}];
    requests.push(JSON.parse(String(init?.body)));
    return { path: entry.path, reverted: true };
  });
  const host = createTestUiSdk('agistack.deliverables', { scope: { workspaceRevision: 3 }, fetch });
  const { result, unmount } = renderHook(() => useChanges(host.sdk));
  await waitFor(() => expect(result.current.changes).toHaveLength(1));
  const file = result.current.changes[0];
  const revert = result.current.revert;
  await act(async () => { await revert(file); });
  expect(requests).toEqual([entry]);
  await act(async () => host.setScope({ workspaceRevision: 4 }));
  await act(async () => {
    await expect(revert(file)).rejects.toThrow(/Workspace changed/);
    await expect(result.current.revert(file)).rejects.toThrow(/Workspace changed/);
  });
  expect(result.current.inspection).toBe('failed');
  expect(result.current.changes).toEqual([]);
  expect(requests).toEqual([entry]);
  unmount();
});

it('refreshes a conflicted file without resubmitting the old version and rejects mismatched receipts', async () => {
  const entry = { can_revert:true, path:'report.md', folder_root:'/work', revision:3, file_version:'v1' };
  const fetch = vi.fn()
    .mockResolvedValueOnce([entry])
    .mockRejectedValueOnce(Object.assign(Error('changed'), {status:409}))
    .mockResolvedValueOnce([{...entry,file_version:'v2'}])
    .mockResolvedValueOnce({reverted:true,path:'other.md'});
  const {sdk} = createTestUiSdk('agistack.deliverables',{scope:{workspaceRevision:3}, fetch});
  const {result} = renderHook(() => useChanges(sdk));
  await waitFor(() => expect(result.current.changes.length).toBe(1));
  const original = result.current.changes[0];
  const before = result.current.revert;
  await act(async () => { await expect(before(result.current.changes[0])).rejects.toThrow('changed'); });
  expect(result.current.changes[0].file_version).toBe('v2');
  expect(result.current.failure).toBe('changed');
  await act(async () => { await expect(before(original)).rejects.toThrow(); });
  expect(fetch.mock.calls.map(([url]) => url)).toEqual(['/changes','/revert','/changes']);
  await act(async () => { await expect(result.current.revert(result.current.changes[0])).rejects.toThrow(); });
  expect(result.current.failure).toBe('revert');
  expect(fetch.mock.calls.filter(([url]) => url === '/revert')).toHaveLength(2);
});

it('discards the last selected path on session change even when another session has identical names',async()=>{
  const rows=['first.md','second.md'].map(path=>({path,revision:3,file_version:path}));
  const fetch=vi.fn(async()=>rows);
  const {sdk,setScope}=createTestUiSdk('agistack.deliverables',{scope:{sessionId:'a',workspaceRevision:3},fetch});
  const {result}=renderHook(()=>useChanges(sdk));
  await waitFor(()=>expect(result.current.changes.length).toBe(2));
  act(()=>result.current.setSelectedKey(JSON.stringify([null,'second.md'])));
  expect(result.current.selectedKey).toBe(JSON.stringify([null,'second.md']));
  await act(async()=>setScope({sessionId:'b'}));
  expect(result.current.selectedKey).toBe(JSON.stringify([null,'first.md']));
});

it('checks ownership before posting a revert and stops on a lost or denied claim',async()=>{
  const version='c'.repeat(64);
  const execute=vi.fn().mockResolvedValue(false);
  const fetch=vi.fn(async (_path:string)=>[{can_revert:true,path:'a.txt',file_version:version,revision:3}]);
  const {sdk}=createTestUiSdk('agistack.deliverables',{scope:{workspaceRevision:3,
    fileReview:{epoch:'current',version,action:'select',writable:true}},fetch,
    commands:{available:()=>true,execute}});
  const {result}=renderHook(()=>useChanges(sdk));
  await waitFor(()=>expect(result.current.changes.length).toBe(1));
  await act(async()=>{await expect(result.current.revert(result.current.changes[0])).rejects.toThrow();});
  expect(execute).toHaveBeenCalledWith('file.review',{epoch:'current',version,action:'begin'});
  expect(fetch.mock.calls.some(([path])=>path==='/revert')).toBe(false);
  expect(result.current.busyKey).toBeNull();
});

it('refuses stale, malformed or duplicate file identities before offering a revert', async () => {
  const item = {path:'report.md', folder_root:'/docs', revision:4, file_version:'v4', can_revert:true};
  const fetch = vi.fn().mockResolvedValueOnce([{...item, revision:3}])
    .mockResolvedValueOnce([item,item]).mockResolvedValueOnce({}).mockResolvedValueOnce([item]);
  const host = createTestUiSdk('agistack.deliverables',{scope:{workspaceRevision:4},fetch});
  const {result,unmount} = renderHook(()=>useChanges(host.sdk));
  await waitFor(()=>expect(result.current.inspection).toBe('failed'));
  for (const state of ['failed','failed','ready']) {
    expect(result.current.changes).toHaveLength(0);
    await act(async()=>result.current.load());
    expect(result.current.inspection).toBe(state);
  }
  expect(result.current.changes).toEqual([item]);
  unmount();
});
