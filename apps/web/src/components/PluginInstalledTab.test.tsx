import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';

import { installedBundles, installedCount } from './PluginInstalledBundles';
import { PluginInstalledTab } from './PluginInstalledTab';
import type { InstalledPluginDto } from '@/generated/InstalledPluginDto';
import { localeRuntime } from '@/i18n/localeRuntime';

const plugin: InstalledPluginDto = {
  id: 'demo.metrics', name: 'Metrics', description: 'Text metrics', version: '1.0.0',
  kind: 'wasm_module', source: 'local:/tmp/demo.agipkg', state: 'active',
  enabled: true, listed_by_default: true, can_uninstall: true, last_error: null,
  provides: [], dependencies: [], dependents: ['demo.client'], tools: [],
  permissions_required: [], permissions_granted: [], declared_permissions: [],
  routes: [], ui_views: [], ui_slots: [], ui_commands: [],
  settings_scope: 'tenant', config_schema: null, ui_schema: {}, secret_fields: [], config: {},
  compatibility: {
    state: 'compatible', host_api_version: '0.2.0', required_engine: null,
    current_platform: 'macos', reason: null,
  },
};

afterEach(() => {
  act(() => localeRuntime.setLocale('en'));
});

it('drops completed updates from the batch count when the installed versions refresh', () => {
  const other = { ...plugin, id: 'demo.other' };
  const props = {
    access: { can_manage_plugins: true, can_manage_grants: true },
    onToggle: vi.fn(), onUpdatePermissions: vi.fn(), onUpdate: vi.fn(),
    onUpdateAll: vi.fn(), onUninstall: vi.fn(),
    updates: [plugin, other].map(p => ({
      plugin_id: p.id, name: p.name, current_version: p.version, latest_version: '1.1.0',
      index_id: 'official', source: p.source, is_major_update: false,
      signer_matches_installed: true, compatibility: p.compatibility, available_versions: ['1.1.0'],
    })),
  };
  const { rerender } = render(<PluginInstalledTab {...props} plugins={[plugin, other]} />);
  expect(screen.getByText('Update All (2)')).toBeVisible();
  rerender(<PluginInstalledTab {...props} plugins={[{ ...plugin, version: '1.1.0' }, other]} />);
  expect(screen.getByText('Update All (1)')).toBeVisible();
  expect(screen.queryByTestId('update-available-' + plugin.id)).toBeNull();
});

it('translates installed plugin controls without losing a pending permission grant', async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  render(
    <PluginInstalledTab
      plugins={[{...plugin, permissions_optional: ['event:publish:demo.*']}]}
      access={{ can_manage_plugins: true, can_manage_grants: true }}
      patchRevision={9}
      onToggle={vi.fn()}
      onUpdatePermissions={save}
      onUpdate={vi.fn()}
      onCheckUpdates={vi.fn()}
      onUninstall={vi.fn()}
    />,
  );
  fireEvent.click(screen.getByText('Compiled WASM (1)'));
  fireEvent.click(screen.getByText('Metrics'));
  fireEvent.click(screen.getByText('Advanced'));
  fireEvent.click(screen.getByText('Permissions'));
  const grant = 'updated';
  for (const value of ['*','../other','bad name','event:publish:other']) {
    fireEvent.change(screen.getByLabelText('Add capability grant for demo.metrics'), { target: { value } });
    expect(screen.getByText('Add')).toBeDisabled();
  }
  fireEvent.change(screen.getByLabelText('Add capability grant for demo.metrics'), { target: { value: grant } });
  act(() => localeRuntime.setLocale('zh-CN'));

  expect(screen.getByText('编译型 WASM（1）')).toBeVisible();
  expect(screen.getByText('检查更新')).toBeVisible();
  expect(screen.getByText('运行中')).toBeVisible();
  expect(screen.getByText('级联停用（1）')).toHaveAttribute('title', '停用此插件及依赖它的 1 个插件');
  expect(screen.getByText(/本地：\/tmp\/demo\.agipkg/)).toBeVisible();
  expect(screen.getByText('卸载')).toBeVisible();
  expect(screen.getByLabelText('为 demo.metrics 添加权限')).toHaveValue(grant);
  fireEvent.click(screen.getByText('添加'));
  await act(async () => { fireEvent.click(screen.getByText('保存权限')); });
  expect(save).toHaveBeenCalledWith(plugin.id, ['event:publish:demo.updated'], 9);
});

