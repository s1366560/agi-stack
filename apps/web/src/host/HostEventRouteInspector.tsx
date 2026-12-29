import { ConfirmDialog } from '@agistack/ui-primitives';
import { useAdminList, type AdminListState } from './useAdminList';
import { useI18n } from '@/i18n/localeRuntime';
import { InlineIssues } from './notifications/InlineIssues';
import { usePanel } from './notifications/panels';
import type { Access } from './settings/catalog';
import React, { useLayoutEffect, useEffect, useRef, useState } from 'react';
import { Pause, Play, Radio, RefreshCw, Route, Send } from 'lucide-react';

import { hostApiClient, subscribeHostEvents } from '@/services/hostApiClient';

import type { EventStreamFrameDto } from '@/generated/EventStreamFrameDto';

const MAX_LIVE_EVENTS = 100;

/**
 * Pure Host Event Bus & Dynamic Route Inspector (Responsibilities #3 & #4).
 */
type InspectorProps = {
  access: Access;
  destination?: {field?: string};
  registerCloseGuard?: (guard: () => boolean | string) => () => void;
};
const readEvents = () => hostApiClient.listEventAudit(100);
export function HostEventRouteInspector(props: InspectorProps): React.JSX.Element {
  return <Inspector key={JSON.stringify(props.access)} {...props} />;
}

