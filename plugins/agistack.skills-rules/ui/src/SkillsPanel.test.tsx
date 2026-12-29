import '@testing-library/jest-dom/vitest';
import { expect, it, vi } from 'vitest';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { SkillDetailDrawer } from './SkillDetailDrawer';
import { SkillsPanel, SkillsSettingsView } from './SkillsPanel';
import { SkillsProvider, useListSkills } from './SkillsProvider';

const hostRuntime = {
  notify: vi.fn(), navigate: vi.fn(), setConnectionStatus: vi.fn(),
  setRuntimeError: vi.fn(), setActiveScopeKey: vi.fn(),
};

it('renders rules only while mounted and cannot rescan without an active workspace', async () => {
  const fetch = vi.fn(async (path: string) =>
    path === '/rules' ? [{ name: 'AGENTS.md', path: '/docs/AGENTS.md', byte_len: 14 }] : []);
  const { sdk } = createTestUiSdk('agistack.skills-rules', { fetch });
  const resources = <SkillsPanel countWorkflows={vi.fn()} />;
  const { rerender } = render(resources);
  expect(fetch).not.toHaveBeenCalled();
  rerender(<SkillsProvider sdk={sdk} hostRuntime={hostRuntime}>{resources}</SkillsProvider>);
  expect(await screen.findByText('AGENTS.md (14 B)')).toBeInTheDocument();
  expect(screen.getByText('0 enabled / 0')).toBeInTheDocument();
  expect(screen.getByRole('button', { name: 'Rescan Workspace' })).toBeDisabled();
  expect(fetch.mock.calls.map(([path]) => path)).toEqual(['/skills', '/rules']);
  await act(async () => rerender(resources));
  expect(screen.queryByText('AGENTS.md (14 B)')).toBeNull();
  expect(fetch).toHaveBeenCalledTimes(2);
});

it.each(['rescan','toggle'])('keeps a failed %s pending until a verified read without replay', async kind => {
  const error = Error('/private/diagnostic');
  const rescan = vi.fn().mockRejectedValue(error);
  const ui = {notify:vi.fn(),navigate:vi.fn(),publishNotice:vi.fn(),withdrawNotice:vi.fn()};
  let unavailable = false;
  const fetch = vi.fn(async (path:string, init?:RequestInit) => {
    if (init?.method || unavailable) throw error;
    return path === '/skills' ? [{name:'internal',source_scope:'user',enabled:true,resources:[]}] : [];
  });
  const {sdk} = createTestUiSdk('agistack.skills-rules',{ui,fetch});
  const panel = (visible:boolean) => <SkillsProvider sdk={sdk} hostRuntime={hostRuntime}>
    {visible && <SkillsPanel rescan={rescan} countWorkflows={vi.fn()}/>}
  </SkillsProvider>;
  const mounted = render(panel(true));
  const toggle = await screen.findByRole('checkbox');
  const scan = screen.getByRole('button',{name:'Rescan Workspace'});
  fireEvent.click(kind === 'toggle' ? toggle : scan);
  expect(await screen.findByRole('alert')).not.toHaveTextContent('private');
  expect(toggle).toBeDisabled();
  expect(scan).toBeDisabled();
  // The inline alert commits before the provider's effect publishes to the host.
  const refresh = screen.getByRole('button',{name:'Refresh'});
  await waitFor(() => {
    expect(refresh).toBeEnabled();
    expect(ui.publishNotice).toHaveBeenLastCalledWith(expect.objectContaining({
      id:'skills-workspace', viewId:'agistack.mcp:mcp', suppressWhenVisible:true,
      action:expect.objectContaining({id:'open_record'}),
    }));
  });
  const notice = ui.publishNotice.mock.calls.at(-1)?.[0];
  expect(JSON.stringify(notice)).not.toMatch(/internal|private/);
  unavailable = true;
  await act(async () => { fireEvent.click(refresh); });
  expect(fetch.mock.calls.filter(([path])=>path === '/skills')).toHaveLength(2);
  expect(ui.withdrawNotice).not.toHaveBeenCalledWith(notice.id,'resolved');
  mounted.rerender(panel(false));
  await act(async () => { await notice.action.run(); });
  expect(ui.navigate).toHaveBeenCalledWith('agistack.mcp:mcp');
  unavailable = false;
  mounted.rerender(panel(true));
  await waitFor(()=>expect(ui.withdrawNotice).toHaveBeenCalledWith(notice.id,'resolved'));
  expect(screen.getByRole('checkbox')).toBeEnabled();
  expect(rescan).toHaveBeenCalledTimes(kind === 'rescan' ? 1 : 0);
  expect(fetch.mock.calls.filter(([,init])=>init?.method)).toHaveLength(kind === 'toggle' ? 1 : 0);
  expect(ui.notify).not.toHaveBeenCalled();
  mounted.unmount();
});

