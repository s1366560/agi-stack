import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { HostViewContext } from '@agistack/plugin-ui-sdk';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { WorkspacePortsProvider, type SessionNavigation } from '../ports';
import { createFileClient } from '../fileClient';
import { WorkspaceTreeSidebar } from './WorkspaceTreeSidebar';

afterEach(cleanup);
it('shows the same status in both tree modes, works without new fields and retries failed searches', async()=>{
  const {sdk}=createTestUiSdk('agistack.dev-workspace');
  const search=vi.fn().mockRejectedValueOnce(Error('private error')).mockResolvedValue([{session_id:'a',snippet:'matched'}]);
  const catalog:SessionNavigation={sessions:['a'],sessionSummaries:{},activeSessionId:'a',search,
    SessionMenu:()=>null,handleNewSession:vi.fn(),selectAndHydrate:vi.fn()};
  const view=(navigation:SessionNavigation)=><WorkspacePortsProvider value={{files:createFileClient(sdk),terminal:vi.fn(),openFolder:vi.fn(),mcp:null}}>
    <WorkspaceTreeSidebar navigation={navigation} host={{onNavigateView:vi.fn()} as unknown as HostViewContext}/>
  </WorkspacePortsProvider>;
  const page=render(view(catalog));
  expect(screen.getByTestId('session-item-a')).toBeTruthy();
  page.rerender(view({...catalog,draftSessions:['a'],sessionStatusById:{a:'awaiting_approval'}}));
  expect(screen.getByText('Draft')).toBeTruthy();
  expect(screen.getByLabelText('Awaiting approval')).toBeTruthy();
  fireEvent.click(screen.getByTestId('ws-filters'));
  fireEvent.click(screen.getByText('workspace.groupFlat'));
  expect(page.container.querySelector('.ws-group')).toBeNull();
  expect(screen.getByText('Draft')).toBeTruthy();
  expect(screen.getByLabelText('Awaiting approval')).toBeTruthy();
  fireEvent.click(screen.getByTestId('ws-search'));
  fireEvent.change(page.container.querySelector('input')!,{target:{value:'needle'}});
  await screen.findByRole('alert');
  expect(page.container.querySelector('.ws-empty')).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:'Retry'}));
  await screen.findByText('matched');
  expect(search).toHaveBeenCalledTimes(2);
});