function Inspector({ access, destination, registerCloseGuard }: InspectorProps): React.JSX.Element {
  const [subTab, setSubTab] = useState<'routes' | 'catalog' | 'log'>(access.can_inspect_routes ? 'routes' : 'catalog');
  const routeList = useAdminList(!!access.can_inspect_routes, hostApiClient.listRegisteredRoutes);
  const topicList = useAdminList(!!access.can_inspect_events, hostApiClient.listEventCatalog);
  const eventList = useAdminList(!!access.can_inspect_events, readEvents);
  const lists = [routeList, topicList, eventList].filter(list => list.enabled);
  const count = (list:AdminListState, extra = 0) =>
    list.phase === 'ready' ? list.rows.length + extra : t('security.state.' + list.phase);
  const denied = lists.some(list => list.phase === 'denied');
  const failed = lists.some(list => list.phase === 'failed' || list.retrying);
  const root = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const field = destination?.field;
    if ((field === 'routes' && access.can_inspect_routes) ||
        ((field === 'log' || field === 'catalog') && access.can_inspect_events)) {
      setSubTab(field);
      root.current?.querySelector<HTMLElement>(`[data-inspect="${field}"]`)?.focus();
    }
  }, [destination, access.can_inspect_routes, access.can_inspect_events]);
  const [liveEvents, setLiveEvents] = useState<EventStreamFrameDto[]>([]);
  const [liveEnabled, setLiveEnabled] = useState(true);
  const [pubTopic, setPubTopic] = useState('custom.ping');
  const [pubPayload, setPubPayload] = useState('{"hello":"world"}');
  const {t} = useI18n();
  const [delivered, setDelivered] = useState<number>();
  const [invalid, setInvalid] = useState(false);
  const [pending, setPending] = useState<Record<string,unknown>>();
  const [busy, setBusy] = useState(false);
  const [dirty, setDirty] = useState(false);
  const sending = useRef(false);
  useLayoutEffect(() => registerCloseGuard?.(() =>
    busy ? false : dirty ? t('security.discardDraft') : true
  ), [registerCloseGuard, busy, dirty, t]);
  useLayoutEffect(() => () => { sending.current = false; }, []);
  useLayoutEffect(() => {
    if (!denied) return;
    setLiveEvents([]);
    setPending(undefined);
    setDirty(false);
    setPubTopic('');
    setPubPayload('');
  }, [denied]);
  useEffect(() => {
    if (delivered == null) return;
    const timer = setTimeout(() => setDelivered(undefined), 3200);
    return () => clearTimeout(timer);
  }, [delivered]);
  const panel = usePanel('settings:inspector');

  const loadAll = () => Promise.all(lists.filter(list =>
    !failed || list.phase === 'failed').map(list => list.reload()));
  useEffect(() => {
    if (failed) panel.report('read','notice.eventRead');
    else panel.resolve('read');
  }, [failed, panel]);

  useEffect(() => {
    if (!liveEnabled || denied || !access.can_inspect_events) return;
    return subscribeHostEvents(['*'], (frame) => {
      setLiveEvents((prev) => [frame, ...prev].slice(0, MAX_LIVE_EVENTS));
    });
  }, [liveEnabled, denied, access.can_inspect_events]);

  const handlePublish = async (e: React.FormEvent): Promise<void> => {
    e.preventDefault();
    setDelivered(undefined);
    let payload: Record<string, unknown>;
    try {
      payload = JSON.parse(pubPayload);
      if (!payload || Array.isArray(payload) || typeof payload !== 'object') throw new TypeError();
    } catch {
      setInvalid(true);
      return;
    }
    setInvalid(false);
    if (access.can_publish_events && !denied && pubTopic.trim() && !sending.current) setPending(payload);
  };

  const publish = async () => {
    if (!pending || !access.can_publish_events || denied || sending.current) return;
    sending.current = true;
    setBusy(true);
    setPending(undefined);
    try {
      const res = await hostApiClient.publishEvent({ topic: pubTopic.trim(), payload: pending });
      if (!sending.current) return;
      if (!Number.isSafeInteger(res.delivered) || res.delivered < 0) throw Error();
      setDelivered(res.delivered);
      setDirty(false);
      await loadAll();
    } catch {
      if (sending.current) panel.report('publish','notice.checkPublish');
    } finally {
      sending.current = false;
      setBusy(false);
    }
  };

  return (
    <div
      ref={root}
      data-testid="host-event-route-inspector"
      style={{ display: 'flex', flexDirection: 'column', gap: 14 }}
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
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8, fontWeight: 600 }}>
          <Radio size={16} />
          {t('inspector.title')}
        </span>
        <div style={{ display: 'flex', gap: 6 }}>
          {access.can_inspect_events && !denied && <button
            type="button"
            className="btn ghost sm"
            onClick={() => setLiveEnabled((v) => !v)}
          >
            {liveEnabled ? <Pause size={12} /> : <Play size={12} />}
            {liveEnabled ? t('inspector.liveSse') : t('inspector.paused')}
          </button>}
          <button type="button" className="btn ghost sm" onClick={() => void loadAll()}>
            <RefreshCw size={12} />
            {t('common.refresh')}
          </button>
        </div>
      </div>

      <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
        {access.can_inspect_routes && <button
          type="button"
          className={`btn sm ${subTab === 'routes' ? 'primary' : 'ghost'}`}
          data-inspect="routes" onClick={() => setSubTab('routes')}
        >
          <Route size={12} />
          {t('inspector.tab.routes', { count: count(routeList) })}
        </button>}
        {access.can_inspect_events && <button
          type="button"
          className={`btn sm ${subTab === 'catalog' ? 'primary' : 'ghost'}`}
          data-inspect="catalog" onClick={() => setSubTab('catalog')}
        >
          {t('inspector.tab.catalog', { count: count(topicList) })}
        </button>}
        {access.can_inspect_events && <button
          type="button"
          className={`btn sm ${subTab === 'log' ? 'primary' : 'ghost'}`}
          data-inspect="log" onClick={() => setSubTab('log')}
        >
          {t('inspector.tab.log', { count: count(eventList, liveEvents.length) })}
        </button>}
      </div>

      <InlineIssues panel={panel} reload={() => void loadAll()} />
      {delivered != null && <div className="host-issue" role="status">{t('notice.published',{count:delivered})}</div>}
      {invalid && <div className="host-issue" role="alert">{t('settings.invalidJson')}</div>}

      <ConfirmDialog open={!!pending && !denied} destructive
        title={t('inspector.publish')} description={t('inspector.confirmTopic', {topic:pubTopic.trim()})}
        confirmLabel={t('inspector.confirmPublish')} cancelLabel={t('common.cancel')}
        onConfirm={() => void publish()} onCancel={() => setPending(undefined)} />
      {access.can_publish_events && !denied && <form
        className="card"
        onSubmit={(e) => void handlePublish(e)}
        style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}
      >
        <input
          aria-label={t('inspector.topicLabel')}
          className="text-input mono"
          style={{ width: 200 }}
          value={pubTopic}
          disabled={busy} onChange={(e) => { setDirty(true); setPubTopic(e.target.value); }}
          placeholder="topic.name"
        />
        <input
          aria-label={t('inspector.payloadLabel')}
          className="text-input mono"
          style={{ flex: 1, minWidth: 220 }}
          value={pubPayload}
          aria-invalid={invalid}
          disabled={busy} onChange={(e) => { setDirty(true); setPubPayload(e.target.value); setInvalid(false); }}
        />
        <button type="submit" disabled={busy || !pubTopic.trim()} className="btn primary sm">
          <Send size={12} />
          {t('inspector.publish')}
        </button>
      </form>}

      {subTab === 'routes' && (
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <div className="card-title">{t('inspector.routesTitle')}</div>
          {routeList.rows.map((r) => (
            <div
              key={`${r.plugin_id}:${r.method}:${r.full_path}`}
              style={{
                display: 'flex',
                justifyContent: 'space-between',
                gap: 8,
                fontSize: 12,
                borderBottom: '1px solid var(--border-subtle)',
                paddingBottom: 4,
              }}
            >
              <span className="mono">
                <strong>{r.method}</strong> {r.full_path}
              </span>
              <div style={{ display: 'flex', gap: 4 }}>
                <span className="pill mono">{r.plugin_id}</span>
                {r.permission && <span className="pill">{r.permission}</span>}
              </div>
            </div>
          ))}
        </div>
      )}

      {access.can_inspect_events && subTab === 'catalog' && (
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <div className="card-title">{t('inspector.catalogTitle')}</div>
          {topicList.rows.map((c, idx) => (
            <div
              key={`${c.owner_plugin}:${c.kind}:${c.topic}:${idx}`}
              style={{
                display: 'flex',
                justifyContent: 'space-between',
                gap: 8,
                fontSize: 12,
                borderBottom: '1px solid var(--border-subtle)',
                paddingBottom: 4,
              }}
            >
              <div>
                <span className="mono" style={{ fontWeight: 600 }}>
                  {c.topic}
                </span>{' '}
                <span style={{ color: 'var(--text-muted)' }}>{c.description}</span>
              </div>
              <div style={{ display: 'flex', gap: 4 }}>
                <span className="pill">{c.kind}</span>
                <span className="pill mono">{c.owner_plugin}</span>
              </div>
            </div>
          ))}
        </div>
      )}

      {subTab === 'log' && (
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <div className="card-title">
            {liveEnabled ? t('inspector.logTitleLive') : t('inspector.logTitlePaused')}
          </div>
          {liveEvents.map((e) => (
            <div
              key={`live-${e.seq}-${e.event_id}`}
              style={{
                display: 'flex',
                justifyContent: 'space-between',
                gap: 8,
                fontSize: 12,
                borderBottom: '1px solid var(--border-subtle)',
                paddingBottom: 4,
              }}
            >
              <span className="mono">
                [{t('inspector.liveTag', { seq: e.seq })}] [{e.source_plugin}] {e.topic}
              </span>
              <span className="pill ok">{e.tenant_id}</span>
            </div>
          ))}
          {eventList.rows.map((e) => (
            <div
              key={e.seq}
              style={{
                display: 'flex',
                justifyContent: 'space-between',
                gap: 8,
                fontSize: 12,
                borderBottom: '1px solid var(--border-subtle)',
                paddingBottom: 4,
              }}
            >
              <span className="mono">
                #{e.seq} [{e.source_plugin}] {e.topic} ({e.kind}) -&gt; {e.delivered_count}
              </span>
              <span className={e.error ? 'pill err' : 'pill ok'}>
                {e.error ? t('notice.deliveryFailed') : e.tenant_id}
              </span>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
