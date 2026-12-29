import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import type { PluginSettingsViewProps } from '@agistack/plugin-ui-sdk';
import { CloudSandboxSettingsView } from './client';

it('keeps cloud sandbox failover distinct from the chat execution target', async () => {
  const scope = { locale: 'zh-CN' };
  const status = {
    active_provider: 'cubesandbox', lifecycle: 'per_session', idle_timeout_secs: 600,
    allow_internet_access: false, cubesandbox_api_url: 'https://cube.example',
    cubesandbox_domain: 'old.example', cubesandbox_proxy_node_ip: '', cubesandbox_proxy_port: 80,
    cubesandbox_template_id: 'base', docker_image: 'image',
    fallback_enabled: true, fallback_provider: 'docker', effective_provider: 'cubesandbox', degraded: false,
  };
  const props = { sdk: {
    scope: { getSnapshot: () => scope, subscribe: () => () => {} },
    routes: { fetch: async (path: string) => path === '/status' ? { ...status } : { providers: [], sandboxes: [] } },
  } } as unknown as PluginSettingsViewProps;
  const view = render(<CloudSandboxSettingsView {...props}/>);
  await screen.findByText('云沙箱使用主提供方');
  status.degraded = true;
  status.effective_provider = 'docker';
  fireEvent.click(screen.getByRole('button', { name: '刷新' }));
  expect((await screen.findByRole('status')).textContent).toContain('云沙箱已从 cubesandbox 切换到备用提供方 docker');
  view.unmount();
});

it('keeps edits made while saving and restores only ordinary fields on restart', async () => {
  const scope = { locale: 'en' };
  let draft = '';
  let finish!: () => void;
  const configure = vi.fn(() => new Promise<void>(resolve => { finish = resolve; }));
  const status = {
    active_provider: 'cubesandbox', lifecycle: 'per_session', idle_timeout_secs: 600,
    allow_internet_access: false, cubesandbox_api_url: 'https://cube.example',
    cubesandbox_domain: 'old.example', cubesandbox_proxy_node_ip: '', cubesandbox_proxy_port: 80,
    cubesandbox_template_id: 'base', docker_image: 'image',
  };
  const props = { sdk: {
    scope: { getSnapshot: () => scope, subscribe: () => () => {} },
    routes: { fetch: async (path: string) => {
      if (path === '/configure') return configure();
      if (path === '/status') return status;
      return { providers: [], sandboxes: [] };
    } },
    drafts: { open: () => ({
      load: async () => ({ draft, operations: [] }),
      saveDraft: async (value: string) => { draft = value; },
      clearDraft: async () => { draft = ''; },
    }) },
  } } as unknown as PluginSettingsViewProps;
  const view = render(<CloudSandboxSettingsView {...props}/>);
  const field = await screen.findByDisplayValue('old.example');
  const key = () => screen.getByPlaceholderText('Leave blank to keep existing') as HTMLInputElement;
  const submit = screen.getByRole('button', { name: /Apply/ }) as HTMLButtonElement;
  const type = (input: HTMLElement, value: string) => fireEvent.change(input, { target: { value } });
  type(field, 'first.example');
  type(key(), 'excluded-first');
  fireEvent.click(submit);
  expect(configure).toHaveBeenCalledOnce();
  type(field, 'second.example');
  type(key(), 'excluded-second');
  await act(async () => finish());
  await waitFor(() => expect(submit.disabled).toBe(false));
  expect(key().value).toBe('excluded-second');
  expect(screen.getByDisplayValue('second.example')).toBe(field);
  type(screen.getByDisplayValue('https://cube.example'), 'https://cube.example/?token=excluded');
  expect(draft).not.toContain('excluded');
  view.unmount();
  const restored = render(<CloudSandboxSettingsView {...props}/>);
  await screen.findByDisplayValue('second.example');
  expect(key().value).toBe('');
  expect(configure).toHaveBeenCalledOnce();
  restored.unmount();
});

