import React, { useEffect, useState } from 'react';
import { CircleHelp, Minimize2 } from 'lucide-react';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { ActionPopover } from '../ActionPopover';
import { translateLocal } from '../locale';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';

import { useAgentRuntime } from '../AgentRuntimeContext';

function useSurfaceEstimate(snapshot?:SessionSnapshotDto) {
  const {readContext,contextLimit}=useAgentRuntime();
  const [estimate,setEstimate]=useState<{id:string; count:number; tokens:number}>();
  const id=snapshot?.session_id;
  const count=snapshot?.event_count;
  useEffect(()=>{
    if (!id || !count || !readContext) return;
    let current=true;
    // Coalesce projections while tools are writing. Never replay a full
    // session per stream frame and never reuse a count across sessions.
    const timer=setTimeout(()=>{
      void readContext(id).then(tokens=>{
        if (current && Number.isSafeInteger(tokens) && tokens>=0) setEstimate({id,count,tokens});
      }).catch(()=>{ if (current) setEstimate(undefined); });
    },250);
    return ()=>{current=false;clearTimeout(timer);};
  },[readContext,id,count]);
  const tokens=count===0 ? 0 : estimate && estimate.id===id && estimate.count===count ? estimate.tokens : undefined;
  return {tokens,contextLimit};
}

export interface ContextMeterProps {
  snapshot?: SessionSnapshotDto;
  canCompact?: boolean;
  onCompact?: () => void;
}

function formatTokens(n: number): string {
  return n >= 1000 ? `${(n / 1000).toFixed(1)}k` : String(n);
}

export function ContextMeter({
  snapshot,
  canCompact = false,
  onCompact,
}: ContextMeterProps): React.JSX.Element | null {
  const { t, locale } = useI18n();
  const {tokens,contextLimit} = useSurfaceEstimate(snapshot);
  if (!snapshot) return null;

  const usage = snapshot.total_usage;
  const totalTokens = usage.prompt_tokens + usage.completion_tokens;
  const contextRatio = tokens!==undefined && contextLimit ? Math.min(1,tokens/contextLimit) : undefined;
  const contextPercent = contextRatio===undefined ? undefined : Math.round(contextRatio * 100);
  const meterLabel = translateLocal('composer.contextMeter', locale, t);
  const count = tokens===undefined ? '—' : formatTokens(tokens);
  const capacity = contextLimit ? formatTokens(contextLimit) : translateLocal('composer.unknownWindow', locale, t);
  const ratioLabel = contextPercent===undefined ? count+' / '+capacity :
    translateLocal('composer.contextWindowUsed',locale,t,{used:count,limit:capacity,percent:contextPercent});
  const totalLabel = translateLocal('composer.sessionTotal', locale, t);
  const barTone =
    contextRatio!==undefined && contextRatio>=0.85 ? 'var(--danger-text)'
      : contextRatio!==undefined && contextRatio>=0.65 ? 'var(--warning-text)' : 'var(--accent)';

  return (
    <ActionPopover
      label={`${meterLabel} · ${ratioLabel} · ${totalLabel} ${totalTokens}`}
      trigger={contextRatio===undefined ? <CircleHelp aria-hidden="true" size={14}/> :
        <span
          className="composer-context-ring"
          aria-hidden="true"
          style={{ '--context-fill': `${contextRatio * 100}%`, color: barTone } as React.CSSProperties}
        />
      }
    >
      {(close) => (
        <div
          className="composer-context-popover"
          data-testid="context-meter-popover"
          style={{ display: 'flex', flexDirection: 'column', gap: 8, minWidth: 210 }}
        >
          <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 12 }}>
            <span>{meterLabel}</span>
            {contextPercent!==undefined && <span className="mono">{contextPercent}%</span>}
          </div>
          <span className="mono" data-testid="context-meter-count">{count} / {capacity}</span>
          {contextPercent!==undefined && <div
            role="progressbar"
            aria-label={meterLabel}
            aria-valuenow={contextPercent}
            aria-valuemin={0}
            aria-valuemax={100}
            style={{
              height: 6,
              borderRadius: 4,
              background: 'var(--bg-elevated)',
              overflow: 'hidden',
            }}
          >
            <div
              style={{
                width: `${contextPercent}%`,
                height: '100%',
                background: barTone,
              }}
            />
          </div>}
          <dl className="composer-usage" tabIndex={-1}>
            <dt>{totalLabel}</dt>
            <dd>{totalTokens}</dd>
            <dt>{t('timeline.usagePrompt')}</dt>
            <dd>{usage.prompt_tokens}</dd>
            <dt>{t('timeline.usageCompletion')}</dt>
            <dd>{usage.completion_tokens}</dd>
            <dt>{t('timeline.usageCacheRead')}</dt>
            <dd>{usage.cached_tokens}</dd>
            <dt>{t('timeline.usageCacheWrite')}</dt>
            <dd>{usage.cache_write_tokens}</dd>
          </dl>
          {onCompact && (
            <button
              type="button"
              className="btn sm"
              data-testid="context-meter-compact-btn"
              disabled={!canCompact}
              onClick={() => {
                close();
                onCompact();
              }}
            >
              <Minimize2 size={13} />
              <span>{translateLocal('composer.compactNow', locale, t)}</span>
            </button>
          )}
        </div>
      )}
    </ActionPopover>
  );
}
