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
  expect(screen.getByText(/environment cannot show local file changes/i)).toBeInTheDocument();
  expect(screen.queryByText('rightbar.changes.clean')).toBeNull();
  expect(fetch.mock.calls.some(([url]) => url.startsWith('/changes'))).toBe(false);
  expect(screen.getAllByTitle(/Draft|Findings/).map(el => el.textContent)).toEqual(['Findings', 'Draft']);
  fireEvent.click(screen.getByText('Findings'));
  expect(screen.getByText('Task complete')).toBeInTheDocument();
  expect(host.onOpenFile).not.toHaveBeenCalled();

  await act(async () => setScope({ folderCount: 1, workspaceRevision: 1 }));
  expect(await screen.findByText('+line')).toBeInTheDocument();
  expect(screen.queryByRole('button',{name:/Open file/})).toBeNull();
  await act(async () => setScope({ folderCount: 0, workspaceRevision: undefined }));
  expect(screen.queryByText('+line')).toBeNull();
  expect(screen.getByTitle('Findings')).toBeInTheDocument();
  expect(screen.getByText(/environment cannot show local file changes/i)).toBeInTheDocument();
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
      return [{ path: 'src/app.ts', status: 'modified', can_revert:true, revision:1, file_version:'v1', added_lines: 2, removed_lines: 1, diff: '+ok' }];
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
    path: 'draft.ts', folder_root, folder_name: 'project', status:'untracked', can_revert:true,
    diff: '+draft', added_lines: 1, removed_lines: 0, revision: 5, file_version: folder_root,
  }));
  const fetch = vi.fn(async (path: string, _init?: RequestInit) =>
    path.startsWith('/changes') ? files : { path: 'draft.ts', reverted: true });
  const { sdk } = createTestUiSdk('agistack.deliverables', { scope: { folderCount: 2, workspaceRevision: 5 }, fetch });
  render(<DeliverablesProvider sdk={sdk}>{view === 'main' ? <ChangesDeliverablesPanel sdk={sdk} />
    : <ChangesReviewTab sdk={sdk} revision={1} params={{folderRoot:'/b/project', path:'draft.ts'}} />}</DeliverablesProvider>);
  if (view === 'main') {
    const picker = await screen.findByRole('combobox');
    fireEvent.change(picker, {target:{value:JSON.stringify(['/b/project', 'draft.ts'])}});
  }
  const trigger = await screen.findByRole('button',{name:'Delete new file'});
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
      path:'draft.ts', folder_root:'/repo', status:'untracked', can_revert:true, diff:'+work', file_version:'a', revision:4,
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

it.each(['draft.ts', 'missing.ts'])('never implicitly targets a different change for %s', async path => {
  const files = ['/a/project','/b/project'].map(folder_root=>({
    path:'draft.ts', folder_root, folder_name:'project', status:'untracked', can_revert:true,
    diff:'+'+folder_root, added_lines:1, removed_lines:0, revision:8, file_version:folder_root,
  }));
  const {sdk} = createTestUiSdk('agistack.deliverables',{scope:{folderCount:2,workspaceRevision:8},fetch:async()=>files});
  render(<ChangesReviewTab sdk={sdk} params={{path}} revision={1}/>);
  const picker = await screen.findByRole('combobox');
  expect(picker).toHaveValue('');
  expect(screen.queryByText('Delete new file')).toBeNull();
  expect(screen.queryByText('+/a/project')).toBeNull();
  expect(screen.getByRole('option',{name:/b\/project/})).toBeVisible();
  fireEvent.change(picker,{target:{value: JSON.stringify(['/b/project','draft.ts'])}});
  expect(screen.getByText('+/b/project')).toBeVisible();
  expect(screen.getByText('Delete new file')).toBeVisible();
});

