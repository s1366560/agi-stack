import { useEffect, useMemo, useState, useSyncExternalStore } from 'react';
import { sessionNames } from '@agistack/plugin-ui-sdk/session-names';
import { useI18n } from '@/i18n/localeRuntime';
import type { Chat } from './frame/agentSurface';

const idle = () => () => {};
const empty = () => undefined;

// Retain visited IDs only. Resolve labels against the live, authorized catalog
// so retired pages, deleted sessions and stale translated titles cannot leak.
export function useRecentSessions(chat:Chat | undefined, active:string | null, open:boolean) {
  const {locale} = useI18n();
  const [recent, setRecent] = useState<readonly string[]>([]);
  useEffect(() => setRecent([]),[chat]);
  useEffect(() => {
    if (active && chat) setRecent(ids => [active,...ids.filter(id => id !== active)].slice(0,12));
  },[active,chat]);
  const list = useSyncExternalStore(open && chat ? chat.subscribe : idle,open && chat ? chat.read : empty);
  return useMemo(() => {
    if (!list) return [];
    const names = sessionNames(list.sessions,list.sessionSummaries,locale);
    const available = new Set(list.sessions);
    const seen = new Set<string>();
    const ordered: string[] = [];
    for (const id of recent) {
      if (available.has(id) && !seen.has(id)) {
        seen.add(id);
        ordered.push(id);
      }
    }
    for (const id of list.sessions) {
      if (!seen.has(id)) {
        seen.add(id);
        ordered.push(id);
      }
      if (ordered.length >= 50) break;
    }
    return ordered.map(id => ({id,title:names(id)}));
  },[list,locale,recent]);
}
