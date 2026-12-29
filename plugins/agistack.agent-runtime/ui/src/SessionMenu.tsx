import { useRef, useState } from 'react';
import type { SessionSummaryDto } from '@agistack/plugin-contracts/generated/SessionSummaryDto';
import { CopySessionId } from './CopySessionId';
import { Archive, ArchiveRestore, Pencil, Pin, PinOff, Trash2 } from 'lucide-react';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { sessionNames, sessionTitle } from '@agistack/plugin-ui-sdk/session-names';
import { useSessionStore } from './sessionStore';
import { useAgentRuntime } from './AgentRuntimeContext';
import { ActionPopover } from './ActionPopover';
import { translateLocal } from './locale';

type MenuActions = Pick<ReturnType<typeof useAgentRuntime>,
  'handleUpdateSessionMeta'|'handleDeleteSession'|'handleRenameSession'>;
type SessionReference = { id:string; name?:string; snapshot?:SessionSummaryDto };

type SessionActionsProps = SessionReference & {
  close:()=>void; actions?:MenuActions; copyId?:()=>Promise<void>;
};

export function SessionActions(props: SessionActionsProps) {
  const summary = useSessionStore(s => props.snapshot ?? s.sessionSummaries[props.id]);
  return <SessionActionItems key={JSON.stringify([props.id,summary?.created_at_ms])} {...props} snapshot={summary} />;
}

function SessionActionItems({ id, name, close, actions, snapshot: summary, copyId }: SessionActionsProps) {
  const { t, locale } = useI18n();
  const runtime = useAgentRuntime();
  const { handleUpdateSessionMeta, handleDeleteSession, handleRenameSession } = actions ?? runtime;
  const submitted = useRef(false);
  const label = name ?? sessionNames([id],summary ? {[id]:summary} : {},locale)(id);
  const [action, setAction] = useState<'rename' | 'delete'>();
  const [title, setTitle] = useState('');
  const archived = summary?.archived;
  const pinned = summary?.pinned;

  if (action === 'rename') {
    return <form onSubmit={e => {
      e.preventDefault();
      if (!title.trim()) return;
      close();
      void handleRenameSession(id, title.trim());
    }}>
      <input aria-label={t('session.rename')} className="text-input" autoFocus
        placeholder={label} value={title} onChange={e => setTitle(e.target.value)} />
      <button type="submit" className="btn sm primary" disabled={!title.trim()}>{t('common.save')}</button>
      <button type="button" className="btn sm" onClick={close}>{t('common.cancel')}</button>
    </form>;
  }
  if (action === 'delete') {
    return <>
      <p>{t('session.confirmDelete', { name: label })}</p>
      <p>{translateLocal('session.deleteImpact',locale)}</p>
      {!archived && <button type="button" onClick={() => {
        if (submitted.current) return;
        submitted.current = true;
        close();
        void handleUpdateSessionMeta(id, { archived: true });
      }}><Archive size={14} />{t('session.archive')}</button>}
      <button type="button" key="cancel" autoFocus onClick={close}>{t('common.cancel')}</button>
      <button type="button" className="destructive" onClick={() => {
        if (submitted.current) return;
        submitted.current = true;
        close();
        void handleDeleteSession(id);
      }}><Trash2 size={14} />{t('common.delete')}</button>
    </>;
  }
  return <>
    <div className="session-menu-name" title={label}>{label}</div>
    {!archived && <button type="button" autoFocus onClick={() => {
      close();
      void handleUpdateSessionMeta(id, { pinned: !pinned });
    }}>
      {pinned ? <PinOff size={14} /> : <Pin size={14} />}{t(pinned ? 'session.unpin' : 'session.pin')}
    </button>}
    <button type="button" autoFocus={Boolean(archived)} onClick={() => {
      setTitle(sessionTitle(id,summary));
      setAction('rename');
    }}><Pencil size={14} />{t('common.rename')}</button>
    <button type="button" onClick={() => {
      close();
      void handleUpdateSessionMeta(id, { archived: !archived });
    }}>
      {archived ? <ArchiveRestore size={14} /> : <Archive size={14} />}
      {t(archived ? 'session.unarchive' : 'session.archive')}
    </button>
    <CopySessionId key={id} id={id} copyId={copyId}/>
    <button type="button" className="destructive" onClick={() => setAction('delete')}>
      <Trash2 size={14} />{t('common.delete')}
    </button>
  </>;
}

export function SessionMenu({ id, name: supplied, snapshot }: SessionReference) {
  const { t, locale } = useI18n();
  const name = useSessionStore(s => supplied ?? sessionNames(s.sessions,s.sessionSummaries,locale)(id));
  // The workspace tree can embed this menu inside its own CSS scope.
  return <div data-plugin="agistack.agent-runtime" style={{ display: 'contents' }}>
    <ActionPopover label={t('session.manage', { name })}>
      {close => <SessionActions id={id} name={name} snapshot={snapshot} close={close} />}
    </ActionPopover>
  </div>;
}