it.each([undefined, false])('keeps an ungranted review read only with can_revert=%s',async can_revert=>{
  const files=[{path:'draft.ts',folder_root:'/repo',revision:2,file_version:'v',status:'untracked',
    can_revert,added_lines:1,removed_lines:0,diff:'+draft'}];
  const {sdk}=createTestUiSdk('agistack.deliverables',{scope:{folderCount:1,workspaceRevision:2},fetch:async()=>files});
  render(<ChangesReviewTab sdk={sdk} revision={1}/>);
  expect(await screen.findByText('+draft')).toBeVisible();
  expect(screen.queryByText('Delete new file')).toBeNull();
});

it('loads only the newest delivery, then reads history on demand without repeating the Git review',async()=>{
  const latest={id:'b',title:'Report',content:'Report body',kind:'text',session_id:'s'};
  const first={...latest,id:'a',title:'Draft',content:'Draft body'};
  const fetch=vi.fn(async(path:string)=>{
    if(path.endsWith('newest=true&limit=1'))return {newest:true, items:[latest],next_cursor:1};
    if(path.endsWith('cursor=1'))return {newest:true, items:[first],next_cursor:null};
    throw Error();
  });
  const {sdk}=createTestUiSdk('agistack.deliverables',{scope:{sessionId:'s'},fetch});
  render(<DeliverablesProvider sdk={sdk}><ChangesDeliverablesPanel sdk={sdk}/></DeliverablesProvider>);
  expect(await screen.findByText('Report body')).toBeVisible();
  expect(fetch.mock.calls.map(([path])=>path)).toEqual(['/sessions/s/deliverables?newest=true&limit=1']);
  fireEvent.click(screen.getByText('Show history'));
  expect(await screen.findByText('Draft body')).toBeVisible();
  expect(screen.getAllByText('Report body')).toHaveLength(1);
  expect(fetch).toHaveBeenCalledTimes(2);
  expect(screen.queryByText('Show history')).toBeNull();
});

it('keeps a failed delivery request distinct from no deliveries and retries just that read', async()=>{
  const fetch=vi.fn(async(path:string)=>{
    if(path.startsWith('/changes'))return [];
    throw Error('private');
  });
  const {sdk}=createTestUiSdk('agistack.deliverables',{scope:{sessionId:'s',folderCount:1},fetch});
  render(<DeliverablesProvider sdk={sdk}><ChangesDeliverablesPanel sdk={sdk}/></DeliverablesProvider>);
  expect(await screen.findByRole('alert')).toHaveTextContent('Could not load session deliverables.');
  expect(screen.queryByText(/Reports and files/)).toBeNull();
  fetch.mockResolvedValueOnce([]);
  await act(async()=>fireEvent.click(screen.getByText('Retry deliverables')));
  expect(fetch.mock.calls.filter(([path])=>path.startsWith('/changes'))).toHaveLength(1);
  expect(screen.getByText(/Reports and files/)).toBeVisible();
});

it('keeps the latest delivery after a transient history error and clears it on denial',async()=>{
  const latest={id:'id',title:'Report',content:'Report body',kind:'text',session_id:'s'};
  const fetch=vi.fn().mockResolvedValueOnce({newest:true,items:[latest],next_cursor:1})
    .mockRejectedValueOnce(Object.assign(Error(),{status:503}))
    .mockRejectedValueOnce(Object.assign(Error(),{status:403}));
  const {sdk}=createTestUiSdk('agistack.deliverables',{scope:{sessionId:'s'},fetch});
  render(<DeliverablesProvider sdk={sdk}><ChangesDeliverablesPanel sdk={sdk}/></DeliverablesProvider>);
  fireEvent.click(await screen.findByText('Show history'));
  expect(await screen.findByRole('alert')).toBeVisible();
  expect(screen.getByText('Report body')).toBeVisible();
  await act(async()=>fireEvent.click(screen.getByText('Retry deliverables')));
  expect(screen.queryByText('Report body')).toBeNull();
  expect(screen.getByRole('alert')).toBeVisible();
});

