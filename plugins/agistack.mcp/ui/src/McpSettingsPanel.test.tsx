import '@testing-library/jest-dom/vitest';
import { afterEach, expect, it, vi } from 'vitest';
import type { DraftEdit, LocalRecovery } from '@agistack/plugin-ui-sdk';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { McpSettingsPanel } from './McpSettingsPanel';
import { ArgumentEditor } from './ArgumentEditor';
import { lookupMcpMessage } from './locale';

afterEach(cleanup);

async function addConnection() {
  fireEvent.click(await screen.findByRole('button', {name:'Add connection'}));
}

it('lists connections first and infers supported URL protocols without sending a request', async () => {
  const fetch = vi.fn(async (path:string) => path === '/capabilities'
    ? {can_manage:true, transports:['stdio','http','ws'],execd_modes:[]}
    : [{name:'docs',enabled:true,sidecar:false,transport:'http',tool_count:3,call_timeout_ms:30000}]);
  const {sdk} = createTestUiSdk('agistack.mcp', {fetch});
  render(<McpSettingsPanel sdk={sdk} resources={<div>Skills summary</div>}/>);
  const server = await screen.findByText('docs');
  expect(server.closest('article')).toHaveTextContent('Connected');
  expect(server.compareDocumentPosition(screen.getByText('Skills summary')) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(screen.queryByLabelText('MCP server name')).toBeNull();
  await addConnection();
  fireEvent.change(screen.getByLabelText('MCP command'), {target:{value:'https://example.test/mcp'}});
  expect(screen.getByLabelText('MCP transport')).toHaveValue('http');
  fireEvent.change(screen.getByLabelText('MCP bearer token'), {target:{value:'sensitive'}});
  fireEvent.change(screen.getByLabelText('MCP URL'), {target:{value:'wss://example.test/mcp'}});
  expect(screen.getByLabelText('MCP transport')).toHaveValue('ws');
  expect(screen.getByLabelText('MCP bearer token')).toHaveValue('');
  fireEvent.change(screen.getByLabelText('MCP server name'),{target:{value:'notes'}});
  fireEvent.change(screen.getByLabelText('MCP bearer token'), {target:{value:'sensitive'}});
  fireEvent.click(screen.getByRole('button',{name:'Close form'}));
  expect(screen.queryByLabelText('MCP URL')).toBeNull();
  await addConnection();
  expect(screen.getByLabelText('MCP server name')).toHaveValue('notes');
  expect(screen.getByLabelText('MCP bearer token')).toHaveValue('');
  expect(fetch).toHaveBeenCalledTimes(2);
});

function createDraftStore() {
  let saved: LocalRecovery = {draft:'',operations:[]};
  const port = {
    load: async () => saved,
    saveDraft: vi.fn(async (draft: string, edit?: DraftEdit) => { saved = {draft,edit,operations:[]}; }),
    clearDraft: vi.fn(async (revision: string) => {
      if (saved.edit?.revision === revision) saved = {draft:'',operations:[]};
    }),
  };
  return {port, get saved() { return saved; }};
}


it('keeps MCP independent of disabled workspace, model and capability providers', async () => {
  const fetch = vi.fn(async (_path: string) => [{ name: 'local docs', transport: 'stdio', enabled: true, tool_count: 3 }]);
  const { sdk } = createTestUiSdk('agistack.mcp', { fetch });
  render(<McpSettingsPanel sdk={sdk} />);
  expect(await screen.findByText('local docs')).toBeInTheDocument();
  expect(fetch.mock.calls.map(([path]) => path).sort()).toEqual(['/capabilities', '/servers']);
  expect(await screen.findByRole('alert')).toHaveTextContent('Management access unconfirmed');
  expect(screen.queryByRole('button', {name: 'Connect MCP'})).toBeNull();
  expect(screen.queryByRole('button', {name: 'Remove'})).toBeNull();
  expect(screen.queryByTestId('capabilities-summary')).toBeNull();
  expect(screen.queryByText('Test Connection')).toBeNull();
  expect(screen.queryByText('Rescan Workspace')).toBeNull();
});

it('filters callers by supported transport and removes writes immediately after capability changes', async () => {
  let can_manage = true;
  const host = createTestUiSdk('agistack.mcp', {
    fetch: async path => path === '/capabilities'
      ? { can_manage, transports: ['http', 'ws', 'invalid'], execd_modes: [] }
      : [{ name: 'docs', transport: 'http', enabled: true, tool_count: 3 }],
  });
  const local = createDraftStore();
  const sdk = {...host.sdk,drafts:{open:()=>local.port}};
  render(<McpSettingsPanel sdk={sdk} />);
  await addConnection();
  const select = await screen.findByLabelText('MCP transport');
  expect(Array.from(select.querySelectorAll('option'), o => o.value)).toEqual(['http', 'ws']);
  expect(screen.queryByLabelText('MCP command')).toBeNull();
  fireEvent.change(screen.getByLabelText('MCP server name'), {target: {value: 'before-revocation'}});
  fireEvent.change(screen.getByLabelText('MCP URL'), {target: {value: 'https://example.test/mcp'}});
  fireEvent.change(screen.getByLabelText('MCP bearer token'), {target: {value: 'test-only'}});
  fireEvent.change(select, {target: {value: 'ws'}});
  expect(screen.getByLabelText('MCP bearer token')).toHaveValue('');
  expect(local.saved.draft).toContain('before-revocation');
  can_manage = false;
  await act(async () => host.setScope({capabilityGeneration: 2}));
  expect(local.saved.draft).toBe('');
  expect(screen.getByText('docs')).toBeInTheDocument();
  expect(screen.getByText('Server list is read-only')).toBeInTheDocument();
  expect(screen.queryByLabelText('MCP transport')).toBeNull();
  expect(screen.queryByRole('button', {name: 'Reload'})).toBeNull();
  expect(screen.queryByRole('button', {name: 'Remove'})).toBeNull();
  can_manage = true;
  await act(async () => host.setScope({capabilityGeneration: 3}));
  await addConnection();
  expect(screen.getByLabelText('MCP server name')).toHaveValue('');
  expect(screen.getByLabelText('MCP URL')).toHaveValue('');
});

it('does not let a previous MCP grant complete into a new editor', async () => {
  let finish!: (data: unknown) => void;
  const host = createTestUiSdk('agistack.mcp', {
    fetch: async (path, init) => {
      if (path === '/capabilities') return { can_manage: true, transports: ['http'], execd_modes: [] };
      if (init?.method === 'POST') return new Promise(resolve => { finish = resolve; });
      return [];
    },
  });
  const { rerender } = render(<McpSettingsPanel sdk={host.sdk} />);
  await addConnection();
  fireEvent.change(await screen.findByLabelText('MCP server name'), {target: {value: 'old'}});
  fireEvent.change(screen.getByLabelText('MCP URL'), {target: {value: 'https://example.test/mcp'}});
  fireEvent.click(screen.getByRole('button', {name: 'Connect MCP'}));
  const next = createTestUiSdk('agistack.mcp', {
    fetch: async path => path === '/capabilities' ? { can_manage: true, transports: ['http'], execd_modes: [] } : [],
  });
  rerender(<McpSettingsPanel sdk={next.sdk} />);
  await addConnection();
  expect(await screen.findByLabelText('MCP server name')).toBeEnabled();
  fireEvent.change(screen.getByLabelText('MCP server name'), {target: {value: 'new'}});
  await act(async () => finish({ name: 'old', tool_count: 3 }));
  expect(screen.getByLabelText('MCP server name')).toHaveValue('new');
  expect(screen.queryByRole('status')).toBeNull();
});

it('disables connection fields and ignores the initial server list after connecting', async () => {
  let initial!: (data: unknown) => void;
  let connect!: (data: unknown) => void;
  let lists = 0;
  const server = { name: 'fresh', transport: 'http', enabled: true, tool_count: 3 };
  const { sdk } = createTestUiSdk('agistack.mcp', {
    fetch: async (path, init) => {
      if (path === '/capabilities') return { can_manage: true, transports: ['http', 'ws'], execd_modes: [] };
      if (init?.method === 'POST') return new Promise(resolve => { connect = resolve; });
      if (!lists++) return new Promise(resolve => { initial = resolve; });
      return [server];
    },
  });
  render(<McpSettingsPanel sdk={sdk} />);
  await addConnection();
  const name = await screen.findByLabelText('MCP server name');
  const url = screen.getByLabelText('MCP URL');
  const token = screen.getByLabelText('MCP bearer token');
  fireEvent.change(name, {target: {value: 'fresh'}});
  fireEvent.change(url, {target: {value: 'https://example.test/mcp'}});
  fireEvent.change(token, {target: {value: 'test-only'}});
  fireEvent.click(screen.getByRole('button', {name: 'Connect MCP'}));
  for (const field of [name, url, token, screen.getByLabelText('MCP transport')]) {
    expect(field).toBeDisabled();
  }
  expect(token).toHaveValue('');
  await act(async () => connect(server));
  expect(name).toBeEnabled();
  expect(screen.getByText('fresh')).toBeVisible();
  expect(screen.getByText('1 server · 3 tools')).toBeVisible();
  await act(async () => initial([]));
  expect(screen.getByText('fresh')).toBeVisible();
});

it.each([true, false, null])('checks removal once and reports the actual result %s', async removed => {
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path === '/capabilities') return { can_manage:true, transports:['http'], execd_modes:[] };
    if (init?.method === 'DELETE') {
      if (removed === null) throw Error('lost');
      return { name:'docs', removed };
    }
    return [{ name:'docs', transport:'http', enabled:true, tool_count:3, sidecar:false }];
  });
  const { sdk } = createTestUiSdk('agistack.mcp',{fetch});
  render(<McpSettingsPanel sdk={sdk} />);
  const button = await screen.findByRole('button',{name:'Delete configuration'});
  fireEvent.click(button);
  expect(screen.getByRole('dialog')).toHaveTextContent(/docs.*3 tools.*credentials/);
  expect(screen.getByText('Cancel')).toHaveFocus();
  fireEvent.keyDown(screen.getByRole('dialog'),{key:'Escape'});
  const writes = () => fetch.mock.calls.filter(([,init])=>init?.method==='DELETE');
  expect(writes()).toHaveLength(0);
  fireEvent.click(button);
  const submit = screen.getByRole('button',{name:'Delete server'});
  await act(async () => { fireEvent.click(submit); fireEvent.click(submit); });
  expect(writes()).toHaveLength(1);
  expect(writes()[0][0]).toBe('/servers/docs?sidecar=false');
  expect(screen.getByRole('status')).toHaveTextContent(removed === true ? /Deleted/ : removed === false ? /no longer exists/ : /unconfirmed/);
  expect(fetch.mock.calls.filter(([url])=>url==='/servers')).toHaveLength(2);
});

