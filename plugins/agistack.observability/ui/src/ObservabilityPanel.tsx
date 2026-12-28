import React, { useCallback, useId, useLayoutEffect, useRef, useState } from 'react';
import { Activity, Cpu, RefreshCw, ShieldCheck, Sparkles } from 'lucide-react';
import { useI18n, usePluginScope } from '@agistack/plugin-ui-sdk';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { Button, Panel } from '@agistack/ui-primitives';
import type { DistillSessionResponse } from '@agistack/plugin-contracts/generated/DistillSessionResponse';
import { useAuditQuery } from './useAuditQuery';
import './styles.css';
import { lookupObservabilityMessage } from './locale';
import type { ObservabilityMessageKey } from './locale';

function distillationOutcome(result: DistillSessionResponse, zh: boolean) {
  const warning = result.index_failures
    ? zh
      ? `${result.index_failures} 项索引更新失败。`
      : `${result.index_failures} index update${result.index_failures === 1 ? '' : 's'} failed. `
    : '';
  const text = result.skipped
    ? zh
      ? '已跳过本次提炼。'
      : 'Distillation skipped.'
    : zh
      ? `已保存 ${result.memories_saved} 条记忆，更新 ${result.graph_edges_upserted} 条图谱关系（${result.latency_ms} 毫秒）。`
      : `Saved ${result.memories_saved} memories, upserted ${result.graph_edges_upserted} graph facts (${result.latency_ms}ms)`;
  return warning + text;
}

const AUDIT_KINDS: ReadonlyArray<{ id: string; key: ObservabilityMessageKey }> = [
  { id: 'all', key: 'obs.kind.all' },
  { id: 'model_route', key: 'obs.kind.model_route' },
  { id: 'supervisor_verdict', key: 'obs.kind.supervisor_verdict' },
  { id: 'memory_distill', key: 'obs.kind.memory_distill' },
  { id: 'workspace_switch', key: 'obs.kind.workspace_switch' },
  { id: 'capability', key: 'obs.kind.capability' },
];