it('labels the actual connection, invalidates stale probes and never applies a draft',async()=>{
  const scope={locale:'en'};
  const status={
    active_provider:'cubesandbox',lifecycle:'per_session',idle_timeout_secs:600,
    allow_internet_access:false,cubesandbox_api_url:'http://original.test',
    cubesandbox_domain:'cube.app',cubesandbox_proxy_node_ip:'',cubesandbox_proxy_port:80,
    cubesandbox_template_id:'base',docker_image:'image',
  };
  let finish!:(v:unknown)=>void;
  const fetch=vi.fn(async (path:string,init?:RequestInit)=>{
    if(path==='/test')return init?.body ? new Promise(resolve=>{finish=resolve;})
      : {provider_id:'cubesandbox',target:'http://original.test',healthy:true,draft:false,latency_ms:2};
    if(path==='/status')return status;
    return {providers:[],sandboxes:[]};
  });
  const props={sdk:{scope:{getSnapshot:()=>scope,subscribe:()=>()=>{}},routes:{fetch}}} as unknown as PluginSettingsViewProps;
  const view=render(<CloudSandboxSettingsView {...props}/>);
  const field=await screen.findByDisplayValue('http://original.test');
  const click=(name:string)=>fireEvent.click(screen.getByRole('button',{name}));
  click('Check current connection');
  await screen.findByText(/Current.*cubesandbox.*original.test.*Connected/);
  fireEvent.change(field,{target:{value:'http://edited.test'}});
  expect(screen.queryByText(/Connected/)).toBeNull();
  click('Test unsaved configuration');
  expect(JSON.parse(String(fetch.mock.calls.at(-1)?.[1]?.body))).toMatchObject({
    active_provider:'cubesandbox',cubesandbox_api_url:'http://edited.test',
  });
  const response={provider_id:'cubesandbox',target:'http://edited.test',draft:true,healthy:false,latency_ms:3};
  await act(async()=>finish(response));
  expect(screen.getByText(/Unsaved.*cubesandbox.*edited.test.*Connection failed/)).toBeTruthy();
  click('Test unsaved configuration');
  fireEvent.change(field,{target:{value:'http://another.test'}});
  await act(async()=>finish({...response,healthy:true}));
  expect(screen.queryByText(/Connected|Connection failed/)).toBeNull();
  click('Test unsaved configuration');
  await act(async()=>finish({...response,draft:false,healthy:true}));
  expect(screen.queryByText(/Connected/)).toBeNull();
  expect(screen.getByRole('alert')).toBeTruthy();
  expect(fetch.mock.calls.some(([path])=>path==='/configure')).toBe(false);
  view.unmount();
});

it('discards pending configuration, credentials and late responses after changing project', async () => {
  let complete!: () => void;
  const create = (project: string) => {
    const scope = {locale:'en'};
    const read = vi.fn(async (path: string) => {
      if (path === '/configure') return new Promise<void>(r => { complete = r; });
      if (path === '/status') return {
        active_provider: 'cubesandbox', lifecycle: 'per_session', idle_timeout_secs: 600,
        allow_internet_access: false, cubesandbox_api_url: 'https://'+project+'.example',
        cubesandbox_domain: project+'.example', cubesandbox_proxy_node_ip: '', cubesandbox_proxy_port: 80,
        cubesandbox_template_id: 'base', docker_image: 'image',
      };
      return { providers: [], sandboxes: [] };
    });
    const props = {sdk: {
      auth: {getPrincipal: () => ({tenant_id:'tenant',user_id:'user',project_id:project})},
      scope: {getSnapshot: () => scope,subscribe: () => () => {}},
      routes: {fetch: read},
    }} as unknown as PluginSettingsViewProps;
    return {read,props};
  };
  const first=create('first');
  const second=create('second');
  const view = render(<CloudSandboxSettingsView {...first.props}/>);
  const key = () => screen.getByPlaceholderText('Leave blank to keep existing') as HTMLInputElement;
  fireEvent.change(await screen.findByDisplayValue('first.example'), {target:{value:'old-draft'}});
  fireEvent.change(key(), {target:{value:'synthetic-only'}});
  fireEvent.click(screen.getByRole('button',{name:/Apply/}));
  await act(async () => view.rerender(<CloudSandboxSettingsView {...second.props}/>));
  expect(key().value).toBe('');
  expect(screen.queryByDisplayValue('old-draft')).toBeNull();
  fireEvent.change(await screen.findByDisplayValue('second.example'), {target:{value:'new-draft'}});
  await act(async () => complete());
  expect(screen.getByDisplayValue('new-draft')).toBeTruthy();
  expect(first.read.mock.calls.filter(([path]) => path === '/status')).toHaveLength(1);
  view.unmount();
});

