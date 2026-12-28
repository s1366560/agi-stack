import '@testing-library/jest-dom/vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { ChangesDeliverablesPanel } from './ChangesDeliverablesPanel';
import { ChangesReviewTab } from './ChangesReviewTab';
import { DeliverablesProvider } from './provider';

afterEach(cleanup);

it('keeps session deliverables available without a workspace, then follows workspace activation and removal', async () => {
  const fetch = vi.fn(async (path: string) => {
    if (path === '/changes?session_id=s1') return [{ path: 'src/lib.rs', diff: '+line' }];
    return [{ id: 'draft', title: 'Draft', content: 'Work in progress', kind: 'text', path: null },
      { id: 'report', title: 'Findings', content: 'Task complete', kind: 'text', path: null }];
  });
  const { sdk, setScope } = createTestUiSdk('agistack.deliverables', { scope: { sessionId: 's1' }, fetch });
  const host = { onNotify: vi.fn(), onOpenFile: vi.fn() };
  render(<DeliverablesProvider sdk={sdk}><ChangesReviewTab sdk={sdk} host={host} revision={1}/></DeliverablesProvider>);
  fireEvent.click(await screen.findByText('rightbar.changes.deliverables'));
  expect(screen.getByText('rightbar.changes.workspaceRequired')).toBeInTheDocument();
  expect(screen.queryByText('rightbar.changes.clean')).toBeNull();
  expect(fetch.mock.calls.some(([url]) => url.startsWith('/changes'))).toBe(false);
  expect(screen.getAllByTitle(/Draft|Findings/).map(el => el.textContent)).toEqual(['Findings', 'Draft']);
  fireEvent.click(screen.getByText('Findings'));
  expect(screen.getByText('Task complete')).toBeInTheDocument();
  expect(host.onOpenFile).not.toHaveBeenCalled();

  await act(async () => setScope({ folderCount: 1, workspaceRevision: 1 }));
  expect(await screen.findByText('+line')).toBeInTheDocument();
  expect(screen.queryByTitle('timeline.openFile')).toBeNull();
  await act(async () => setScope({ folderCount: 0, workspaceRevision: undefined }));
  expect(screen.queryByText('+line')).toBeNull();
  expect(screen.getByTitle('Findings')).toBeInTheDocument();
  expect(screen.getByText('rightbar.changes.workspaceRequired')).toBeInTheDocument();
});

it('only reports a clean working tree after a successful inspection and offers retry after failures', async () => {
  let fail!: (error: Error) => void;
  const fetch = vi.fn().mockImplementationOnce(() => new Promise((_, reject) => { fail = reject; }))
    .mockResolvedValueOnce([]);
  const { sdk } = createTestUiSdk('agistack.deliverables', { scope: { folderCount: 1 }, fetch });
  render(<ChangesReviewTab sdk={sdk} host={{ onNotify: vi.fn(), onOpenFile: vi.fn() }} revision={1}/>);
  expect(screen.getByRole('status')).toHaveTextContent('common.loading');
  expect(screen.queryByText('rightbar.changes.clean')).toBeNull();
  await act(async () => fail(new Error('503 workspace unavailable')));
  expect(screen.getByRole('alert')).toHaveTextContent('rightbar.changes.failed');
  expect(screen.queryByText('rightbar.changes.clean')).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: 'rightbar.changes.retry' }));
  expect(await screen.findByText('rightbar.changes.clean')).toBeInTheDocument();
  expect(fetch).toHaveBeenCalledTimes(2);
});