it('ignores an old skills read after reopening and losing the response to a write', async () => {
  let finish!: (skills: unknown[]) => void;
  const waiting = new Promise<unknown[]>(resolve => { finish = resolve; });
  const ui = { publishNotice: vi.fn(), withdrawNotice: vi.fn() };
  const fetch = vi.fn().mockReturnValueOnce(waiting).mockResolvedValueOnce([])
    .mockResolvedValueOnce([{name:'internal', source_scope:'user', enabled:true, resources:[]}])
    .mockResolvedValueOnce([]).mockRejectedValueOnce(Error('/private/diagnostic'));
  const { sdk } = createTestUiSdk('agistack.skills-rules', { fetch, ui, scope:{locale:'zh-CN'} });
  const panel = (visible:boolean) => <SkillsProvider sdk={sdk} hostRuntime={hostRuntime}>
    {visible && <SkillsPanel countWorkflows={vi.fn()}/>}
  </SkillsProvider>;
  const mounted = render(panel(true));
  mounted.rerender(panel(false));
  mounted.rerender(panel(true));
  fireEvent.click(await screen.findByRole('checkbox'));
  expect(await screen.findByRole('alert')).toHaveTextContent('技能切换结果尚未确认');
  await act(async () => finish([]));
  expect(screen.getByRole('checkbox')).toBeDisabled();
  expect(screen.getByRole('alert')).toHaveTextContent('技能切换结果尚未确认');
  mounted.unmount();
});

it('lets a reopened panel refresh once when an in-flight rescan finishes', async () => {
  let finish!: () => void;
  const rescan = vi.fn(() => new Promise<void>(resolve => { finish = resolve; }));
  const fetch = vi.fn(async (url:string) => url === '/skills'
    ? [{name:'internal', source_scope:'user', enabled:true, resources:[]}] : []);
  const { sdk } = createTestUiSdk('agistack.skills-rules', { fetch });
  const panel = (visible:boolean) => <SkillsProvider sdk={sdk} hostRuntime={hostRuntime}>
    {visible && <SkillsPanel rescan={rescan} countWorkflows={async () => 2}/>}
  </SkillsProvider>;
  const mounted = render(panel(true));
  fireEvent.click(await screen.findByRole('button',{name:'Rescan Workspace'}));
  mounted.rerender(panel(false));
  mounted.rerender(panel(true));
  expect(screen.queryByRole('checkbox')).toBeNull();
  await act(async () => finish());
  expect(screen.getByRole('checkbox')).toBeEnabled();
  expect(rescan).toHaveBeenCalledTimes(1);
  expect(fetch).toHaveBeenCalledTimes(4);
  mounted.unmount();
});