it('only offers to disconnect a live sidecar and forgets the prompt on revocation', async () => {
  let can_manage = true;
  const host = createTestUiSdk('agistack.mcp',{fetch: async path => path === '/capabilities'
    ? {can_manage, transports:['http'], execd_modes:[]} : [{name:'browser',sidecar:true,tool_count:2}]});
  render(<McpSettingsPanel sdk={host.sdk} />);
  fireEvent.click(await screen.findByRole('button',{name:'Disconnect'}));
  expect(screen.getByRole('dialog')).toHaveTextContent(/browser.*2 tools/);
  expect(screen.queryByText('Reload')).toBeNull();
  can_manage = false;
  await act(async () => host.setScope({capabilityGeneration:3}));
  expect(screen.queryByRole('dialog')).toBeNull();
});

it('only recovers the name and transport and never reconnects on reopen', async () => {
  const local = createDraftStore();
  let complete!: (data: unknown) => void;
  const post = vi.fn(() => new Promise(resolve => { complete = resolve; }));
  const host = createTestUiSdk('agistack.mcp', {fetch: async (path,init) => {
    if (path === '/capabilities') return {can_manage:true, transports:['stdio','http'],execd_modes:[]};
    return init?.method === 'POST' ? post() : [];
  }});
  const sdk = {...host.sdk,drafts:{open:()=>local.port}};
  const change = (name: string, value: string) =>
    fireEvent.change(screen.getByLabelText('MCP '+name),{target:{value}});
  const first = render(<McpSettingsPanel sdk={sdk}/>);
  await addConnection();
  await screen.findByLabelText('MCP server name');
  change('server name','资料库');
  change('command','private-launcher');
  change('args','--private-arg');
  change('transport','http');
  change('URL','https://private.invalid/mcp?key=test-only');
  change('bearer token','private-value');
  await waitFor(() => expect(local.saved.draft).toContain('资料库'));
  for (const [draft] of local.port.saveDraft.mock.calls) {
    expect(Object.keys(JSON.parse(draft)).sort()).toEqual(['name','transport']);
    expect(draft).not.toMatch(/private|test-only/);
  }
  first.unmount();
  const second = render(<McpSettingsPanel sdk={sdk}/>);
  await addConnection();
  await waitFor(()=>expect(screen.getByLabelText('MCP server name')).toHaveValue('资料库'));
  expect(screen.getByLabelText('MCP transport')).toHaveValue('http');
  expect(screen.getByLabelText('MCP URL')).toHaveValue('');
  expect(screen.getByLabelText('MCP bearer token')).toHaveValue('');
  change('transport','stdio');
  expect(screen.getByLabelText('MCP command')).toHaveValue('');
  expect(screen.getByLabelText('MCP args')).toHaveValue('');
  expect(post).not.toHaveBeenCalled();
  change('command','launcher');
  fireEvent.click(screen.getByRole('button',{name:'Connect MCP'}));
  second.unmount();
  render(<McpSettingsPanel sdk={sdk}/>);
  await addConnection();
  await waitFor(()=>expect(screen.getByLabelText('MCP server name')).toHaveValue('资料库'));
  change('server name','另一个服务');
  await act(async()=>complete({name:'资料库',tool_count:1}));
  expect(screen.getByLabelText('MCP server name')).toHaveValue('另一个服务');
  expect(local.saved.draft).toContain('另一个服务');
  change('command','launcher');
  fireEvent.click(screen.getByRole('button',{name:'Connect MCP'}));
  await act(async()=>complete({name:'另一个服务',tool_count:1}));
  expect(local.saved.draft).toBe('');
});

