import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { localeRuntime } from '@/i18n/localeRuntime';
import { inactiveSection } from '@/host/settings/catalog';
import { hostApiClient } from '@/services/hostApiClient';
import { PluginsPanel } from './PluginsPanel';
import { admin, mockPluginPanel, sampleMarket, sampleOverview } from './PluginsPanel.fixtures';

const plugin = {
  ...sampleOverview.plugins[0], kind:'mcp', id:'agistack.browser', name:'Browser',
  ui_schema:{status_path:'/status', reconnect_path:'/reconnect'},
  routes:[
    {...sampleOverview.plugins[0].routes[0], method:'GET', path:'/status'},
    {...sampleOverview.plugins[0].routes[0], method:'POST', path:'/reconnect', permission:'agistack.mcp:manage'},
  ],
};
const status = (server:object) => ({mode:'mcp_sidecar', servers:[server]});

beforeEach(() => {
  mockPluginPanel();
  vi.mocked(hostApiClient.getPluginsOverview).mockResolvedValue({...sampleOverview,patchRevision:5,plugins:[plugin]});
});
afterEach(() => act(() => localeRuntime.setLocale('en')));

it('checks only enabled sidecars and confirms recovery with an independent status read', async () => {
  const disabled = {...plugin,id:'disabled',enabled:false};
  const pending = {...plugin,id:'pending',state:'loading'};
  vi.mocked(hostApiClient.getPluginsOverview).mockResolvedValue({...sampleOverview,patchRevision:5,plugins:[plugin,disabled,pending]});
  const fetch = vi.fn()
    .mockResolvedValueOnce(status({connected:false,error:'browser_unavailable',retryable:true}))
    .mockResolvedValueOnce({})
    .mockResolvedValue(status({connected:true,tool_count:15}));
  const sidecarRoutes = vi.fn().mockReturnValue({fetch});
  const onConfigure = vi.fn();
  render(<PluginsPanel access={admin} canManageMcp sidecarRoutes={sidecarRoutes}
    sections={[inactiveSection(plugin)]} onConfigure={onConfigure}/>);
  const row = within(await screen.findByTestId('installed-plugin-' + plugin.id));
  expect(await row.findByText(/Google Chrome/)).toBeVisible();
  expect(row.getByText('Enabled')).toBeVisible();
  expect(row.getByText('Setup required')).toBeVisible();
  expect(sidecarRoutes.mock.calls.every(([id]) => id === plugin.id)).toBe(true);
  expect(fetch).toHaveBeenCalledOnce();
  fireEvent.click(row.getByRole('button',{name:/Configuration/}));
  expect(onConfigure).toHaveBeenCalledWith(plugin);
  fireEvent.click(row.getByRole('button',{name:/Reconnect/}));
  expect(await row.findByText('Ready')).toBeVisible();
  expect(row.getByText('Connected · 15 tools')).toBeVisible();
  expect(fetch.mock.calls.map(([path,init]) => [init.method,path,init.body])).toEqual([
    ['GET','/status',undefined],['POST','/reconnect','{}'],['GET','/status',undefined],
  ]);
  act(() => localeRuntime.setLocale('zh-CN'));
  expect(row.getByText('可用')).toBeVisible();
  expect(row.getByText('已连接 · 15 个工具')).toBeVisible();
  expect(fetch).toHaveBeenCalledTimes(3);
});

it('shows a scoped diagnosis in the market and keeps unsupported or unauthorized repairs read-only', async () => {
  vi.mocked(hostApiClient.searchPluginMarket).mockResolvedValue({...sampleMarket,items:[
    {...sampleMarket.items[0],id:plugin.id,installed:true},
  ]});
  const fetch=vi.fn().mockResolvedValue(status({connected:false,error:'connection_failed',retryable:true}));
  const routes = {fetch};
  render(<PluginsPanel access={admin} sidecarRoutes={()=>routes} navigation={{tab:'market',select:vi.fn()}}/>);
  const card = within(await screen.findByTestId('market-card-' + plugin.id));
  expect(await card.findByText('Connection error')).toBeVisible();
  expect(card.queryByRole('button',{name:/Reconnect/})).toBeNull();
  fireEvent.click(card.getByRole('button',{name:/Check again/}));
  await card.findByText('Connection error');
  expect(fetch.mock.calls.map(([path,init]) => [init.method,path])).toEqual([['GET','/status'],['GET','/status']]);
});