it('toggles skills safely, filters by policy, and inspects lazy skill details', async () => {
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path === '/rules') return [];
    if (path === '/skills') {
      return [
        {
          name: 'rust-perf',
          description: 'Profile Rust crates',
          source_scope: 'workspace',
          enabled: true,
          allowed_tools: ['bash'],
          resources: [],
          invocation: { model_invocable: true, user_invocable: true },
        },
        {
          name: 'prod-deploy',
          description: 'Manual production deploy',
          source_scope: 'user',
          enabled: true,
          allowed_tools: [],
          resources: [],
          invocation: { model_invocable: false, user_invocable: true },
        },
      ];
    }
    if (path === '/skills/rust-perf' && init?.method === 'PUT') {
      return {
        name: 'rust-perf',
        description: 'Profile Rust crates',
        source_scope: 'workspace',
        enabled: false,
        allowed_tools: ['bash'],
        resources: [],
        invocation: { model_invocable: true, user_invocable: true },
      };
    }
    if (path === '/skills/rust-perf') {
      return {
        summary: {
          name: 'rust-perf',
          description: 'Profile Rust crates',
          source_scope: 'workspace',
          enabled: false,
          allowed_tools: ['bash'],
          resources: ['references/checklist.md'],
          invocation: { model_invocable: true, user_invocable: true },
          resource_base: { kind: 'directory', path: '/repo/.agents/skills/rust-perf' },
        },
        content: '---\nname: rust-perf\ndescription: Profile Rust crates\n---\nMeasure first.',
        revision: 1,
        editable: true,
      };
    }
    return {};
  });
  const { sdk } = createTestUiSdk('agistack.skills-rules', { fetch });
  render(
    <SkillsProvider sdk={sdk} hostRuntime={hostRuntime}>
      <SkillsPanel countWorkflows={vi.fn(async () => 0)} />
    </SkillsProvider>,
  );

  expect(await screen.findByText('rust-perf')).toBeInTheDocument();
  expect(screen.getByText('prod-deploy')).toBeInTheDocument();

  fireEvent.click(screen.getByLabelText('Enable skill rust-perf'));
  await waitFor(() => expect(screen.getByText('1 enabled / 2')).toBeInTheDocument());

  const inspect = screen.getAllByRole('button', { name: 'Inspect' })[0];
  inspect.focus();
  fireEvent.click(inspect);
  expect(await screen.findByTestId('skill-detail-drawer')).toHaveFocus();
  expect(await screen.findByText('references/checklist.md')).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: 'Close' }));
  expect(screen.queryByTestId('skill-detail-drawer')).toBeNull();
  expect(inspect).toHaveFocus();

  fireEvent.click(screen.getByRole('button', { name: 'User only' }));
  expect(screen.queryByText('rust-perf')).toBeNull();
  expect(screen.getByText('prod-deploy')).toBeInTheDocument();
});

it('displays scan diagnostics, renders Markdown preview with Raw toggle, and auto-refreshes on skills.changed', async () => {
  let skillList = [
    {
      name: 'alpha-skill',
      description: 'First version',
      source_scope: 'workspace',
      enabled: true,
      allowed_tools: [],
      resources: [],
      invocation: { model_invocable: true, user_invocable: true },
    },
  ];
  const fetch = vi.fn(async (path: string) => {
    if (path === '/rules') return [];
    if (path === '/skills/alpha-skill') {
      return {
        summary: skillList[0],
        content: '---\nname: alpha-skill\ndescription: First version\n---\n\n## Rendered Body\nDetails here.',
        revision: 1,
        editable: true,
      };
    }
    if (path === '/reload') return { skills_count: skillList.length, rules_count: 0 };
    return skillList;
  });
  const fetchWithHeaders = vi.fn(async (path: string) => ({
    data: await fetch(path),
    headers: new Headers({
      'x-agistack-skills-scan': JSON.stringify({
        read_errors: 0,
        oversized: 1,
        truncated: 0,
        invalid_frontmatter: 2,
      }),
    }),
  }));
  const { sdk, emit } = createTestUiSdk('agistack.skills-rules', {
    fetch,
    fetchWithHeaders,
    ui: {
      Markdown: ({ text }: { text: string }) => <div data-testid="mock-md">{text}</div>,
    },
  });

  render(
    <SkillsSettingsView
      sdk={sdk}
      section={{} as never}
      canManageConfig
      onClose={() => {}}
      onRefreshAssembly={async () => {}}
      onSave={async () => {}}
    />,
  );

  expect(await screen.findByText('alpha-skill')).toBeInTheDocument();
  const diag = screen.getByTestId('skills-scan-diagnostics');
  expect(diag).toHaveTextContent('2 invalid frontmatter');
  expect(diag).toHaveTextContent('1 oversized');

  fireEvent.click(screen.getByRole('button', { name: 'Inspect' }));
  const md = await screen.findByTestId('skill-detail-markdown');
  expect(md).toHaveTextContent('## Rendered Body');
  expect(md).not.toHaveTextContent('name: alpha-skill');
  fireEvent.click(screen.getByTestId('skill-detail-mode-toggle'));
  expect(screen.getByTestId('skill-detail-raw')).toHaveTextContent('name: alpha-skill');
  fireEvent.click(screen.getByRole('button', { name: 'Close' }));

  skillList = [
    ...skillList,
    {
      name: 'hot-added',
      description: 'Live watched',
      source_scope: 'workspace',
      enabled: true,
      allowed_tools: [],
      resources: [],
      invocation: { model_invocable: true, user_invocable: true },
    },
  ];
  act(() => {
    emit('skills.changed', { reason: 'fs_watch' });
  });
  expect(await screen.findByText('hot-added')).toBeInTheDocument();
});