it('localizes argument positions and counts without changing the draft', () => {
  const change = vi.fn();
  const editor = (locale: string, rows: string[]) => (
    <ArgumentEditor value={{ rows }} disabled={false} label="argv" change={change}
      tr={(key, params) => lookupMcpMessage(locale, key, params)} />
  );
  const rows = ['input', '', ''];
  const view = render(editor('zh-CN', rows));
  expect(screen.getByLabelText('参数预览')).toHaveTextContent('3 个参数，第 2、3 项为空');
  expect(screen.getByLabelText('删除参数 3')).toBeEnabled();
  view.rerender(editor('en', rows));
  expect(screen.getByLabelText('Argument preview')).toHaveTextContent('3 arguments · #2, #3 empty');
  view.rerender(editor('en', ['input']));
  expect(screen.getByLabelText('Argument preview')).toHaveTextContent(/^1 argument$/);
  expect(change).not.toHaveBeenCalled();
});

it('previews argv boundaries without values, rejects invalid JSON and preserves literal rows', async () => {
  const post = vi.fn(async (_body: string) => ({name:'docs',tool_count:1}));
  const local = createDraftStore();
  const {sdk} = createTestUiSdk('agistack.mcp',{fetch:async (path,init) =>
    path==='/capabilities' ? {can_manage:true,transports:['stdio'],execd_modes:[]} :
      init?.method==='POST' ? post(String(init.body)) : []});
  render(<McpSettingsPanel sdk={{...sdk,drafts:{open:()=>local.port}}}/>);
  await addConnection();
  fireEvent.change(await screen.findByLabelText('MCP server name'),{target:{value:'docs'}});
  fireEvent.change(screen.getByLabelText('MCP command'),{target:{value:'reader'}});
  fireEvent.change(screen.getByLabelText('MCP args'),{target:{value:'--root'}});
  const click = (name:string)=>fireEvent.click(screen.getByRole('button',{name}));
  click('Add argument');
  fireEvent.change(screen.getByLabelText('Argument 2'),{target:{value:'/tmp/中文 "My Project"'}});
  click('Add argument');
  click('Add argument');
  click('Remove argument 4');
  click('Edit as JSON');
  const json = screen.getByLabelText('Argument array');
  expect(JSON.parse((json as HTMLTextAreaElement).value)).toEqual(['--root','/tmp/中文 "My Project"','']);
  for (const value of ['[','["--root",123]','["\\u0000"]','{}']) {
    fireEvent.change(json,{target:{value}});
    expect(screen.getByRole('alert')).toHaveTextContent(/array|argument/i);
    click('Connect MCP');
    expect(post).not.toHaveBeenCalled();
  }
  click('Cancel JSON edits');
  expect(screen.getByLabelText('Argument 2')).toHaveValue('/tmp/中文 "My Project"');
  click('Edit as JSON');
  const args = ['--root','/tmp/中文 "My Project"','','  private-value  '];
  fireEvent.change(screen.getByLabelText('Argument array'),{target:{value:JSON.stringify(args)}});
  click('Edit as rows');
  expect(screen.getByLabelText('Argument preview')).toHaveTextContent(/4 arguments.*3.*empty/);
  expect(screen.getByLabelText('Argument preview')).not.toHaveTextContent(/private-value/);
  expect(local.saved.draft).not.toMatch(/private-value|My Project/);
  click('Connect MCP');
  await waitFor(()=>expect(screen.getByLabelText('MCP args')).toHaveValue(''));
  expect(JSON.parse(post.mock.calls[0][0]).args).toEqual(args);
});