it('requires ConfirmDialog approval before reverting a file and renders markdown deliverables', async () => {
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path.startsWith('/revert') && init?.method === 'POST') return { path: 'src/app.ts', reverted: true };
    if (path.startsWith('/changes')) {
      return [{ path: 'src/app.ts', status: 'modified', added_lines: 2, removed_lines: 1, diff: '+ok' }];
    }
    return [{ id: 'd1', title: 'Summary', content: '## Report Heading\n\n**All checks passed**', kind: 'markdown', path: null }];
  });
  const { sdk } = createTestUiSdk('agistack.deliverables', { scope: { sessionId: 's2', folderCount: 1, workspaceRevision: 1 }, fetch });
  render(<DeliverablesProvider sdk={sdk}><ChangesDeliverablesPanel sdk={sdk} /></DeliverablesProvider>);
  expect(await screen.findByRole('heading', { name: 'Report Heading' })).toBeInTheDocument();
  expect(screen.getByText('All checks passed').tagName).toBe('STRONG');
  fireEvent.click(screen.getByRole('button', { name: 'Revert' }));
  expect(fetch.mock.calls.some(([p]) => p.startsWith('/revert'))).toBe(false);
  expect(screen.getByText('Revert file changes?')).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
  expect(fetch.mock.calls.some(([p]) => p.startsWith('/revert'))).toBe(false);
  fireEvent.click(screen.getByRole('button', { name: 'Revert' }));
  fireEvent.click(screen.getByRole('button', { name: 'Revert File' }));
  expect(await screen.findByText(/Reverted "src\/app\.ts" to HEAD/)).toBeInTheDocument();
  expect(fetch.mock.calls.some(([p]) => p.startsWith('/revert'))).toBe(true);
});

it.each(['main','sidebar'])('identifies the exact untracked file before deletion in %s', async view => {
  const files = ['/a/project', '/b/project'].map(folder_root => ({
    path: 'draft.ts', folder_root, folder_name: 'project', status:'untracked',
    diff: '+draft', added_lines: 1, removed_lines: 0, revision: 5, file_version: folder_root,
  }));
  const fetch = vi.fn(async (path: string, _init?: RequestInit) =>
    path.startsWith('/changes') ? files : { path: 'draft.ts', reverted: true });
  const { sdk } = createTestUiSdk('agistack.deliverables', { scope: { folderCount: 2, workspaceRevision: 5 }, fetch });
  render(<DeliverablesProvider sdk={sdk}>{view === 'main' ? <ChangesDeliverablesPanel sdk={sdk} />
    : <ChangesReviewTab sdk={sdk} revision={1} params={{folderRoot:'/b/project', path:'draft.ts'}} />}</DeliverablesProvider>);
  const trigger = (await screen.findAllByRole('button',{name:'Delete new file'})).at(-1)!;
  fireEvent.click(trigger);
  const dialog = screen.getByRole('dialog');
  expect(dialog).toHaveTextContent('/b/project/draft.ts');
  expect(dialog).toHaveTextContent('no committed version');
  expect(screen.getByText('Cancel')).toHaveFocus();
  fireEvent.keyDown(dialog,{key:'Escape'});
  expect(fetch.mock.calls.filter(([url]) => url.startsWith('/revert'))).toHaveLength(0);
  fireEvent.click(trigger);
  await act(async () => fireEvent.click(screen.getByRole('button',{name:'Permanently delete new file'})));
  const writes = fetch.mock.calls.filter(([url]) => url.startsWith('/revert'));
  expect(writes).toHaveLength(1);
  expect(JSON.parse(String(writes[0][1]?.body))).toMatchObject({folder_root:'/b/project', file_version:'/b/project', revision:5});
});

it('drops the delete confirmation before a capability change can be acknowledged',async()=>{
  let denied=false;
  const fetch=vi.fn(async(path:string)=>{
    if(denied)throw Object.assign(Error('revoked'),{status:403});
    return path.startsWith('/changes')?[{
      path:'draft.ts', folder_root:'/repo', status:'untracked', diff:'+work', file_version:'a', revision:4,
    }]:[];
  });
  const {sdk,setScope}=createTestUiSdk('agistack.deliverables',{scope:{folderCount:1,workspaceRevision:4},fetch});
  render(<DeliverablesProvider sdk={sdk}><ChangesDeliverablesPanel sdk={sdk}/></DeliverablesProvider>);
  fireEvent.click(await screen.findByRole('button',{name:'Delete new file'}));
  expect(screen.getByRole('dialog')).toBeVisible();
  denied=true;
  await act(async()=>setScope({capabilityGeneration:2}));
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(fetch.mock.calls.some(([p])=>p.startsWith('/revert'))).toBe(false);
});