it('names the file action without depending on chat translations and opens the reviewed root',async()=>{
  const execute=vi.fn();
  const file={path:'draft.ts',folder_root:'/repo',diff:'+draft',added_lines:1,removed_lines:0};
  const {sdk}=createTestUiSdk('agistack.deliverables',{scope:{folderCount:1,locale:'zh-CN'},
    commands:{available:()=>true,execute},fetch:async()=>[file]});
  render(<ChangesDeliverablesPanel sdk={sdk}/>);
  fireEvent.click(await screen.findByRole('button',{name:'打开文件 /repo/draft.ts'}));
  expect(execute).toHaveBeenCalledWith('workspace.openFile',{path:'draft.ts',folderRoot:'/repo'});
});

it('shows local inspection limits without false file counts or empty report prompts on a failed artifact read', async () => {
  const fetch = vi.fn()
    .mockRejectedValueOnce(new Error('session unavailable'))
    .mockResolvedValueOnce([{ id: 'a', title: 'Report', content: 'Complete', kind: 'text' }]);
  const {sdk} = createTestUiSdk('agistack.deliverables', {scope: {sessionId:'a'},fetch});
  render(<DeliverablesProvider sdk={sdk}><ChangesDeliverablesPanel sdk={sdk} /></DeliverablesProvider>);
  await screen.findByRole('alert');
  expect(screen.queryByText('0 files')).toBeNull();
  expect(screen.getByText(/environment cannot show local file changes/i)).toBeInTheDocument();
  expect(screen.queryByRole('button',{name:'Refresh'})).toBeNull();
  expect(screen.queryByText(/present_deliverable|Reports and files/)).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:'Retry deliverables'}));
  expect(await screen.findByText('Complete')).toBeVisible();
  expect(fetch.mock.calls.every(([url]) => url.startsWith('/sessions/a/deliverables'))).toBe(true);
});

it.each(['main', 'sidebar'])('keeps a legacy unversioned diff read-only in %s', async (view) => {
  const fetch = vi.fn(async () => [{path:'sample', status:'modified', diff:'+before', added_lines:1, removed_lines:0}]);
  const {sdk} = createTestUiSdk('agistack.deliverables',{scope:{folderCount:1},fetch});
  render(view === 'main' ? <ChangesDeliverablesPanel sdk={sdk}/> : <ChangesReviewTab sdk={sdk} revision={1}/>);
  await screen.findByText('+before');
  expect(screen.queryByRole('button', {name:/revert/i})).toBeNull();
  expect(screen.getByText(/version unavailable/i)).toBeVisible();
});

it('hides previous reports while access is being checked for the same session', async () => {
  let finish!: (value: unknown) => void;
  const fetch = vi.fn()
    .mockResolvedValueOnce([{ id:'first', title:'Private report', content:'Earlier detail', kind:'text' }])
    .mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  const {sdk,setScope} = createTestUiSdk('agistack.deliverables',{scope:{sessionId:'a', capabilityGeneration:1},fetch});
  render(<DeliverablesProvider sdk={sdk}><ChangesDeliverablesPanel sdk={sdk} /></DeliverablesProvider>);
  await screen.findByText('Earlier detail');
  await act(async () => setScope({capabilityGeneration:2}));
  expect(screen.queryByText('Earlier detail')).toBeNull();
  expect(screen.queryByText(/Reports and files/)).toBeNull();
  await act(async () => finish([]));
  expect(await screen.findByText(/Reports and files/)).toBeVisible();
  expect(fetch).toHaveBeenCalledTimes(2);
});