it('offers only a read retry if both deletion and reconciliation failed', async () => {
  let state = 'initial';
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path === '/capabilities') return { can_manage:true, transports:['http'], execd_modes:[] };
    if (init?.method === 'DELETE') state = 'offline';
    if (state === 'offline') throw Error('lost');
    return state === 'initial' ? [{name:'docs',transport:'http',enabled:true,tool_count:1}] : [];
  });
  const {sdk} = createTestUiSdk('agistack.mcp',{fetch});
  render(<McpSettingsPanel sdk={sdk}/>);
  fireEvent.click(await screen.findByRole('button',{name:'Delete configuration'}));
  await act(async () => fireEvent.click(screen.getByRole('button',{name:'Delete server'})));
  expect(screen.queryByRole('button',{name:'Delete configuration'})).toBeNull();
  expect(screen.getByRole('alert')).toHaveTextContent('Could not load MCP servers');
  expect(screen.getByRole('status')).toHaveTextContent(/unconfirmed/);
  state = 'recovered';
  await act(async () => fireEvent.click(screen.getByRole('button',{name:'Retry'})));
  expect(screen.queryByRole('alert')).toBeNull();
  expect(fetch.mock.calls.filter(([,init])=>init?.method)).toHaveLength(1);
  expect(fetch.mock.calls.filter(([path])=>path==='/servers')).toHaveLength(3);
});

