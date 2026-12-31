import { createElement, useEffect, useMemo, useState, type ReactNode } from 'react';
import type { SessionSearchHitDto } from '@agistack/plugin-contracts/generated/SessionSearchHitDto';
import type { SessionSummaryDto } from '@agistack/plugin-contracts/generated/SessionSummaryDto';

// Keep this bundled subpath completely self-contained (zero relative SDK imports)
// so `agistack-host plugin pack` source-map normalization maps cleanly to
// `node_modules/@agistack/plugin-ui-sdk/src/sessionNames.ts`.
type SessionUiKey =
  | 'newChat'
  | 'searching'
  | 'searchFailed'
  | 'retry'
  | 'awaitingApproval'
  | 'running'
  | 'error'
  | 'draft';

const SESSION_UI_MESSAGES: Readonly<Record<string, Readonly<Record<SessionUiKey, string>>>> = {
  en: {
    newChat: 'New chat',
    searching: 'Searching sessions…',
    searchFailed: 'Could not search session contents.',
    retry: 'Retry',
    awaitingApproval: 'Awaiting approval',
    running: 'Running',
    error: 'Error',
    draft: 'Draft',
  },
  'zh-cn': {
    newChat: '新对话',
    searching: '正在搜索会话…',
    searchFailed: '未能搜索会话内容。',
    retry: '重试',
    awaitingApproval: '等待审批',
    running: '运行中',
    error: '异常',
    draft: '草稿',
  },
};

function translateSessionUi(locale: string, key: SessionUiKey): string {
  const normalized = (locale || 'en').trim().replace(/_/g, '-').toLowerCase();
  const primary = normalized.split('-')[0] || 'en';
  const exact = SESSION_UI_MESSAGES[normalized];
  if (exact) return exact[key];
  if (primary === 'zh') return SESSION_UI_MESSAGES['zh-cn'][key];
  const byPrimary = SESSION_UI_MESSAGES[primary];
  if (byPrimary) return byPrimary[key];
  return SESSION_UI_MESSAGES.en[key];
}

// Public SDK subpath so independently updated plugins can bundle this formatter
// without requiring new runtime exports from the host.
type Summary = Pick<SessionSummaryDto,'title' | 'created_at_ms'>;

export function sessionTitle(id:string, summary?: Summary) {
  const title = typeof summary?.title === 'string' ? summary.title.trim() : '';
  return title === id ? '' : title;
}

/**
 * Always pass the complete navigation snapshot, before filtering or paging.
 * Creation times survive pinning and renames. Include named rows in tie breaks
 * so naming one conversation doesn't rename another from the same second.
 */
export function sessionNames(
  sessions:readonly string[], summaries:Readonly<Record<string,Summary>>, locale:string,
) {
  const base = translateSessionUi(locale, 'newChat');
  const clock = (id:string) => {
    const ms = summaries[id]?.created_at_ms;
    if (!(ms > 0)) return '';
    const time = new Date(ms);
    if (!Number.isFinite(time.getTime())) return '';
    return [time.getHours(),time.getMinutes(),time.getSeconds()].map(n => String(n).padStart(2,'0')).join(':');
  };
  const groups = new Map<string,string[]>();
  for (const id of new Set(sessions)) {
    const key = clock(id);
    const group = groups.get(key);
    if (group) group.push(id);
    else groups.set(key,[id]);
  }
  const labels = new Map<string,string>();
  for (const [time,group] of groups) {
    if (group.length > 1) group.sort((a,b) =>
      (summaries[a]?.created_at_ms || 0) - (summaries[b]?.created_at_ms || 0) || (a < b ? -1 : a > b ? 1 : 0));
    group.forEach((id,index) => {
      const number = group.length > 1 || !time ? ' '+(index+1) : '';
      labels.set(id, sessionTitle(id,summaries[id]) || base + number + (time ? ' · '+time : ''));
    });
  }
  return (id:string | null) => id ? labels.get(id) ?? (sessionTitle(id,summaries[id]) || base) : base;
}

// This subpath is bundled into each guest. It needs no runtime export from
// an older Host and never transfers draft text or menu callbacks across frames.
export type SessionIndicators = {
  readonly draftSessions?: readonly string[];
  readonly sessionStatusById?: Readonly<Record<string, 'idle' | 'running' | 'awaiting_approval' | 'error'>>;
};
type Catalog = SessionIndicators & {
  readonly sessions: readonly string[];
  readonly sessionSummaries: Readonly<Record<string,SessionSummaryDto>>;
  readonly activeSessionId: string | null;
  search(query:string): Promise<SessionSearchHitDto[]>;
};