it('includes optional notification grants in the installed permission count', () => {
  render(<PluginInstalledTab
    plugins={[{ ...plugin, permissions_required: ['ui:view'], permissions_optional: ['ui:notify'],
      permissions_granted: ['ui:view', 'ui:notify'] }]}
    access={{ can_manage_grants: true }}
    onToggle={vi.fn()} onUpdatePermissions={vi.fn()} onUpdate={vi.fn()} onUninstall={vi.fn()} />);
  fireEvent.click(screen.getByText('Metrics'));
  expect(screen.getByText('2/2')).toBeVisible();
});

it('names identical plugins by target and restores the exact action after a reorder', () => {
  const twin = { ...plugin, id: 'demo.twin' };
  const props = {
    access: { can_manage_plugins: true, can_manage_grants: true }, patchRevision: 7,
    onToggle: vi.fn(), onUpdatePermissions: vi.fn(), onUpdate: vi.fn(), onUninstall: vi.fn(),
  };
  const app = render(<PluginInstalledTab {...props} plugins={[plugin, twin]} />);
  const button = screen.getByRole('button', {name: /Disable.*Metrics.*demo.twin/});
  button.focus();
  fireEvent.click(button);
  expect(screen.getByRole('dialog', {name:/Disable.*Metrics.*demo.twin/})).toBeVisible();
  app.rerender(<PluginInstalledTab {...props} plugins={[twin, plugin]} />);
  act(() => localeRuntime.setLocale('zh-CN'));
  const confirmation = screen.getByRole('dialog', { name:/停用.*Metrics.*demo.twin/ });
  expect(within(confirmation).getByRole('button', {name:/停用.*Metrics.*demo.twin/})).toBeVisible();
  fireEvent.click(within(confirmation).getByRole('button', {name:'取消'}));
  expect(button).toHaveFocus();
  expect(button).toHaveAccessibleName(/停用.*Metrics.*demo.twin/);
  fireEvent.click(screen.getByTestId('details-demo.metrics'));
  expect(screen.getByTestId('edit-perms-demo.metrics')).toHaveAccessibleName(/权限.*Metrics.*demo.metrics/);
  expect(screen.getByTestId('cascade-disable-demo.metrics')).toHaveAccessibleName(/级联停用.*Metrics.*demo.metrics/);
  expect(props.onToggle).not.toHaveBeenCalled();
});

it('warns about running terminals only for the affected providers, including cascading disables', () => {
  const provider = { ...plugin, id:'demo.client', name:'Shells', provides:['capability:terminals'], dependents:[] };
  const actions = {
    access: { can_manage_plugins: true, can_manage_grants: true }, patchRevision: 7,
    onToggle: vi.fn(), onUpdatePermissions: vi.fn(), onUpdate: vi.fn(), onUninstall: vi.fn(),
  };
  render(<PluginInstalledTab {...actions} plugins={[plugin, provider]} />);
  fireEvent.click(screen.getByRole('button', {name: /Disable.*Metrics/}));
  expect(screen.getByRole('dialog')).not.toHaveTextContent(/terminal processes/);
  fireEvent.click(within(screen.getByRole('dialog')).getByText('Cancel'));
  fireEvent.click(screen.getByTestId('details-demo.metrics'));
  fireEvent.click(screen.getByTestId('cascade-disable-demo.metrics'));
  expect(screen.getByRole('dialog')).toHaveTextContent(/terminal processes/);
  fireEvent.click(within(screen.getByRole('dialog')).getByText('Cancel'));
  fireEvent.click(screen.getByTestId('details-demo.client'));
  fireEvent.click(screen.getByText('Advanced'));
  fireEvent.click(screen.getByRole('button', {name:/Uninstall.*Shells/}));
  const dialog = screen.getByRole('dialog');
  expect(dialog).toHaveTextContent('removes the package and settings, revokes access, and clears credentials');
  expect(dialog).toHaveTextContent('Stored plugin data is kept until you delete it separately');
  expect(dialog).toHaveTextContent(/terminal processes/);
  fireEvent.click(within(dialog).getByText('Cancel'));
  expect(actions.onUninstall).not.toHaveBeenCalled();
  expect(actions.onToggle).not.toHaveBeenCalled();
});

