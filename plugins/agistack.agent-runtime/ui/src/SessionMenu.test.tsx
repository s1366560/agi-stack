import '@testing-library/jest-dom/vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { UiSurfaceProvider } from '@agistack/plugin-ui-sdk';
import type { SessionSummaryDto } from '@agistack/plugin-contracts/generated/SessionSummaryDto';
import { SessionNavigator } from './navigation';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { SessionActions, SessionMenu } from './SessionMenu';
import { useSessionStore } from './sessionStore';
import { translateLocal } from './locale';

afterEach(() => { cleanup(); useSessionStore.getState().reset(); });

const a = 'internal-alpha', b = 'internal-beta';
const blank = (session_id: string, title: string | null = null): SessionSummaryDto => ({
  session_id, title, parent_session_id:null, agent_preset:null, workspace_root:null,
  pinned:false, archived:false, created_at_ms:12345678, updated_at_ms:23456789,
});
function surface(locale: string, children: React.ReactNode) {
  return <UiSurfaceProvider value={{
    i18n: { locale, t:(key,params) => ({'common.delete':'Delete','common.rename':'Rename','common.save':'Save'} as Record<string,string>)[key] ?? translateLocal(key as Parameters<typeof translateLocal>[0],locale,undefined,params),
      formatDuration:String,formatRelativeTime:String }, Outlet:() => null,
  }}>{children}</UiSurfaceProvider>;
}
const {sdk} = createTestUiSdk('agistack.agent-runtime');
function list(locale='en', sessions=[b,a], title:string|null=null) {
  return surface(locale,<SessionNavigator sdk={sdk} actions={{
    sessions,sessionSummaries:{[a]:blank(a,title),[b]:blank(b,'  ')},activeSessionId:b,
    sessionStatusById:{},draftSessions:[],SessionMenu,handleNewSession:vi.fn(),selectAndHydrate:vi.fn(),search:vi.fn(),
  }} openChat={()=>{}}/>);
}

it('uses the same distinct names for empty rows, search, management and confirmation without the source store', () => {
  const {container,rerender} = render(list());
  const name = (id:string) => screen.getByTestId('session-item-'+id).querySelector('.session-row-title')!.textContent!.trim();
  const first = name(a), second = name(b);
  expect(first).toMatch(/^New chat/);
  expect(second).toMatch(/^New chat/);
  expect(first).not.toEqual(second);
  expect(container.textContent).not.toContain('internal-');
  expect(container.querySelector('[title*="internal-"], [aria-label*="internal-"]')).toBeNull();
  rerender(list('en',[a,b],'Saved name'));
  fireEvent.change(screen.getByRole('searchbox'),{target:{value:second}});
  expect(name(b)).toBe(second);
  expect(screen.queryByTestId('session-item-'+a)).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:'Manage '+second}));
  fireEvent.click(screen.getByRole('button',{name:'Delete'}));
  expect(screen.getByText('Permanently delete “'+second+'”?')).toBeInTheDocument();
  expect(screen.getByText(/cancels current work.*to-dos.*terminals/)).toBeInTheDocument();
  expect(screen.getByRole('button',{name:'Cancel'})).toHaveFocus();
  fireEvent.change(screen.getByRole('searchbox'),{target:{value:''}});
  rerender(list('zh-CN',[a,b],a));
  expect(name(a)).toMatch(/^新对话/);
  expect(screen.getByText('永久删除会话「'+name(b)+'」？')).toBeInTheDocument();
  expect(screen.getByText(/取消当前工作.*待办.*终端/)).toBeInTheDocument();
  rerender(list('zh-CN',[a,b],'自动名称'));
  expect(name(a)).toBe('自动名称');
});

it('offers archive in the confirmation and invalidates it for a recreated session', () => {
  const actions = {handleDeleteSession:vi.fn(), handleUpdateSessionMeta:vi.fn(), handleRenameSession:vi.fn()};
  const view = (snapshot:SessionSummaryDto) =>
    surface('en',<SessionActions id={a} snapshot={snapshot} actions={actions} close={()=>{}}/>);
  const ui = render(view(blank(a)));
  fireEvent.click(screen.getByRole('button',{name:'Delete'}));
  fireEvent.click(screen.getByRole('button',{name:'Archive'}));
  expect(actions.handleUpdateSessionMeta).toHaveBeenCalledWith(a,{archived:true});
  expect(actions.handleDeleteSession).not.toHaveBeenCalled();
  ui.rerender(view({...blank(a),created_at_ms:789,archived:true}));
  expect(screen.queryByRole('button',{name:'Cancel'})).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole('button',{name:'Delete'}));
  expect(screen.queryByRole('button',{name:'Archive'})).not.toBeInTheDocument();
  const confirm = screen.getByRole('button',{name:'Delete'});
  fireEvent.click(confirm);
  fireEvent.click(confirm);
  expect(actions.handleDeleteSession).toHaveBeenCalledTimes(1);
});

it('keeps rename input separate from generated names and reports copying only on success', async () => {
  const copy = vi.fn().mockRejectedValueOnce(Error('unavailable')).mockResolvedValueOnce(undefined);
  const view = (snapshot:SessionSummaryDto) => surface('en',<SessionActions id={a} close={()=>{}} snapshot={snapshot} copyId={copy}/>);
  const {rerender} = render(view(blank(a,a)));
  fireEvent.click(screen.getByRole('button',{name:'Copy session ID'}));
  fireEvent.click(await screen.findByRole('button',{name:'Copy failed. Retry'}));
  expect(await screen.findByRole('button',{name:'Session ID copied'})).toBeInTheDocument();
  expect(copy).toHaveBeenCalledTimes(2);
  fireEvent.click(screen.getByRole('button',{name:'Rename'}));
  expect(screen.getByRole('textbox')).toHaveValue('');
  expect(screen.getByRole('textbox').getAttribute('placeholder')).toMatch(/^New chat/);
  fireEvent.change(screen.getByRole('textbox'),{target:{value:'My edit'}});
  rerender(view(blank(a,'New server name')));
  expect(screen.getByRole('textbox')).toHaveValue('My edit');
});