it('keeps selection and path copy synchronized without copying from a different root',async()=>{
  const files=['a','b'].map(name=>({path:'same.txt',folder_root:'/'+name,folder_name:name,status:'modified',diff:'+'+name,
    added_lines:1,removed_lines:0,file_version:name.repeat(64),revision:5}));
  const fetch=vi.fn(async()=>files);
  const execute=vi.fn().mockResolvedValue(true);
  const {sdk,setScope}=createTestUiSdk('agistack.deliverables',{scope:{folderCount:2,workspaceRevision:5,
    fileReview:{epoch:'one',version:files[1].file_version,action:'select'}},fetch,commands:{available:name=>name==='file.review',execute}});
  const writeText=vi.fn();
  const original=Object.getOwnPropertyDescriptor(navigator,'clipboard');
  Object.defineProperty(navigator,'clipboard',{value:{writeText},configurable:true});
  try {
    render(<ChangesReviewTab sdk={sdk} revision={1}/>);
    expect(await screen.findByText('+b')).toBeVisible();
    await act(async()=>fireEvent.click(screen.getByRole('button',{name:'Copy Path'})));
    expect(writeText).toHaveBeenCalledExactlyOnceWith('/b/same.txt');
    fireEvent.change(screen.getByRole('combobox'),{target:{value:JSON.stringify(['/a','same.txt'])}});
    expect(execute).toHaveBeenCalledWith('file.review',{epoch:'one',version:files[0].file_version,action:'select'});
    await act(async()=>setScope({fileReview:{epoch:'one',version:files[0].file_version,action:'select'}}));
    expect(screen.getByText('+a')).toBeVisible();
    await act(async()=>setScope({fileReview:{epoch:'two',version:files[0].file_version,action:'deleted'}}));
    expect(screen.getByText('New file deleted.')).toBeVisible();
    expect(fetch.mock.calls.length).toBeGreaterThan(1);
  } finally {
    if (original) Object.defineProperty(navigator,'clipboard',original);
    else Reflect.deleteProperty(navigator,'clipboard');
  }
});

it('uses a scoped deep link once before following later selections from the other view', async () => {
  const files = ['a','b'].map(name => ({
    folder_root:'/'+name, path:'same.txt', revision:5, file_version:name.repeat(64), diff:'+'+name,
    added_lines:1, removed_lines:0, can_revert:true, status:'modified',
  }));
  const review = (index:number) => ({epoch:'current',version:files[index].file_version,action:'select' as const,writable:true});
  const execute = vi.fn().mockResolvedValue(true);
  const {sdk,setScope} = createTestUiSdk('agistack.deliverables', {
    scope:{folderCount:2,workspaceRevision:5,fileReview:review(0)},fetch:async()=>files,
    commands:{available:name=>name==='file.review',execute},
  });
  render(<ChangesDeliverablesPanel sdk={sdk} params={{path:'same.txt',folderRoot:'/b'}}/>);
  expect(await screen.findByText('+b')).toBeVisible();
  expect(execute).toHaveBeenCalledWith('file.review',{epoch:'current',version:files[1].file_version,action:'select'});
  await act(async()=>setScope({fileReview:review(1)}));
  fireEvent.click(screen.getByRole('button',{name:'Revert'}));
  await act(async()=>setScope({fileReview:review(0)}));
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(screen.getByText('+a')).toBeVisible();
  await act(async()=>setScope({fileReview:{...review(0),writable:false}}));
  expect(screen.queryByRole('button',{name:'Revert'})).toBeNull();
});

it.each(['main','sidebar'])('opens the precise saved version instead of the current workspace path in %s',async view=>{
  const report={id:'new',title:'Report',kind:'file_ref',path:'draft.docx',content:'Revised',session_id:'s'};
  const fetch=vi.fn().mockResolvedValueOnce({newest:true,items:[report],next_cursor:1})
    .mockResolvedValueOnce({newest:true,items:[{...report,id:'old',content:'Original'}],next_cursor:null});
  const execute=vi.fn().mockResolvedValue(undefined);
  const {sdk}=createTestUiSdk('agistack.deliverables',{scope:{sessionId:'s'},fetch,commands:{available:()=>true,execute}});
  render(<DeliverablesProvider sdk={sdk}>{view==='main' ? <ChangesDeliverablesPanel sdk={sdk}/>
    : <ChangesReviewTab sdk={sdk} revision={1}/>}</DeliverablesProvider>);
  if(view==='sidebar') fireEvent.click(await screen.findByText(/Latest delivery/));
  fireEvent.click(await screen.findByText('Show history'));
  await screen.findByText('Original');
  const buttons=screen.getAllByRole('button',{name:'View Report'});
  fireEvent.click(buttons[1]);
  expect(execute).toHaveBeenCalledExactlyOnceWith('delivery.preview',{session:'s',id:'old'});
});