it('queries /skills?workspace=none for no-workspace drafts in useListSkills', async () => {
  const fetch = vi.fn(async (_path: string) => []);
  const { sdk } = createTestUiSdk('agistack.skills-rules', { fetch });
  let listFn!: ReturnType<typeof useListSkills>;
  function Capture() {
    listFn = useListSkills();
    return null;
  }
  render(
    <SkillsProvider sdk={sdk} hostRuntime={hostRuntime}>
      <Capture />
    </SkillsProvider>,
  );
  await listFn(null, null);
  await listFn(null, { workspace_id: 'w1', revision: 1, folders: [] });
  expect(fetch.mock.calls.map(([p]) => p)).toEqual([
    '/skills?workspace=none',
    '/skills?workspace=none',
  ]);
});

const writableScan = (token = 'root-a') => async () => ({
  data: [],
  headers: new Headers({ 'x-agistack-skills-scan': JSON.stringify({ workspace_token: token }) }),
});

it('never sends creates to older hosts that cannot verify the destination', async () => {
  const fetch = vi.fn(async (_path:string, _init?:RequestInit) => []);
  const {sdk} = createTestUiSdk('agistack.skills-rules',{fetch});
  render(<SkillsProvider sdk={sdk} hostRuntime={hostRuntime}><SkillsPanel /></SkillsProvider>);
  await screen.findByText('0 enabled / 0');
  expect(screen.queryByRole('button',{name:'New skill'})).toBeNull();
  expect(fetch.mock.calls.some(([,init])=>init?.method === 'POST')).toBe(false);
});

it('keeps the original draft after a workspace change without re-posting it to the next workspace', async () => {
  let root = 'root-a';
  const fetch = vi.fn(async (_path:string, init?:RequestInit) => {
    if (init?.method === 'POST') {
      root = 'root-b';
      throw Object.assign(Error('private path'), {status:409});
    }
    return [];
  });
  const {sdk} = createTestUiSdk('agistack.skills-rules',{fetch,fetchWithHeaders:()=>writableScan(root)()});
  render(<SkillsProvider sdk={sdk} hostRuntime={hostRuntime}><SkillsPanel /></SkillsProvider>);
  fireEvent.click(await screen.findByRole('button',{name:'New skill'}));
  fireEvent.change(screen.getByLabelText('Create workspace skill'),{target:{value:'private-skill'}});
  const editor = screen.getByLabelText('SKILL.md content') as HTMLTextAreaElement;
  const original = editor.value;
  fireEvent.click(screen.getByRole('button',{name:'Save skill'}));
  expect(await screen.findByRole('alert')).toHaveTextContent(/workspace changed/i);
  expect(editor).toHaveValue(original);
  const submitted = fetch.mock.calls.filter(([,init])=>init?.method==='POST');
  expect(submitted).toHaveLength(1);
  expect(JSON.parse(String(submitted[0][1]?.body))).toMatchObject({workspace_token:'root-a'});
  expect(screen.getByRole('button',{name:'Save skill'})).toBeDisabled();
});

