import { act, cleanup, fireEvent, render, renderHook, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { useComposerDraft } from './composer/useComposerDraft';
import { DraftMemoryProvider } from './composer/draftMemory';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { useSessionStore } from './sessionStore';
import { SessionNavigator, useSessionNavigation } from './navigation';

afterEach(() => { cleanup(); useSessionStore.getState().reset(); });

it('shows the sending document’s session status even when the sidebar has an empty store', () => {
  const {sdk} = createTestUiSdk('agistack.agent-runtime');
  useSessionStore.setState({sessions:['one'],sessionStatusById:{one:'running'}});
  const {result} = renderHook(() => useSessionNavigation(sdk));
  const initial = result.current;
  act(() => useSessionStore.setState({sessionStatusById:{one:'awaiting_approval'}}));
  const pending = result.current;
  act(() => useSessionStore.getState().reset());
  const sidebar = (actions:typeof initial) => <SessionNavigator actions={actions} sdk={sdk} openChat={()=>{}}/>;
  const {container,rerender} = render(sidebar(initial));
  expect(container.querySelector('[data-session-status="running"]')).not.toBeNull();
  rerender(sidebar(pending));
  expect(container.querySelector('[data-session-status="awaiting_approval"]')).not.toBeNull();
});

it('keeps matching names on search failure, shows no false empty state, and retries the same query', async () => {
  const {sdk} = createTestUiSdk('agistack.agent-runtime');
  useSessionStore.setState({sessions:['one']});
  const {result} = renderHook(() => useSessionNavigation(sdk));
  const search = vi.fn().mockRejectedValueOnce(Error('private failure'))
    .mockResolvedValue([{session_id:'one',snippet:'found in history'}]);
  const {container} = render(<SessionNavigator sdk={sdk} actions={{...result.current,search}} openChat={()=>{}}/>);
  fireEvent.change(screen.getByRole('searchbox'),{target:{value:'needle'}});
  expect((await screen.findByRole('alert')).textContent).not.toContain('private');
  expect(container.querySelector('.session-hit-snippet')).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:'Retry'}));
  await screen.findByText('found in history');
  expect(search.mock.calls).toEqual([['needle'],['needle']]);
});

it('projects only a draft indicator and clears it when the editor is emptied', async () => {
  const {sdk}=createTestUiSdk('agistack.agent-runtime');
  useSessionStore.setState({sessions:['one']});
  const {result}=renderHook(()=>({
    editor:useComposerDraft('one',sdk.routes,'en'),nav:useSessionNavigation(sdk),
  }),{wrapper:DraftMemoryProvider});
  await act(async()=>result.current.editor.setDraft('private draft'));
  const nav=result.current.nav;
  expect(JSON.stringify(nav)).not.toContain('private draft');
  render(<SessionNavigator sdk={sdk} actions={nav} openChat={()=>{}}/>);
  expect(screen.getByText('Draft')).toBeTruthy();
  await act(async()=>result.current.editor.setDraft(''));
  expect(result.current.nav.draftSessions).toEqual([]);
});