it('removes protected configuration and clears the entered key when read access is revoked', async () => {
  const scope={locale:'en'};
  let denied=false;
  const read=vi.fn(async(path:string)=>{
    if (denied) throw Object.assign(Error('private diagnostic'),{status:403});
    if (path==='/status') return {
      active_provider:'cubesandbox',lifecycle:'per_session',idle_timeout_secs:600,
      allow_internet_access:false,cubesandbox_api_url:'https://hidden.example',
      cubesandbox_domain:'restricted.example',cubesandbox_proxy_node_ip:'',cubesandbox_proxy_port:80,
      cubesandbox_template_id:'base',docker_image:'image',
    };
    return {providers:[],sandboxes:[{sandbox_id:'private-instance',provider_id:'cubesandbox',state:'running'}]};
  });
  const props={sdk:{routes:{fetch:read},scope:{getSnapshot:()=>scope,subscribe:()=>()=>{}}}} as unknown as PluginSettingsViewProps;
  const view=render(<CloudSandboxSettingsView {...props}/>);
  await screen.findByDisplayValue('restricted.example');
  const key=()=>screen.getByPlaceholderText('Leave blank to keep existing') as HTMLInputElement;
  fireEvent.change(key(),{target:{value:'temporary-test-only'}});
  denied=true;
  const refresh=screen.getByRole('button',{name:'Refresh'});
  await act(async()=>fireEvent.click(refresh));
  expect(screen.queryByDisplayValue('restricted.example')).toBeNull();
  expect(screen.queryByDisplayValue('temporary-test-only')).toBeNull();
  expect(screen.queryByText(/private-instance/)).toBeNull();
  denied=false;
  await act(async()=>fireEvent.click(refresh));
  expect(key().value).toBe('');
  expect(read.mock.calls.some(([path])=>path==='/configure')).toBe(false);
  view.unmount();
});