it('renaming a new skill edits only its automatic name, preserving a partially edited body',async () => {
  const {sdk}=createTestUiSdk('agistack.skills-rules',{fetch:async()=>[],fetchWithHeaders:writableScan()});
  render(<SkillsProvider sdk={sdk} hostRuntime={hostRuntime}><SkillsPanel /></SkillsProvider>);
  await screen.findByText('0 enabled / 0');
  fireEvent.click(screen.getByRole('button',{name:'New skill'}));
  const editor=screen.getByLabelText('SKILL.md content') as HTMLTextAreaElement;
  const name=screen.getByLabelText('Create workspace skill');
  fireEvent.change(editor,{target:{value:editor.value+'\n不能覆盖'}});
  for (const value of ['a','abc']) fireEvent.change(name,{target:{value}});
  expect(editor.value).toContain('name: abc\n');
  expect(editor.value).toContain('不能覆盖');
  fireEvent.change(editor,{target:{value:editor.value.replace('name: abc','name: custom')}});
  fireEvent.change(name,{target:{value:'other'}});
  expect(editor.value).toContain('name: custom');
  const click = (label: string) => fireEvent.click(screen.getByRole('button', {name:label}));
  click('Discard draft');
  click('Keep editing');
  expect(editor.value).toContain('不能覆盖');
  click('Discard draft');
  click('Confirm discard');
  click('New skill');
  expect(screen.getByLabelText('Create workspace skill')).toHaveValue('');
  expect(screen.queryByDisplayValue(/不能覆盖/)).toBeNull();
});

it('only promises to keep a skill on close once this exact edit is stored', async () => {
  let stored!: () => void;
  const {sdk} = createTestUiSdk('agistack.skills-rules',{fetch:async()=>({
    summary:{name:'example',source_scope:'workspace',resources:[],allowed_tools:[]},content:'old',revision:1,editable:true,file_version:'original',
  })});
  const port = {
    load:async()=>({draft:'',operations:[]}),
    saveDraft:vi.fn(()=>new Promise<void>(r=>{stored=r;})),
  };
  const close=vi.fn();
  render(<SkillDetailDrawer sdk={{...sdk,drafts:{open:()=>port}}} routes={sdk.routes}
    skillName="example" locale="en" onSaved={vi.fn()} onClose={close}/>);
  const edit = await screen.findByRole('button', { name: 'Edit SKILL.md' });
  await waitFor(() => expect(edit).toBeEnabled());
  fireEvent.click(edit);
  const editor=screen.getByLabelText('SKILL.md content');
  fireEvent.change(editor,{target:{value:'unsynced'}});
  fireEvent.click(screen.getByRole('button',{name:'Close'}));
  const keep=screen.getByRole('button',{name:'Keep draft and close'});
  expect(keep).toBeDisabled();
  fireEvent.click(keep);
  expect(close).not.toHaveBeenCalled();
  expect(editor).toHaveValue('unsynced');
  await act(async()=>stored());
  expect(keep).toBeEnabled();
  fireEvent.click(keep);
  expect(close).toHaveBeenCalledOnce();
});

it('keeps new content on a duplicate name and never sends an upsert to older hosts', async () => {
  const fetch = vi.fn(async (_path:string, init?:RequestInit) => {
    if (init?.method === 'POST') throw Object.assign(Error('private path'), {status:409});
    return [];
  });
  const {sdk}=createTestUiSdk('agistack.skills-rules',{fetch,fetchWithHeaders:writableScan()});
  render(<SkillsProvider sdk={sdk} hostRuntime={hostRuntime}><SkillsPanel /></SkillsProvider>);
  fireEvent.click(await screen.findByRole('button',{name:'New skill'}));
  fireEvent.change(screen.getByLabelText('Create workspace skill'),{target:{value:'review'}});
  const editor = screen.getByLabelText('SKILL.md content') as HTMLTextAreaElement;
  const original = editor.value;
  fireEvent.click(screen.getByRole('button',{name:'Save skill'}));
  expect(await screen.findByRole('alert')).toHaveTextContent(/already exists/);
  expect(screen.queryByText(/private path/)).toBeNull();
  expect(editor).toHaveValue(original);
  expect(JSON.parse(String(fetch.mock.calls.at(-1)?.[1]?.body))).toEqual({
    operation:'create', name:'review', markdown:original, workspace_token:'root-a',
  });
});

