import '@testing-library/jest-dom/vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { AgentSettings } from './AgentSettings';
import { useSessionStore } from './sessionStore';

afterEach(() => {
  cleanup();
  act(() => useSessionStore.getState().reset());
});

it('explains the verified global approval rule separately from workspace file access', async () => {
  const fetch = vi.fn(async () => ({ preset: 'read_only', can_change: true }));
  const { sdk } = createTestUiSdk('agistack.agent-runtime', {
    fetch, scope: { folderCount:2, workspaceRevision: 7, locale:'en' },
  });
  const onSave = vi.fn();
  render(<AgentSettings sdk={sdk} section={{
    plugin_id:'agistack.agent-runtime',plugin_name:'Agent runtime',description:'',
    scope:'tenant',category:'agent-loop',schema:null,ui_schema:{},secret_fields:[],
    value:{preset:'workspace_write'},settings_view:null,settings_asset_url:null,
  }} canManageConfig onSave={onSave} onRefreshAssembly={vi.fn()}/>);
  expect(await screen.findByText(/blocks changes and high-risk tools/i)).toBeVisible();
  expect(screen.getByText(/2 folders/i)).toBeVisible();
  expect(screen.getByText(/cannot expand command file access/i)).toBeVisible();
  fireEvent.change(screen.getAllByRole('combobox')[0], {target:{value:'full_access'}});
  expect(screen.getByText(/blocks changes and high-risk tools/i)).toBeVisible();
  expect(onSave).not.toHaveBeenCalled();
  expect(fetch.mock.calls).toHaveLength(1);
});

function permissionsPage() {
  let canChange = true;
  const fetch = vi.fn(async (_path:string, _init?:RequestInit) => ({preset:'read_only', can_change:canChange}));
  const {sdk, setScope} = createTestUiSdk('agistack.agent-runtime', {
    fetch, scope:{ locale:'en', capabilityGeneration:3 },
  });
  render(<AgentSettings sdk={sdk} section={{
    plugin_id:'agistack.agent-runtime',plugin_name:'Agent runtime',description:'',
    scope:'tenant',category:'agent-loop',schema:null,ui_schema:{},secret_fields:[],
    value:{preset:'workspace_write'},settings_view:null,settings_asset_url:null,
  }} canManageConfig onSave={vi.fn()} onRefreshAssembly={vi.fn()} />);
  return { fetch, revoke:() => { canChange = false; setScope({capabilityGeneration:4}); } };
}

it('invalidates an open elevation confirmation when capabilities change', async () => {
  const {fetch,revoke} = permissionsPage();
  await screen.findByText(/blocks changes and high-risk tools/i);
  const runtime = screen.getAllByRole('combobox')[0];
  fireEvent.change(runtime,{target:{value:'full_access'}});
  fireEvent.click(screen.getByRole('button',{name:'permissions.apply'}));
  expect(screen.getByRole('alert')).toBeVisible();
  await act(async () => revoke());
  expect(screen.queryByRole('alert')).toBeNull();
  expect(runtime).toBeDisabled();
  expect(fetch.mock.calls.map(([,init]) => init?.method ?? 'GET')).toEqual(['GET','GET']);
});

it('preserves the requested tier if the verified runtime differs and never retries a write', async () => {
  const {fetch} = permissionsPage();
  await screen.findByText(/blocks changes and high-risk tools/i);
  const runtime = screen.getAllByRole('combobox')[0];
  fireEvent.change(runtime,{target:{value:'workspace_write'}});
  fireEvent.click(screen.getByRole('button',{name:'permissions.apply'}));
  expect(await screen.findByRole('alert')).toHaveTextContent('permissions.saveFailed');
  expect(runtime).toHaveValue('workspace_write');
  expect(runtime).toBeDisabled();
  expect(fetch.mock.calls.map(([,init]) => init?.method ?? 'GET')).toEqual(['GET','PUT','GET']);
});