it('isolates old edits after a target change, guards unsaved data and hides comparisons on revocation', async () => {
  let draft = JSON.stringify({cubeDomain:'legacy.example'});
  let denied = false;
  let guard!: () => boolean | string;
  const scope = {locale:'en'};
  const status = {
    active_provider:'cubesandbox',lifecycle:'per_session',idle_timeout_secs:600,
    allow_internet_access:false,cubesandbox_api_url:'https://original.example',
    cubesandbox_domain:'current.example',cubesandbox_proxy_node_ip:'',cubesandbox_proxy_port:80,
    cubesandbox_template_id:'base',docker_image:'image',
  };
  const read = vi.fn(async (path:string) => {
    if (denied) throw Object.assign(Error(),{status:403});
    return path==='/status' ? {...status} : {providers:[],sandboxes:[]};
  });
  const props = {
    registerCloseGuard: (fn:()=>boolean) => { guard = fn; return () => {}; },
    sdk: {
      scope:{getSnapshot:()=>scope, subscribe:()=>()=>{}},routes:{fetch:read},
      drafts:{open:()=>({
        load:async()=>({draft,operations:[]}),
        saveDraft:async(value:string)=>{draft=value;},
        clearDraft:async()=>{draft='';},
      })},
    },
  } as unknown as PluginSettingsViewProps;
  const first = render(<CloudSandboxSettingsView {...props}/>);
  fireEvent.change(await screen.findByDisplayValue('legacy.example'), {target:{value:'edited.example'}});
  expect(guard()).not.toBe(true);
  await waitFor(()=>expect(guard()).toBe(true));
  fireEvent.change(screen.getByPlaceholderText('Leave blank to keep existing'),{target:{value:'synthetic-only'}});
  expect(guard()).not.toBe(true);
  expect(draft).not.toMatch(/synthetic-only|original.example|current.example/);
  first.unmount();
  status.cubesandbox_api_url='https://replacement.example';
  const second = render(<CloudSandboxSettingsView {...props}/>);
  await screen.findByText('edited.example');
  expect(screen.getByDisplayValue('current.example')).toBeTruthy();
  const apply = screen.getByRole('button',{name:/Apply/}) as HTMLButtonElement;
  expect(apply.disabled).toBe(true);
  fireEvent.click(apply);
  expect(read.mock.calls.some(([path])=>path==='/configure')).toBe(false);
  const refresh = screen.getByRole('button',{name:'Refresh'});
  denied=true;
  await act(async()=>fireEvent.click(refresh));
  expect(screen.queryByText('edited.example')).toBeNull();
  denied=false;
  await act(async()=>fireEvent.click(refresh));
  fireEvent.click(screen.getByRole('button',{name:/Edit current configuration/}));
  fireEvent.change(screen.getByDisplayValue('current.example'), {target:{value:'fresh.example'}});
  await waitFor(()=>expect(draft).toContain('fresh.example'));
  expect(draft).not.toMatch(/edited.example|replacement.example/);
  fireEvent.change(screen.getByDisplayValue('https://replacement.example'),
    {target:{value:'https://replacement.example/?token=excluded'}});
  await act(async()=>{});
  expect(draft).not.toContain('excluded');
  expect(guard()).not.toBe(true);
  second.unmount();
  status.idle_timeout_secs=900;
  const third = render(<CloudSandboxSettingsView {...props}/>);
  await screen.findByText('fresh.example');
  expect(screen.getByDisplayValue('current.example')).toBeTruthy();
  expect((screen.getByRole('button',{name:/Apply/}) as HTMLButtonElement).disabled).toBe(true);
  third.unmount();
});

function sandboxStorage(persistence: string, supported: boolean | undefined = true) {
  const scope = { locale: 'en' };
  const configure = vi.fn();
  const status = {
    active_provider: 'cubesandbox', lifecycle: 'per_session', idle_timeout_secs: 600,
    allow_internet_access: false, cubesandbox_api_url: 'https://cube.example',
    cubesandbox_domain: 'cube.example', cubesandbox_proxy_node_ip: '', cubesandbox_proxy_port: 80,
    cubesandbox_template_id: 'base', docker_image: 'image', persistence_mode: persistence,
    durable_workspace_supported: persistence === 'durable_volume',
  };
  const providers = [
    { provider_id: 'cubesandbox', display_name: 'Cube', capabilities: {
      supports_volumes: true, supports_durable_workspace: supported,
    } },
    { provider_id: 'docker', display_name: 'Docker', capabilities: {
      supports_volumes: false, supports_durable_workspace: false,
    } },
  ];
  const props = { sdk: {
    scope: { getSnapshot: () => scope, subscribe: () => () => {} },
    routes: { fetch: async (path: string, init?: RequestInit) => {
      if (path === '/configure') return configure(JSON.parse(String(init?.body)));
      if (path === '/status') return status;
      return { providers, sandboxes: [] };
    } },
  } } as unknown as PluginSettingsViewProps;
  return { ...render(<CloudSandboxSettingsView {...props}/>), configure };
}

