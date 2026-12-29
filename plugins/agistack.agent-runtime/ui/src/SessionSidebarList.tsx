import { Pin } from 'lucide-react';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { SessionRow, type useSessionList } from '@agistack/plugin-ui-sdk/session-names';
import type { useSessionNavigation } from './navigation';

export function SessionSidebarList({list, onSelect, ...catalog}:ReturnType<typeof useSessionNavigation> & {
  list: ReturnType<typeof useSessionList>;
  onSelect: (id:string) => void;
}) {
  const { t,locale } = useI18n();
  const {sessionSummaries,SessionMenu} = catalog;
  const {archived,setArchived,visible,hits,names,feedback} = list;
  const sorted = [...visible].sort((a,b)=>Number(!!sessionSummaries[b]?.pinned) - Number(!!sessionSummaries[a]?.pinned)
    || (sessionSummaries[b]?.updated_at_ms || 0) - (sessionSummaries[a]?.updated_at_ms || 0));
  return <>
    <div className="segmented-control">
      {[false, true].map(value => <button type="button" key={String(value)}
        aria-pressed={archived === value} className={archived === value ? 'active' : ''}
        onClick={() => setArchived(value)}>
        {t(value ? 'session.archived' : 'session.active')}
      </button>)}
    </div>
    <div className="session-list">
      {!feedback && !visible.length && <span className="session-hit-snippet">{t('session.noResults')}</span>}
      {sorted.map(id => <SessionRow key={id} catalog={catalog} id={id} label={names(id)} locale={locale}
        pin={sessionSummaries[id]?.pinned && <Pin size={11}/>} snippet={hits?.get(id)} onSelect={onSelect}
        menu={<SessionMenu id={id} name={names(id)} snapshot={sessionSummaries[id]}/>}/>)}
    </div>
  </>;
}