it('compares a stale edit with the new file without overwriting the draft or replaying it', async () => {
  let version='first';
  const fetch=vi.fn(async (_path:string, init?:RequestInit)=>{
    if(init?.method==='POST'){
      version='external';
      throw Object.assign(Error('/private'),{status:409});
    }
    return {summary:{name:'review',source_scope:'workspace',resources:[],allowed_tools:[]},
      content:version,revision:1,file_version:version,editable:true};
  });
  const {sdk}=createTestUiSdk('agistack.skills-rules',{fetch});
  render(<SkillDetailDrawer sdk={sdk} routes={sdk.routes} skillName="review" locale="en"
    onSaved={vi.fn()} onClose={vi.fn()}/>);
  fireEvent.click(await screen.findByRole('button',{name:'Edit SKILL.md'}));
  const editor=screen.getByLabelText('SKILL.md content');
  fireEvent.change(editor,{target:{value:'draft'}});
  const save=screen.getByRole('button',{name:'Save skill'});
  fireEvent.click(save);
  expect(await screen.findByText('external')).toBeInTheDocument();
  expect(save).toBeDisabled();
  expect(editor).toHaveValue('draft');
  expect(fetch.mock.calls.filter(([,init])=>init?.method==='POST')).toHaveLength(1);
  expect(JSON.parse(String(fetch.mock.calls[1][1]?.body))).toEqual({
    operation:'edit', name:'review', markdown:'draft', expected_file_version:'first',
  });
});

it('never adopts a file version for an old draft without first comparing the original', async () => {
  const {sdk}=createTestUiSdk('agistack.skills-rules',{fetch:async()=>({
    summary:{name:'review',source_scope:'workspace',resources:[],allowed_tools:[]},
    content:'current file',revision:1,file_version:'current',editable:true,
  })});
  const port={
    load:async()=>({draft:JSON.stringify({base:1,content:'old draft'}),operations:[]}),
    saveDraft:async()=>{},
  };
  render(<SkillDetailDrawer sdk={{...sdk,drafts:{open:()=>port}}} routes={sdk.routes}
    skillName="review" locale="en" onSaved={vi.fn()} onClose={vi.fn()}/>);
  expect(await screen.findByLabelText('SKILL.md content')).toHaveValue('old draft');
  expect(screen.getByText('current file')).toBeInTheDocument();
  const save=screen.getByRole('button',{name:'Save skill'});
  expect(save).toBeDisabled();
  await act(async()=>{fireEvent.click(screen.getByRole('button',{name:'Continue editing against this version'}));});
  expect(save).toBeEnabled();
});

it('keeps older hosts without file versions read-only',async()=>{
  const {sdk}=createTestUiSdk('agistack.skills-rules',{fetch:async()=>({
    summary:{name:'review',source_scope:'workspace',resources:[],allowed_tools:[]},
    content:'legacy file',revision:1,editable:true,
  })});
  render(<SkillDetailDrawer sdk={sdk} routes={sdk.routes} skillName="review"
    locale="en" onSaved={vi.fn()} onClose={vi.fn()}/>);
  expect(await screen.findByText('legacy file')).toBeInTheDocument();
  expect(screen.queryByRole('button',{name:'Edit SKILL.md'})).toBeNull();
});

it('isolates create drafts by primary root, including when the session is unchanged',async()=>{
  let token='root-a';
  const {sdk}=createTestUiSdk('agistack.skills-rules',{
    fetch:async()=>[], fetchWithHeaders:()=>writableScan(token)(),
  });
  const records = new Map<string,string>();
  const drafts={open:(key:string)=>({
    load:async()=>({draft:records.get(key) ?? '',operations:[]}),
    saveDraft:async(text:string)=>{records.set(key,text);},
  })};
  const open = () => render(<SkillsProvider sdk={{...sdk,drafts}} hostRuntime={hostRuntime}>
    <SkillsPanel />
  </SkillsProvider>);
  const first = open();
  const newButton = await screen.findByRole('button',{name:'New skill'});
  await waitFor(()=>expect(newButton).toBeEnabled());
  fireEvent.click(newButton);
  fireEvent.change(screen.getByLabelText('Create workspace skill'),{target:{value:'private-skill'}});
  await waitFor(()=>expect(records.size).toBe(1));
  first.unmount();
  token='root-b';
  const second = open();
  const secondButton = await screen.findByRole('button',{name:'New skill'});
  await waitFor(()=>expect(secondButton).toBeEnabled());
  fireEvent.click(secondButton);
  expect(screen.getByLabelText('Create workspace skill')).toHaveValue('');
  second.unmount();
  token='root-a';
  open();
  fireEvent.click(await screen.findByRole('button',{name:'Resume new skill'}));
  expect(screen.getByLabelText('Create workspace skill')).toHaveValue('private-skill');
});

