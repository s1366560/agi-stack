import { readFileSync, readdirSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';
import { cleanup, renderHook } from '@testing-library/react';
import { parse } from 'smol-toml';
import { afterEach, expect, it, vi } from 'vitest';
import type { PluginUiSpec } from '@/generated/PluginUiSpec';
import type { UiLeaseDto } from '@/generated/UiLeaseDto';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import { useClientModule } from '@/host/useClientModule';
import { useSessionLease } from '@/host/sessionLease';
import { usePackageComposition } from './composition';

vi.mock('@/host/sessionLease', () => ({ useSessionLease: vi.fn(() => ({})) }));
vi.mock('@/host/useClientModule', () => ({ useClientModule: vi.fn() }));

afterEach(() => { cleanup(); vi.clearAllMocks(); });

const plugins = resolve(dirname(fileURLToPath(import.meta.url)), '../../../../../plugins');
const manifests = readdirSync(plugins).filter(id => id.startsWith('agistack.')).flatMap(id => {
  const raw = parse(readFileSync(resolve(plugins,id,'agistack-plugin.toml'),'utf8'));
  const ui = raw.ui as unknown as PluginUiSpec | undefined;
  if (!ui?.binding) return [];
  const required = (raw.compatibility as {required_capabilities?: string[]})?.required_capabilities;
  return [{id,ui,binding:ui.binding,oldClients:!required?.includes('ui:binding:v1')}];
});

it('ships signed bindings for all existing host integrations', () => {
  expect(manifests.map(m => m.binding.role).sort()).toEqual([
    'changes','chat','connections','model-selector','plan','resources','schedules',
    'standalone','team','workflows','workspace',
  ]);
});

it.each(manifests)('$id binds a local client module using its own authorized assembly', ({id,ui,binding,oldClients}) => {
  const selected = binding.target === 'view' ? ui.views.find(v => v.id === binding.key)
    : binding.target === 'slot' ? ui.slots.find(v => v.slot === binding.slot && v.id === binding.key)
      : ui.settings_view;
  const entry = selected?.entry;
  expect(entry).toBeTruthy();
  const url = '/api/v1/plugins/' + id + '/assets/' + entry + '?rev=' + 'a'.repeat(64);
  const moduleUrl = (v: {entry:string|null}) => v.entry === entry ? url : null;
  const assembly = {
    active_plugins:[id], parallel_plugins:[id], sandbox_plugins:ui.isolation === 'sandbox' ? [id] : [],
    surface_bindings:{[id]:binding},
    views:(ui.views ?? []).map(view => ({
      plugin_id:id, full_view_id:id + ':' + view.id, view, module_url:moduleUrl(view),
    })),
    slots:(ui.slots ?? []).map(slot => ({...slot, plugin_id:id, module_url:moduleUrl(slot)})),
    settings_sections:ui.settings_view ? [{
      plugin_id:id, settings_view:ui.settings_view, settings_module_url:moduleUrl(ui.settings_view),
    }] : [],
    commands:[],
  } as unknown as UiAssemblyDto;
  let publication = assembly;
  vi.mocked(useSessionLease).mockImplementation((plugin,entry) => {
    const lease = entry ? {
      entry, plugin_id:plugin, assembly:publication,
      graph:{plugins:[{plugin_id:plugin,sandbox:true,rev:'a'.repeat(64)}]},
    } as UiLeaseDto : undefined;
    return {lease,retry:vi.fn()};
  });
  const renders = renderHook((a:UiAssemblyDto) => usePackageComposition(a), { initialProps: assembly });
  const request = () => {
    const active = renders.result.current.status.filter(row => row.active);
    expect(active).toHaveLength(1);
    expect(active[0]).toMatchObject({id,denied:false,key:binding.key,entry});
    const load = vi.mocked(useClientModule).mock.calls.findLast(([owner]) => owner === id);
    const lease = vi.mocked(useSessionLease).mock.calls.findLast(([owner]) => owner === id);
    expect(load?.[1] ?? lease?.[1]).toBe(url);
    expect(load?.[8]).toBe(binding.provider);
    return [load?.[2],load?.[4],load?.[7],load?.[8]];
  };
  const signed = request();
  if (oldClients) {
    // First migration must also work on clients that ignore the new field.
    const legacy = {...assembly};
    delete legacy.surface_bindings;
    publication = legacy;
    renders.rerender(legacy);
    expect(request()).toEqual(signed);
  }
});