it('hides unlisted system plugins by default unless failed or updatable, with a one-click reveal toggle', () => {
  const plumbing: InstalledPluginDto = {
    ...plugin,
    id: 'agistack.rightbar',
    name: 'Rightbar Plumbing',
    listed_by_default: false,
  };
  const failedPlumbing: InstalledPluginDto = {
    ...plugin,
    id: 'agistack.ptc-wasm',
    name: 'PTC Engine',
    listed_by_default: false,
    state: 'failed',
    last_error: 'boot failed',
  };
  const props = {
    access: { can_manage_plugins: true, can_manage_grants: true },
    onToggle: vi.fn(),
    onUpdatePermissions: vi.fn(),
    onUpdate: vi.fn(),
    onUninstall: vi.fn(),
  };

  render(<PluginInstalledTab {...props} plugins={[plugin, plumbing, failedPlumbing]} />);

  expect(screen.getByTestId('installed-plugin-demo.metrics')).toBeVisible();
  expect(screen.queryByTestId('installed-plugin-agistack.rightbar')).toBeNull();
  // Failed system plugins remain visible automatically so users can diagnose issues.
  expect(screen.getByTestId('installed-plugin-agistack.ptc-wasm')).toBeVisible();

  const toggle = screen.getByTestId('installed-show-system');
  expect(toggle).toHaveTextContent('Show system components (1)');
  fireEvent.click(toggle);

  expect(screen.getByTestId('installed-plugin-agistack.rightbar')).toBeVisible();
  expect(screen.getByTestId('installed-show-system')).toHaveTextContent('Hide system components');
});

it('manages package updates and component permissions separately and explains detaching',()=>{
  const bundle={...plugin,id:'agistack.automations',name:'Automations',dependents:[],enabled:false};
  const item={...plugin,id:'agistack.workflows',source:'component:agistack.automations',name:'Workflows'};
  const uninstall=vi.fn();
  render(<PluginInstalledTab plugins={[bundle,item]} access={{can_manage_plugins:true,can_manage_grants:true}}
    onToggle={vi.fn()} onUpdatePermissions={vi.fn()} onUpdate={vi.fn()} onUninstall={uninstall}/>);
  fireEvent.click(screen.getByTestId('details-'+item.id));
  expect(screen.getByTestId('toggle-plugin-'+item.id)).toBeVisible();
  expect(screen.getByTestId('edit-perms-'+item.id)).toBeInTheDocument();
  expect(screen.queryByTestId('advanced-update-'+item.id)).toBeNull();
  expect(screen.queryByText('Uninstall')).toBeNull();
  fireEvent.click(screen.getByTestId('details-'+bundle.id));
  const details = within(screen.getByTestId('installed-plugin-'+bundle.id));
  expect(details.getByText('Installed')).toBeVisible();
  expect(details.queryByText('Disabled')).toBeNull();
  expect(details.queryByText('0/0')).toBeNull();
  expect(screen.queryByTestId('toggle-plugin-'+bundle.id)).toBeNull();
  expect(screen.queryByTestId('edit-perms-'+bundle.id)).toBeNull();
  fireEvent.click(screen.getByText('Advanced'));
  fireEvent.click(screen.getByText('Manage separately'));
  expect(screen.getByText(/Both components will stay installed/)).toBeVisible();
  fireEvent.click(screen.getByRole('button',{name:'Cancel'}));
  expect(uninstall).not.toHaveBeenCalled();
  });

