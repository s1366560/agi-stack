import { useCallback, useContext, useMemo, useSyncExternalStore } from 'react';
import { Search } from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { SessionSearchHitDto } from '@agistack/plugin-contracts/generated/SessionSearchHitDto';
import { useAgentRuntime } from './AgentRuntimeContext';
import { useSessionStore } from './sessionStore';
import { SessionMenu } from './SessionMenu';
import { DraftMemory, hasDraftContent } from './composer/draftMemory';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { useSessionList } from '@agistack/plugin-ui-sdk/session-names';
import { SessionSidebarList } from './SessionSidebarList';

const idle = () => () => {};
export function useSessionNavigation(sdk: PluginUiSdk) {
  const { handleNewSession, selectAndHydrate } = useAgentRuntime();
  const source = useSessionStore(useShallow(s => ({
    sessions: s.sessions, sessionSummaries: s.sessionSummaries, activeSessionId: s.activeSessionId,
  })));
  const snapshot = useMemo(() => structuredClone(source), [source]);
  const sessionStatusById = useSessionStore(useShallow(s => s.sessionStatusById));
  const memory = useContext(DraftMemory);
  // Notify the sidebar only when a session gains or loses a draft.
  const known = useMemo(() => new Set(source.sessions),[source.sessions]);
  const ids = useSyncExternalStore(memory?.subscribe ?? idle, () => {
    if (!memory) return '[]';
    const active = [];
    for (const [id,draft] of memory.drafts) {
      if (known.has(id) && hasDraftContent(draft)) active.push(id);
    }
    return JSON.stringify(active);
  });
  const draftSessions = useMemo<string[]>(()=>JSON.parse(ids),[ids]);
  const search = useCallback((q: string) => {
    const params = new URLSearchParams({ q, limit: '16' });
    return sdk.routes.fetch<SessionSearchHitDto[]>(`/sessions/search?${params}`);
  }, [sdk]);
  return {
    ...snapshot, sessionStatusById, draftSessions, search, handleNewSession, SessionMenu, selectAndHydrate,
  };
}

/** Session navigation stays usable without a workspace provider. */
export function SessionNavigator({ sdk, actions, openChat }: {
  sdk: PluginUiSdk;
  actions: ReturnType<typeof useSessionNavigation>;
  openChat: () => void;
}) {
  const {locale} = useI18n();
  const list = useSessionList(actions,locale);
  const {query,setQuery} = list;
  const searchLabel = sdk.ui.translate('shell.searchPlaceholder');
  return <div className="session-navigator">
    <button type="button" className="btn" onClick={() => void actions.handleNewSession()}>
      {sdk.ui.translate('shell.newSession')}
    </button>
    <div className="sidebar-search">
      <Search size={13} aria-hidden="true" className="sidebar-search-icon" />
      <input className="text-input sidebar-search-input" type="search"
        value={query} onChange={event => setQuery(event.target.value)}
        aria-label={searchLabel} placeholder={searchLabel} />
    </div>
    {list.feedback}
    <SessionSidebarList {...actions} list={list}
      onSelect={id => { void actions.selectAndHydrate(id); openChat(); }} />
  </div>;
}