it('offers durable storage only for a provider that reports both volume capabilities', async () => {
  const page = sandboxStorage('ephemeral_local_dev');
  const select = await screen.findByLabelText('Cloud sandbox provider');
  expect(screen.queryByRole('option', { name: /Durable volume/i })).toBeTruthy();
  fireEvent.change(select, { target: { value: 'docker' } });
  expect(screen.queryByRole('option', { name: /Durable volume/i })).toBeNull();
  expect(page.configure).not.toHaveBeenCalled();
  page.unmount();
  const unsupported = sandboxStorage('ephemeral_local_dev', false);
  await screen.findByLabelText('Cloud sandbox provider');
  expect(screen.queryByRole('option', { name: /Durable volume/i })).toBeNull();
  unsupported.unmount();
});

it('keeps a durable draft during a provider conflict and requires explicit acknowledgement to downgrade', async () => {
  const page = sandboxStorage('durable_volume');
  const select = await screen.findByLabelText('Cloud sandbox provider');
  const storage = screen.getByLabelText('Workspace Persistence Mode') as HTMLSelectElement;
  const submit = screen.getByRole('button', { name: /Apply/ }) as HTMLButtonElement;
  fireEvent.change(select, { target: { value: 'docker' } });
  expect(screen.getByRole('alert').textContent).toContain('docker');
  expect(storage.value).toBe('durable_volume');
  expect(submit.disabled).toBe(true);
  fireEvent.click(submit);
  expect(page.configure).not.toHaveBeenCalled();
  fireEvent.change(select, { target: { value: 'cubesandbox' } });
  expect(storage.value).toBe('durable_volume');
  expect(submit.disabled).toBe(false);
  fireEvent.change(storage, { target: { value: 'ephemeral_local_dev' } });
  expect(submit.disabled).toBe(true);
  fireEvent.click(screen.getByRole('checkbox', { name: /temporary storage/i }));
  expect(submit.disabled).toBe(false);
  fireEvent.change(select, { target: { value: 'docker' } });
  expect(submit.disabled).toBe(true);
  expect(page.configure).not.toHaveBeenCalled();
  page.unmount();
});

it('retains the requested durability when a successful write reads back as temporary', async () => {
  const page = sandboxStorage('ephemeral_local_dev');
  const storage = await screen.findByLabelText('Workspace Persistence Mode') as HTMLSelectElement;
  fireEvent.change(storage, {target:{value:'durable_volume'}});
  const submit = screen.getByRole('button',{name:/Apply/}) as HTMLButtonElement;
  await act(async () => fireEvent.click(submit));
  expect(page.configure).toHaveBeenCalledOnce();
  expect(page.configure).toHaveBeenCalledWith(expect.objectContaining({persistence_mode:'durable_volume'}));
  expect(screen.getByRole('alert').textContent).toContain('unconfirmed');
  expect(submit.disabled).toBe(true);
  expect(storage.value).toBe('durable_volume');
  page.unmount();
});

it('shows idle timeout for cubesandbox and provides inline refresh inside write-error alerts', async () => {
  const page = sandboxStorage('ephemeral_local_dev');
  const timeout = await screen.findByLabelText('Idle Timeout (seconds)');
  expect((timeout as HTMLInputElement).value).toBe('600');
  fireEvent.change(timeout, { target: { value: '900' } });
  expect((timeout as HTMLInputElement).value).toBe('900');
  page.configure.mockRejectedValueOnce(new Error('network timeout'));
  fireEvent.click(screen.getByRole('button', { name: /Apply/ }));
  const alert = await screen.findByRole('alert');
  const inlineRefresh = within(alert).getByTestId('sandbox-error-refresh');
  fireEvent.click(inlineRefresh);
  await waitFor(() => expect(screen.queryByTestId('sandbox-error-refresh')).toBeNull());
  page.unmount();
});

