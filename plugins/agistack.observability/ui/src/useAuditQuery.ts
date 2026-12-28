import { useCallback, useLayoutEffect, useRef, useState } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { CapabilitiesStatusDto } from '@agistack/plugin-contracts/generated/CapabilitiesStatusDto';
import type { ObservabilityRefreshDto as Report } from '@agistack/observability-contracts/generated/ObservabilityRefreshDto';
import { lookupObservabilityMessage } from './locale';

const VIEW_ID = 'agistack.observability:observability';
type Failure = 'obs.auditDenied' | 'obs.auditFailure' | 'obs.readFailure' | 'obs.bindingFailure';
type Read =
  | { status: 'loading'; kind: string; report?: Report }
  | { status: 'failed'; kind: string; error: Failure; report?: Report }
  | { status: 'ready'; kind: string; report: Report };

function checked(kind: string, report: Report): Read {
  if (report?.failed_stage === 'binding') return { kind, status: 'failed', error: 'obs.bindingFailure' };
  if (!report?.summary || !Number.isFinite(report.summary.kv_cache_hit_rate)) {
    return { kind, status: 'failed', error: 'obs.readFailure' };
  }
  // A provider can return successful telemetry and a failed audit in one
  // envelope. Never turn that partial response into a successful empty audit.
  if (report.failed_stage || !Array.isArray(report.audit) ||
    !report.audit.every(row => typeof row?.id === 'string' && typeof row.kind === 'string' &&
      (kind === 'all' || row.kind === kind))) {
    return { kind, status: 'failed', error: 'obs.auditFailure', report };
  }
  return { kind, status: 'ready', report };
}

export function useAuditQuery(
  sdk: PluginUiSdk, scope: string, kind: string, locale: string, onDenied: () => void,
) {
  const { commands, routes, ui } = sdk;
  const [read, setRead] = useState<Read>({ kind, status: 'loading' });
  const [capabilities, setCapabilities] = useState<CapabilitiesStatusDto | null>(null);
  const current = useRef<AbortController | null>(null);
  const probe = useRef(0);
  const lastFilter = useRef({ sdk, scope, kind });
  const language = useRef(locale);
  useLayoutEffect(() => { language.current = locale; }, [locale]);

  // Optional provider status must not delay or suppress telemetry. Filter
  // changes only update the report, never re-run the capability command.
  const loadCapabilities = useCallback(async () => {
    const ticket = ++probe.current;
    setCapabilities(null);
    try {
      if (!commands.available('capabilities.status')) return;
      const cap = await commands.execute<CapabilitiesStatusDto>('capabilities.status');
      if (ticket === probe.current && Array.isArray(cap?.detected_languages)) setCapabilities(cap);
    } catch { /* This optional section stays hidden without a status. */ }
  }, [commands]);

  const load = useCallback(async (source: 'auto' | 'filter' | 'refresh' = 'auto') => {
    current.current?.abort();
    const controller = new AbortController();
    const { signal } = controller;
    current.current = controller;
    setRead(previous => ({
      kind, status: 'loading',
      // Only the audit depends on this filter. Keep the global cards stationary.
      report: source === 'filter' && previous.report
        ? { ...previous.report, audit: [] } : undefined,
    }));
    if (source !== 'filter') void loadCapabilities();
    const params = new URLSearchParams({ include_audit: 'true', limit: '100' });
    if (kind !== 'all') params.set('kind', kind);
    let next: Read;
    try {
      const report = await routes.fetch<Report>('/summary?' + params, { signal });
      if (signal.aborted) return false;
      next = checked(kind, report);
    } catch (error) {
      if (signal.aborted) return false;
      const denied = !!error && typeof error === 'object' && 'status' in error &&
        (error.status === 401 || error.status === 403);
      next = { kind, status: 'failed', error: denied ? 'obs.auditDenied' : 'obs.readFailure' };
    }
    setRead(next);
    if (next.status === 'ready') {
      ui.withdrawNotice?.('audit-load', 'resolved');
      return true;
    }
    if (next.status === 'failed') {
      if (!next.report) {
        probe.current++;
        setCapabilities(null);
      }
      if (next.error === 'obs.auditDenied') {
        onDenied();
        ui.withdrawNotice?.('audit-load', 'removed');
      } else if (source === 'auto') {
        ui.publishNotice?.({
          id: 'audit-load', viewId: VIEW_ID, suppressWhenVisible: true,
          title: lookupObservabilityMessage(language.current, next.error),
          action: {
            id: 'open_record', label: lookupObservabilityMessage(language.current, 'obs.viewAudit'),
            run: () => ui.navigate(VIEW_ID)
          },
        });
      }
    }
    return false;
  }, [kind, loadCapabilities, routes, ui, onDenied]);

  useLayoutEffect(() => () => { probe.current++; }, [sdk, scope]);
  useLayoutEffect(() => {
    const previous = lastFilter.current;
    const source = previous.sdk === sdk && previous.scope === scope && previous.kind !== kind
      ? 'filter' : 'auto';
    lastFilter.current = { sdk, scope, kind };
    void load(source);
    return () => current.current?.abort();
  }, [sdk, scope, kind, load]);

  const result: Read = read.kind === kind ? read : { kind, status: 'loading' };
  return { result, capabilities, load };
}
