import { cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { PluginUiBindingSpec } from '@/generated/PluginUiBindingSpec';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import { useClientModule } from '@/host/useClientModule';
import { usePackageComposition } from './composition';

vi.mock('@/host/useClientModule', () => ({
  useClientModule: vi.fn((_owner: string, url?: string) => url ? {component: () => null} : undefined),
}));

afterEach(() => { cleanup(); vi.unstubAllGlobals(); vi.clearAllMocks(); });

const owner = 'agistack.subagent-team';
const entry = '/api/v1/plugins/' + owner + '/assets/ui/client.mjs?rev=' + 'b'.repeat(64);
function assembly(key: string, url = entry, patch: Partial<PluginUiBindingSpec> = {}) {
  return {
    active_plugins: [owner], parallel_plugins: [owner], sandbox_plugins: [owner],
    surface_bindings: {[owner]: {version: 1, target:'view', role:'team', key, provider:'TeamProvider', ...patch}},
    views:[{plugin_id:owner,full_view_id:owner + ':' + key, view:{id:key,entry:'ui/client.mjs',renderer:'client_module'},module_url:url}],
    slots: [], settings_sections: [], commands: [], plugin_generations: {[owner]:'b'},
  } as unknown as UiAssemblyDto;
}

const loads = () => vi.mocked(useClientModule).mock.calls.filter(([id,url]) => id === owner && url);

it('selects the signed local key and keeps the old binding on its lease until a new document', async () => {
  const uuid = crypto.randomUUID();
  const rev = 'a'.repeat(64);
  const leased = '/api/v1/plugins/' + owner + '/leases/' + uuid + '/modules/' + rev + '/ui/client.mjs';
  let scope = '';
  const fetch = vi.fn(async (_path:string, init:RequestInit) => {
    if (init.method === 'DELETE') return new Response(null,{status:204});
    if (init.body) scope = JSON.parse(String(init.body)).scope;
    return Response.json({scope, plugin_id:owner, lease_id:uuid, entry:leased,
      generation:'a', expires_at_ms:Date.now()+86_400_000,
      graph:{plugins:[{plugin_id:owner,rev,sandbox:true,external_imports:[],entries:[leased]}]},
      assembly:assembly('roster', leased)});
  });
  vi.stubGlobal('fetch', fetch);
  const ui = renderHook((publication: UiAssemblyDto) => usePackageComposition(publication,null,'authority'),
    {initialProps: assembly('roster', entry.replace('b'.repeat(64),rev))});
  await waitFor(() => expect(ui.result.current.retained[0]?.view).toBe(owner + ':roster'));
  // A metadata-only update may leave the module digest unchanged.
  ui.rerender(assembly('agents', entry.replace('b'.repeat(64),rev)));
  expect(ui.result.current.pageUpdates).toEqual([owner]);
  ui.rerender(assembly('agents'));
  expect(ui.result.current.retained[0]?.view).toBe(owner + ':roster');
  expect(ui.result.current.pageUpdates).toEqual([owner]);
  // Rollback to the legacy declaration while the page is still pinned.
  const rollback = assembly('team');
  delete rollback.surface_bindings;
  ui.rerender(rollback);
  expect(ui.result.current.retained[0]?.view).toBe(owner + ':roster');
  expect(fetch.mock.calls.filter(([path]) => !path.endsWith('/renew'))).toHaveLength(1);
  expect(loads().length).toBeGreaterThan(0);
  for (const args of loads()) {
    expect(args[1]).toBe(leased);
    expect(args[2]).toBe('roster');
    expect(args.at(-1)).toBe('TeamProvider');
  }
});

it.each([
  { role: 'chat' }, { provider: 'LlmProvider' }, { version: 2 }, { target:'settings' as const },
  { key: 'missing' }, { key: 'other:view' }, { slot:'header.actions' },
])('refuses mismatched package binding %o without trying a legacy target', patch => {
  const fetch = vi.fn();
  vi.stubGlobal('fetch',fetch);
  const ui = renderHook(() => usePackageComposition(assembly('team',entry,patch),null,'owner'));
  expect(ui.result.current.visible).toEqual([]);
  expect(ui.result.current.unavailable[0]?.denied).toBe(true);
  expect(loads()).toHaveLength(0);
  expect(fetch).not.toHaveBeenCalled();
});

it('does not let a different plugin claim a host surface or an inherited provider', () => {
  const forged = assembly('team');
  forged.active_plugins = ['other'];
  forged.surface_bindings = {other:forged.surface_bindings![owner]};
  forged.views[0].plugin_id = 'other';
  const fetch = vi.fn();
  vi.stubGlobal('fetch',fetch);
  const ui = renderHook(() => usePackageComposition(forged));
  expect(ui.result.current.retained).toEqual([]);
  expect(loads()).toHaveLength(0);
  expect(fetch).not.toHaveBeenCalled();
});


it.each(['missing grant','foreign URL','missing entry','unsandboxed'])(
  'requires an authorized local module before a lease request (%s)', reason => {
    const published = assembly('team');
    if (reason === 'missing grant') published.views[0].module_url = null;
    if (reason === 'foreign URL') published.views[0].module_url = entry.replace(owner,'another.plugin');
    if (reason === 'missing entry') published.views[0].view.entry = null;
    if (reason === 'unsandboxed') published.sandbox_plugins = [];
    const fetch = vi.fn();
    vi.stubGlobal('fetch',fetch);
    const ui = renderHook(() => usePackageComposition(published));
    expect(ui.result.current.unavailable[0]?.denied).toBe(true);
    expect(loads()).toHaveLength(0);
    expect(fetch).not.toHaveBeenCalled();
  });

it('keeps legacy leases on upgrade, then drops the old module when access is revoked',async () => {
  const uuid = crypto.randomUUID();
  const rev = 'b'.repeat(64);
  const leased = '/api/v1/plugins/' + owner + '/leases/' + uuid + '/modules/' + rev + '/ui/client.mjs';
  const legacy = (url:string) => {
    const old = assembly('team',url);
    delete old.surface_bindings;
    return old;
  };
  const fetch = vi.fn(async (_path:string, init:RequestInit) => {
    if (init.method === 'DELETE') return new Response(null,{status:204});
    return Response.json({scope:JSON.parse(String(init.body)).scope, plugin_id:owner, lease_id:uuid, entry:leased,
      generation:'b', expires_at_ms:Date.now()+86_400_000,
      graph:{plugins:[{plugin_id:owner,rev,sandbox:true,external_imports:[],entries:[leased]}]},
      assembly:legacy(leased)});
  });
  vi.stubGlobal('fetch',fetch);
  const ui = renderHook((publication:UiAssemblyDto) => usePackageComposition(publication,null,'authority'),
    {initialProps:legacy(entry)});
  await waitFor(() => expect(ui.result.current.retained[0]?.view).toBe(owner + ':team'));
  ui.rerender(assembly('roster'));
  expect(ui.result.current.retained[0]?.view).toBe(owner + ':team');
  expect(ui.result.current.pageUpdates).toEqual([owner]);
  const denied = assembly('roster');
  denied.views[0].module_url = null;
  ui.rerender(denied);
  expect(ui.result.current.retained).toEqual([]);
  expect(ui.result.current.unavailable[0]?.denied).toBe(true);
  expect(fetch.mock.calls.filter(([,init]) => init.method === 'DELETE')).toHaveLength(1);
  for (const args of loads()) expect(args[2]).toBe('team');
});