export function ObservabilityPanel({ sdk }: { sdk: PluginUiSdk }): React.JSX.Element {
  const { commands } = sdk;
  const { sessionId: activeSessionId, capabilityGeneration, locale: scopeLocale } =
    usePluginScope(sdk);
  const i18n = useI18n();
  const activeLocale = scopeLocale || i18n.locale;
  const zh = activeLocale.startsWith('zh');
  const tr = useCallback(
    (key: ObservabilityMessageKey, params?: Record<string, string | number>): string => {
      const hostVal = i18n.t(key, params);
      if (hostVal !== key) return hostVal;
      return lookupObservabilityMessage(activeLocale, key, params);
    },
    [i18n, activeLocale],
  );

  const canDistill = commands.available('memory.distill');
  const distillDescriptionId = useId();
  const [kindFilter, setKindFilter] = useState('all');
  const principal = sdk.auth.getPrincipal();
  const owner = JSON.stringify([
    principal?.tenant_id, principal?.project_id, principal?.user_id, activeSessionId,
  ]);
  const scope = JSON.stringify([owner, principal?.role, principal?.permissions, capabilityGeneration]);
  const [distilling, setDistilling] = useState(false);
  const [distillResult, setDistillResult] = useState<DistillSessionResponse | null>(null);
  const [distillError, setDistillError] = useState(false);
  const generation = useRef(0);
  const onDenied = useCallback(() => {
    generation.current++;
    setDistilling(false);
    setDistillResult(null);
  }, []);
  const { result, capabilities, load } = useAuditQuery(sdk, scope, kindFilter, activeLocale, onDenied);
  const denied = result.status === 'failed' && result.error === 'obs.auditDenied';
  const loading = result.status === 'loading';
  const report = result.report;
  const telemetry = report?.summary;
  const averageTurns = report?.average_turns_per_session;
  const auditEntries = result.status === 'ready' ? result.report.audit : null;
  const filterName = tr(AUDIT_KINDS.find(k => k.id === kindFilter)?.key ?? 'obs.kind.all');
  const binding = report?.source_instance
    ? tr('obs.binding', { version: report.version, instance: report.source_instance })
    : null;


  useLayoutEffect(() => {
    setDistilling(false);
    setDistillResult(null);
    return () => { generation.current++; };
  }, [sdk, scope]);

  useLayoutEffect(() => { setDistillError(false); }, [sdk, owner]);

  const refresh = async () => {
    const started = generation.current;
    const complete = await load('refresh');
    if (complete && generation.current === started) setDistillError(false);
  };

  const handleDistill = async (): Promise<void> => {
    if (!activeSessionId || !canDistill || distilling || distillError) return;
    const started = generation.current;
    const current = () =>
      started === generation.current && sdk.scope.getSnapshot().sessionId === activeSessionId;
    setDistilling(true);
    setDistillResult(null);
    setDistillError(false);
    try {
      const result = await commands.execute<DistillSessionResponse>('memory.distill');
      if (!current()) return;
      if (result.session_id !== activeSessionId) {
        setDistillError(true);
        return;
      }
      setDistillResult(result);
      void load();
    } catch {
      if (current()) setDistillError(true);
    } finally {
      if (current()) setDistilling(false);
    }
  };

  return (
    <Panel className="workspace-body audit-panel">
      <div
        style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap', gap: 8 }}
      >
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8, fontWeight: 600, flexWrap: 'wrap', minWidth: 0 }}>
          <Activity size={16} />
          {tr('obs.title')}
          {binding && <small data-testid="audit-binding">{binding}</small>}
        </span>
        <Button
          type="button"
          className="btn"
          disabled={loading || distilling}
          onClick={() => void refresh()}
        >
          <RefreshCw size={13} />
          {loading ? tr('obs.refreshing') : tr('obs.refresh')}
        </Button>
      </div>

      {telemetry && (
        <div className="panel-grid">
          <div className="card">
            <div className="card-title">{tr('obs.kvCacheTitle')}</div>
            <div className="mono" data-testid="kv-cache-rate" style={{ fontSize: 26, fontWeight: 700 }}>
              {(telemetry.kv_cache_hit_rate * 100).toFixed(1)}%
            </div>
            <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>
              {Number.isFinite(telemetry.cached_tokens) && Number.isFinite(telemetry.cache_write_tokens) && tr('obs.kvCacheDetail', {
                cached: telemetry.cached_tokens,
                written: telemetry.cache_write_tokens,
              })}
            </div>
          </div>

          {Number.isFinite(telemetry.prompt_tokens) && Number.isFinite(telemetry.completion_tokens) &&
            <div className="card">
              <div className="card-title">{tr('obs.tokensTitle')}</div>
              <div className="mono" style={{ fontSize: 22, fontWeight: 700 }}>
                {(telemetry.prompt_tokens + telemetry.completion_tokens).toLocaleString(activeLocale)}
              </div>
              <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>
                {tr('obs.tokensDetail', {
                  prompt: telemetry.prompt_tokens.toLocaleString(activeLocale),
                  completion: telemetry.completion_tokens.toLocaleString(activeLocale),
                })}
              </div>
            </div>}

          {Number.isFinite(telemetry.total_sessions) && Number.isFinite(telemetry.total_turns) &&
            <div className="card">
              <div className="card-title">{tr('obs.sessionsTurnsTitle')}</div>
              <div className="mono" style={{ fontSize: 22, fontWeight: 700 }}>
                {telemetry.total_sessions} / {telemetry.total_turns}
              </div>
              <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>
                {typeof averageTurns === 'number' && <span>{tr('obs.average', { count: averageTurns.toFixed(2) })} · </span>}
                {Number.isFinite(telemetry.audit_events_count) && tr('obs.auditedDecisions', { count: telemetry.audit_events_count })}
              </div>
            </div>}
        </div>
      )}

      {capabilities && (
        <div className="card">
          <div className="card-title">
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              <Cpu size={15} />
              {tr('obs.capabilitiesTitle')}
            </span>
            <span className="pill">{tr('obs.sandboxBadge', { backend: capabilities.sandbox_backend })}</span>
          </div>
          <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8 }}>
            <span className={capabilities.lsp_active ? 'pill ok' : 'pill'}>
              {tr('obs.lspStatus', {
                state: capabilities.lsp_active
                  ? (capabilities.lsp_language ?? tr('obs.stateActive'))
                  : tr('obs.stateIdle'),
              })}
            </span>
            <span className={capabilities.docker_available ? 'pill ok' : 'pill'}>
              {tr('obs.dockerStatus', {
                state: capabilities.docker_available
                  ? tr('obs.stateAvailable')
                  : tr('obs.stateUnavailable'),
              })}
            </span>
            <span className={capabilities.vector_index_enabled ? 'pill ok' : 'pill'}>
              {tr('obs.vectorStatus', {
                state: capabilities.vector_index_enabled
                  ? tr('obs.stateEnabled')
                  : tr('obs.stateOff'),
              })}
            </span>
            <span className={capabilities.browser_mounted ? 'pill ok' : 'pill'}>
              {tr('obs.browserStatus', {
                state: capabilities.browser_mounted ? tr('obs.stateMounted') : tr('obs.stateOff'),
              })}
            </span>
            <span className={capabilities.cua_mounted ? 'pill ok' : 'pill'}>
              {tr('obs.cuaStatus', {
                state: capabilities.cua_mounted ? tr('obs.stateMounted') : tr('obs.stateOff'),
              })}
            </span>
          </div>
          {capabilities.detected_languages.length > 0 && (
            <div className="mono" style={{ fontSize: 11, color: 'var(--text-muted)' }}>
              {tr('obs.lspProbes', { languages: capabilities.detected_languages.join(' · ') })}
            </div>
          )}
        </div>
      )}

      {canDistill && !denied && (
        <div className="card">
          <div className="card-title">
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              <Sparkles size={15} />
              {tr('obs.distillTitle')}
            </span>
            <Button
              type="button"
              className="btn primary"
              aria-describedby={distillDescriptionId}
              disabled={!activeSessionId || distilling || distillError}
              onClick={() => void handleDistill()}
            >
              <Sparkles size={13} />
              {distilling ? tr('obs.distilling') : tr('obs.distillAction')}
            </Button>
          </div>
          <div id={distillDescriptionId} style={{ fontSize: 13, color: 'var(--text-secondary)' }}>
            {tr(activeSessionId ? 'obs.distillDescription' : 'obs.noSession')}
          </div>
          {activeSessionId && (
            <details className="session-details" key={owner}>
              <summary>{tr('obs.sessionDetails')}</summary>
              <div>{tr('obs.sessionId')} <code className="mono">{activeSessionId}</code></div>
            </details>
          )}
          {distillError && (
            <div role="alert" className="pill err">
              {zh
                ? '未能确认提炼结果。请先刷新并核对记忆和审计记录。'
                : 'Distillation could not be confirmed. Refresh and check memories and audit records before trying again.'}
            </div>
          )}
          {distillResult && distillResult.session_id === activeSessionId && (
            <div
              data-testid="distill-outcome"
              role="status"
              className={
                distillResult.index_failures ? 'pill warn' : distillResult.skipped ? 'pill' : 'pill ok'
              }
              style={{ alignSelf: 'flex-start' }}
            >
              {distillationOutcome(distillResult, zh)}
            </div>
          )}
        </div>
      )}

      <div className="card">
        <div className="card-title">
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            <ShieldCheck size={15} />
            {tr('obs.auditTitle')}
          </span>
          {auditEntries && <span className="pill" aria-hidden="true">{auditEntries.length}</span>}
        </div>

        <div role="group" aria-label={tr('obs.auditFilters')} style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
          {AUDIT_KINDS.map((k) => (
            <Button
              key={k.id}
              type="button"
              className={`btn ${kindFilter === k.id ? 'primary' : ''}`}
              style={{ padding: '3px 9px', fontSize: 12 }}
              aria-pressed={kindFilter === k.id}
              disabled={distilling}
              onClick={() => setKindFilter(k.id)}
            >
              {tr(k.key)}
            </Button>
          ))}
        </div>

        {result.status === 'failed' ? (
          <div role="alert" className="audit-alert">{filterName} · {tr(result.error)}</div>
        ) : (
          <div role="status" aria-atomic="true" className="card-subtitle">
            {auditEntries
              ? auditEntries.length
                ? tr('obs.auditCount', { kind: filterName, count: auditEntries.length })
                : <>{filterName} · <span>{tr('obs.auditEmpty')}</span></>
              : tr('obs.auditLoading', { kind: filterName })}
          </div>
        )}
        {auditEntries && auditEntries.length > 0 && (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
            {auditEntries.map((entry) => (
              <div
                key={entry.id}
                style={{
                  padding: 10,
                  borderRadius: 8,
                  background: 'var(--bg-elevated)',
                  border: '1px solid var(--border-subtle)',
                  display: 'flex',
                  flexDirection: 'column',
                  gap: 4,
                }}
              >
                <div
                  style={{
                    display: 'flex',
                    justifyContent: 'space-between',
                    alignItems: 'center',
                    gap: 8,
                    flexWrap: 'wrap',
                  }}
                >
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap', minWidth: 0 }}>
                    <span className="pill">{entry.kind}</span>
                    <span className="pill ok">{entry.verdict}</span>
                    <span className="mono" style={{ fontSize: 11, color: 'var(--text-muted)' }}>
                      {entry.agent_id} · {entry.tool_name}
                    </span>
                  </div>
                  <span className="mono" style={{ fontSize: 11, color: 'var(--text-muted)' }}>
                    {entry.latency_ms}ms · {new Date(entry.created_at_ms).toLocaleTimeString()}
                  </span>
                </div>
                {entry.rationale && (
                  <div style={{ fontSize: 12, color: 'var(--text-secondary)' }}>
                    {entry.rationale}
                  </div>
                )}
              </div>
            ))}
          </div>
        )}
      </div>
    </Panel>
  );
}