const team = [
  { ...plugin, id: 'agistack.plan-todo', name: 'Plan', source: 'market:agistack-github' },
  { ...plugin, id: 'agistack.subagent-team', name: 'Team', source: 'market:agistack-github', permissions_optional: ['event:publish:team.*'] },
];
const packs = [{
  id: team[0].id, name: 'Plans and teamwork', description: '', category: 'bundle',
  plugin_ids: team.map(p => p.id), installed_count: 2, total_count: 2,
}];

it('counts real installations across partial installs and unhealthy components without a catalog', () => {
  const installed = team.map((item, index) => ({
    ...item, installation_id: team[0].id, enabled: index === 0,
  }));
  expect(installedCount(installed, [])).toBe(1);
  expect(installedCount([installed[1]], [])).toBe(1);
  expect(installedCount([...installed, plugin], [])).toBe(2);
  expect(installedCount(team, [])).toBe(2);
});

it('collapses healthy installed members and keeps permission edits and confirmations scoped to one member', () => {
  const props = {
    access: { can_manage_plugins: true, can_manage_grants: true }, patchRevision: 3,
    onToggle: vi.fn(), onUpdatePermissions: vi.fn(), onUpdate: vi.fn(), onUninstall: vi.fn(),
  };
  const bundles = installedBundles(team, packs, []);
  render(<PluginInstalledTab {...props} plugins={team} bundles={bundles} />);
  expect(installedCount(team, bundles)).toBe(1);
  const toggle = screen.getByRole('button', { name: /Plans and teamwork/i });
  expect(toggle).toHaveAttribute('aria-expanded', 'false');
  const member = screen.getByTestId('installed-plugin-' + team[1].id);
  expect(member).not.toBeVisible();
  fireEvent.click(toggle);
  expect(member).toBeVisible();
  fireEvent.click(within(member).getByText('Team'));
  fireEvent.click(within(member).getByText('Advanced'));
  fireEvent.click(within(member).getByText('Permissions'));
  const field = within(member).getByLabelText('Add capability grant for ' + team[1].id);
  fireEvent.change(field, { target: { value: 'editing' } });
  fireEvent.click(toggle);
  fireEvent.click(toggle);
  expect(field).toBeVisible();
  expect(field).toHaveValue('editing');
  fireEvent.click(within(member).getByText('Uninstall'));
  const dialog = screen.getByRole('dialog', { name: /Uninstall.*Team/ });
  expect(dialog).toBeVisible();
  fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));
  expect(props.onUninstall).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText('Compiled WASM (2)'));
  expect(screen.queryByTestId('installed-bundle-' + packs[0].id)).toBeNull();
  expect(screen.getByTestId('installed-plugin-' + team[0].id)).toBeVisible();
});

it('keeps errors, updates, running operations, custom sources and inactive modules individually visible', () => {
  const pending = {
    plugin_id: team[0].id, name: team[0].name, current_version: team[0].version, latest_version: '2.0.0',
    source: team[0].source, index_id: 'agistack-github', is_major_update: true,
    signer_matches_installed: true, compatibility: plugin.compatibility, available_versions: ['2.0.0'],
  };
  expect(installedBundles(team, packs, [pending])).toEqual([]);
  expect(installedBundles(team, packs, [], id => id === team[0].id && <span>Installing</span>)).toEqual([]);
  for (const changes of [{ state: 'failed' }, { last_error: 'failed' }, { source: 'market:other' }, { enabled: false }]) {
    expect(installedBundles([{ ...team[0], ...changes }, team[1]], packs, [])).toEqual([]);
  }
});