it('offers old unbound drafts for review without silently assigning them to the open workspace', async () => {
  const fetch = vi.fn(async (_path:string, _init?:RequestInit) => []);
  const {sdk}=createTestUiSdk('agistack.skills-rules',{fetch,fetchWithHeaders:writableScan()});
  const original = JSON.stringify({name:'prior',content:'previous draft'});
  const clearDraft = vi.fn(async () => {});
  let confirm!:()=>void;
  const saveDraft = vi.fn(()=>new Promise<void>(resolve=>{confirm=resolve;}));
  const drafts = {open:(scope:string) => JSON.parse(scope).length === 2 ? {
    load:async()=>({draft:original,operations:[],edit:{revision:'older'}}),
    clearDraft, saveDraft:vi.fn(async()=>{}),
  } : {load:async()=>({draft:'',operations:[]}),saveDraft}};
  render(<SkillsProvider sdk={{...sdk,drafts}} hostRuntime={hostRuntime}><SkillsPanel /></SkillsProvider>);
  const newButton = await screen.findByRole('button',{name:'New skill'});
  await waitFor(()=>expect(newButton).toBeEnabled());
  fireEvent.click(newButton);
  const review = await screen.findByRole('button',{name:'Review earlier draft here'});
  expect(screen.getByLabelText('Create workspace skill')).toHaveValue('');
  expect(screen.queryByDisplayValue('previous draft')).toBeNull();
  expect(saveDraft).not.toHaveBeenCalled();
  fireEvent.click(review);
  expect(screen.getByLabelText('Create workspace skill')).toHaveValue('prior');
  expect(screen.getByLabelText('SKILL.md content')).toHaveValue('previous draft');
  expect(clearDraft).not.toHaveBeenCalled();
  await act(async()=>confirm());
  expect(clearDraft).toHaveBeenCalledWith('older');
  expect(fetch.mock.calls.some(([,init])=>init?.method === 'POST')).toBe(false);
});

it('summarizes skills under its own scope without loading rules or mounting editors', async () => {
  const fetch = vi.fn(async (_path:string) => [{name:'demo',enabled:true}, {name:'second',enabled:false}]);
  const open = vi.fn();
  const {sdk} = createTestUiSdk('agistack.skills-rules',{fetch});
  render(<SkillsProvider sdk={sdk} hostRuntime={hostRuntime}><SkillsPanel open={open}/></SkillsProvider>);
  expect(await screen.findByText('1 enabled / 2')).toBeInTheDocument();
  expect(fetch.mock.calls.map(([path]) => path)).toEqual(['/skills']);
  expect(screen.queryByRole('checkbox')).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:'View skills and project rules'}));
  expect(open).toHaveBeenCalledOnce();
});

it('uses the scan permission before offering a write, including with an older workspace token', async () => {
  const {sdk} = createTestUiSdk('agistack.skills-rules',{
    fetch:async()=>[],
    fetchWithHeaders:async()=>({
      data:[{name:'internal',source_scope:'user',enabled:true,resources:[]}],
      headers:new Headers({'x-agistack-skills-scan':JSON.stringify({can_manage:false, workspace_token:'old'})}),
    }),
  });
  render(<SkillsProvider sdk={sdk} hostRuntime={hostRuntime}><SkillsPanel rescan={vi.fn()}/></SkillsProvider>);
  await screen.findByText('1 enabled / 1');
  expect(screen.queryByRole('checkbox')).toBeNull();
  expect(screen.queryByRole('button',{name:'Rescan Workspace'})).toBeNull();
  expect(screen.queryByRole('button',{name:'Create skill'})).toBeNull();
});