it('does not expose a previous server after losing permission to read the list', async () => {
  let granted=true;
  const host=createTestUiSdk('agistack.mcp',{fetch:async path=>{
    if(path==='/capabilities')return {can_manage:granted,transports:['http'],execd_modes:[]};
    if(!granted)throw Object.assign(Error('denied'),{status:403});
    return [{name:'private-docs',enabled:true,transport:'http',tool_count:3}];
  }});
  render(<McpSettingsPanel sdk={host.sdk}/>);
  await screen.findByText('private-docs');
  await screen.findByRole('button',{name:'Delete configuration'});
  granted=false;
  await act(async()=>host.setScope({capabilityGeneration:1}));
  expect(screen.queryByText('private-docs')).toBeNull();
  expect(screen.queryByRole('button',{name:'Delete configuration'})).toBeNull();
});

it('preserves bearer token on same-origin URL path edits while clearing on origin or protocol change', async () => {
  const fetch = vi.fn(async (path: string) =>
    path === '/capabilities'
      ? { can_manage: true, transports: ['stdio', 'http', 'ws'], execd_modes: [] }
      : [],
  );
  const { sdk } = createTestUiSdk('agistack.mcp', { fetch });
  render(<McpSettingsPanel sdk={sdk} />);
  await addConnection();
  fireEvent.change(screen.getByLabelText('MCP transport'), { target: { value: 'http' } });
  const url = screen.getByLabelText('MCP URL');
  const token = screen.getByLabelText('MCP bearer token');
  fireEvent.change(url, { target: { value: 'https://example.test/mcp' } });
  fireEvent.change(token, { target: { value: 'keep-me-same-origin' } });
  fireEvent.change(url, { target: { value: 'https://example.test/mcp/v2' } });
  expect(token).toHaveValue('keep-me-same-origin');
  fireEvent.change(url, { target: { value: 'https://other.test/mcp/v2' } });
  expect(token).toHaveValue('');
});

it('auto-splits pasted stdio command lines into executable and args and formats timeouts in seconds', async () => {
  const fetch = vi.fn(async (path: string) => {
    if (path === '/capabilities') {
      return { can_manage: true, transports: ['stdio', 'http', 'ws'], execd_modes: [] };
    }
    return [
      { name: 'docs', transport: 'stdio', enabled: true, tool_count: 3, call_timeout_ms: 30000, sidecar: false },
    ];
  });
  const { sdk } = createTestUiSdk('agistack.mcp', { fetch });
  render(<McpSettingsPanel sdk={sdk} />);
  expect(await screen.findByText('Timeout: 30s')).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
  expect(screen.getByLabelText('MCP server name')).toHaveValue('docs');
  const commandInput = screen.getByLabelText('MCP command');
  fireEvent.change(commandInput, { target: { value: 'npx -y @modelcontextprotocol/server-filesystem /tmp' } });
  expect(commandInput).toHaveValue('npx');
  expect(screen.getByDisplayValue('-y')).toBeInTheDocument();
  expect(screen.getByDisplayValue('@modelcontextprotocol/server-filesystem')).toBeInTheDocument();
});


