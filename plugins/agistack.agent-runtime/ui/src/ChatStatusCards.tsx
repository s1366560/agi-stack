import React from 'react';
import { GitBranch, X } from 'lucide-react';

import { useSessionStore } from './sessionStore';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { sessionNames } from '@agistack/plugin-ui-sdk/session-names';

import type { SessionLineageDto } from '@agistack/plugin-contracts/generated/SessionLineageDto';

export interface ChatStatusCardsProps {
  lineageOpen: boolean;
  lineage: SessionLineageDto | null;
  onCloseLineage: () => void;
  onSelectSession?: (sessionId: string) => void;
}

export function ChatStatusCards({
  lineageOpen,
  lineage,
  onCloseLineage,
  onSelectSession,
}: ChatStatusCardsProps): React.JSX.Element {
  const { t, locale } = useI18n();
  const zh = locale.startsWith('zh');
  const sessions = useSessionStore(s => s.sessions);
  const summaries = useSessionStore(s => s.sessionSummaries);
  const name = React.useMemo(() => sessionNames(lineage ?
    [...sessions,...lineage.ancestors,...lineage.children] : sessions,summaries,locale),
    [sessions,summaries,lineage,locale]);
  return (
    <>
      {lineageOpen && (
        <section className="card" data-testid="lineage-popover" style={{ padding: 14 }}>
          <div className="card-title">
            <span className="card-title-left">
              <GitBranch size={14} />
              {t('timeline.lineage')}
            </span>
            <button type="button" className="btn ghost sm" onClick={onCloseLineage}>
              <X size={12} />
              {t('common.close')}
            </button>
          </div>
          {!lineage ? (
            <div style={{ fontSize: 12.5, color: 'var(--text-muted)' }}>
              {zh ? '正在读取会话分支…' : 'Loading session lineage…'}
            </div>
          ) : (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 8, fontSize: 12.5 }}>
              <div style={{ display: 'flex', alignItems: 'center', flexWrap: 'wrap', gap: 6 }}>
                <span style={{ color: 'var(--text-muted)' }}>{zh ? '上级会话' : 'Ancestors'}</span>
                {lineage.ancestors.length === 0 ? (
                  <span className="mono">{zh ? '原始会话' : 'Root session'}</span>
                ) : (
                  lineage.ancestors.map((anc) => (
                    <button
                      key={anc} title={name(anc)}
                      style={{display:'block',maxWidth:'100%',overflow:'hidden',textOverflow:'ellipsis'}}
                      type="button"
                      className="btn sm"
                      onClick={() => onSelectSession?.(anc)}
                    >
                      {name(anc)}
                    </button>
                  ))
                )}
              </div>
              <div style={{ display: 'flex', alignItems: 'center', flexWrap: 'wrap', gap: 6 }}>
                <span style={{ color: 'var(--text-muted)' }}>{zh ? '分支会话' : 'Branches'}</span>
                {lineage.children.length === 0 ? (
                  <span className="mono">{zh ? '无' : 'None'}</span>
                ) : (
                  lineage.children.map((ch) => (
                    <button
                      key={ch} title={name(ch)}
                      style={{display:'block',maxWidth:'100%',overflow:'hidden',textOverflow:'ellipsis'}}
                      type="button"
                      className="btn sm"
                      onClick={() => onSelectSession?.(ch)}
                    >
                      {name(ch)}
                    </button>
                  ))
                )}
              </div>
            </div>
          )}
        </section>
      )}

    </>
  );
}