export function useSessionList(catalog:Catalog, locale:string) {
  const {sessions, sessionSummaries, search} = catalog;
  const [query, setQuery] = useState('');
  const [archived, setArchived] = useState(false);
  const [attempt, retry] = useState(0);
  const term = query.trim();
  const lookup = useMemo(() => ({term, search, attempt}), [term, search, attempt]);
  const [result,setResult] = useState<{lookup:typeof lookup; matches?:Map<string,string>}>();
  const names = useMemo(() => sessionNames(sessions,sessionSummaries,locale),[sessions,sessionSummaries,locale]);
  useEffect(()=>{
    if (!lookup.term) return;
    let active = true;
    const timer = setTimeout(async ()=>{
      try {
        const rows = await lookup.search(lookup.term);
        const matches = new Map<string,string>();
        for (const hit of rows) if (!matches.has(hit.session_id)) matches.set(hit.session_id,hit.snippet);
        if (active) setResult({lookup,matches});
      } catch {
        if (active) setResult({lookup});
      }
    },180);
    return ()=>{active=false; clearTimeout(timer);};
  },[lookup]);
  const hits = result?.lookup === lookup ? result.matches : undefined;
  const busy = !!term && result?.lookup !== lookup;
  const failed = !!term && !busy && !hits;
  const visible = useMemo(()=>{
    const q = term.toLowerCase();
    return sessions.filter(id => {
      const s = sessionSummaries[id];
      return !!s?.archived === archived && (!q || hits?.has(id) ||
        id.toLowerCase().includes(q) || names(id).toLowerCase().includes(q) ||
        s?.workspace_root?.toLowerCase().includes(q) ||
        s?.workspace_binding?.folders.some(f => (f.path + ' ' + (f.branch ?? '')).toLowerCase().includes(q)));
    });
  },[sessions,sessionSummaries,names,hits,term,archived]);
  const feedback = busy
    ? createElement('small',{role:'status'},translateSessionUi(locale, 'searching'))
    : failed ? createElement('div',{role:'alert'},translateSessionUi(locale, 'searchFailed'),
        createElement('button',{type:'button',className:'btn sm',onClick:()=>retry(n=>n+1)},translateSessionUi(locale, 'retry')))
    : null;
  return {query,setQuery,archived,setArchived,hits,visible,names,feedback};
}

export function SessionRow({catalog,id,label,locale,menu,pin,metadata,snippet,onSelect,tree=false}:{
  catalog:SessionIndicators & Pick<Catalog,'activeSessionId'>;
  id:string; label:string; locale:string; menu:ReactNode; pin?:ReactNode; metadata?:ReactNode;
  snippet?:string; onSelect:(id:string)=>void; tree?:boolean;
}) {
  const active = id === catalog.activeSessionId;
  const status = catalog.sessionStatusById?.[id];
  const text = status === 'awaiting_approval' ? translateSessionUi(locale, 'awaitingApproval')
    : status === 'running' ? translateSessionUi(locale, 'running')
    : status === 'error' ? translateSessionUi(locale, 'error') : null;
  const title = createElement('span',{className:tree ? 'ws-session-title-row':'session-row-title'},
    pin,createElement('span',{className:tree ? 'ws-session-title':'session-title'},label),
    catalog.draftSessions?.includes(id) && createElement('small',{className:'pill'},translateSessionUi(locale, 'draft')),
    text && createElement('span',{'data-session-status':status,title:text,'aria-label':text,
      className:'status-dot '+(status==='error'?'err':status==='awaiting_approval'?'warn':'ok')}));
  const button = createElement('button',{
    type:'button', title:label,'aria-current':active?'page':undefined,onClick:()=>onSelect(id),
    className:tree ? 'ws-session-main' : 'session-item session-item-hit'+(active?' active':''),
  }, title,metadata,snippet && createElement('span',{className:tree?'ws-search-snippet':'session-hit-snippet'},snippet));
  return createElement('div',{
    className:tree ? 'ws-session-row'+(active?' active':'') : 'session-row','data-testid':'session-item-'+id,
  },button,menu);
}
