import type React from 'react';
import { useCallback, useEffect, useRef, useState } from 'react';
import {
  Activity,
  Lock,
  OctagonAlert,
  RefreshCw,
  Sparkles,
  Unlock,
} from 'lucide-react';
import { useI18n, usePluginScope, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { OpenskyBadgeDto } from '@agistack/opensky-contracts/generated/OpenskyBadgeDto';
import type { OpenskyStatusDto } from '@agistack/opensky-contracts/generated/OpenskyStatusDto';
import type { OpenskyStreamEvent } from '@agistack/opensky-contracts/generated/OpenskyStreamEvent';

import { ScreenSharing } from './ScreenSharing';
import { translateOpensky, type OpenskyI18nKey } from './locale';
import {
  fetchStatus,
  fetchWindowLock,
  formatOpenskyError,
  setWindowLock,
  submitCommand,
  useOpenskyStream,
  type WindowLockResponse,
} from './openskyApi';
import { useEmergencyStop } from './useEmergencyStop';

export interface OpenskyLiveTabProps {
  sdk: PluginUiSdk;
}

interface TimelineEntry {
  id: number;
  kind: string;
  summary: string;
}

const MAX_TIMELINE_ENTRIES = 25;

export function OpenskyLiveTab({ sdk }: OpenskyLiveTabProps): React.JSX.Element {
  const { capabilityGeneration } = usePluginScope(sdk);
  return <OpenskyStatus key={capabilityGeneration} sdk={sdk}/>;
}

function OpenskyStatus({sdk}: OpenskyLiveTabProps) {
  const { locale: scopeLocale } = usePluginScope(sdk);
  const { t, locale: i18nLocale } = useI18n();
  const activeLocale = scopeLocale || i18nLocale || 'en';
  const tr = useCallback(
    (key: OpenskyI18nKey, params?: Record<string, string | number>) =>
      translateOpensky(key, activeLocale, t, params),
    [activeLocale, t],
  );

  const [status, setStatus] = useState<OpenskyStatusDto | null>(null);
  const [windowLock, setWindowLockState] = useState<WindowLockResponse | null>(null);
  const [badges, setBadges] = useState<OpenskyBadgeDto[]>([]);
  const [timeline, setTimeline] = useState<TimelineEntry[]>([]);
  const [loading, setLoading] = useState(false);
  const [changingLock, setChangingLock] = useState(false);
  const serial = useRef(0);
  const target = useRef<string | undefined>(undefined);
  const updateTarget = useCallback((next:OpenskyStatusDto) => {
    const key = JSON.stringify([next.selected_display_id, next.window_locked, next.locked_window_title]);
    if (target.current !== key) setBadges([]);
    target.current = key;
  }, []);
  const [error, setError] = useState<string | null>(null);

  const pushTimeline = useCallback((kind: string, summary: string) => {
    setTimeline((prev) => {
      const nextId = prev.length > 0 ? prev[0].id + 1 : 1;
      return [{ id: nextId, kind, summary }, ...prev].slice(0, MAX_TIMELINE_ENTRIES);
    });
  }, []);

  const loadSnapshot = useCallback(async () => {
    const token = ++serial.current;
    setLoading(true);
    setError(null);
    try {
      const [nextStatus, nextLock] = await Promise.all([
        fetchStatus(sdk),
        fetchWindowLock(sdk).catch(() => null),
      ]);
      if (serial.current !== token) return;
      if (typeof nextStatus?.window_locked !== 'boolean') throw Error();
      updateTarget(nextStatus);
      setStatus(nextStatus);
      setWindowLockState(typeof nextLock?.window_locked === 'boolean' ? nextLock : null);
    } catch (err) {
      if (serial.current !== token) return;
      setStatus(null);
      setWindowLockState(null);
      setBadges([]);
      setTimeline([]);
      setError(formatOpenskyError(err, tr));
    } finally {
      if (serial.current === token) setLoading(false);
    }
  }, [sdk, tr, updateTarget]);

  useEffect(() => {
    void loadSnapshot();
    return () => { ++serial.current; };
  }, [loadSnapshot]);

  const applyStatus = useCallback((next: OpenskyStatusDto) => {
    ++serial.current;
    setLoading(false);
    updateTarget(next);
    setStatus(next);
    setWindowLockState((prev) => ({
      window_locked: next.window_locked,
      window_id: next.window_locked && prev?.title === next.locked_window_title ? prev.window_id : null,
      title: next.locked_window_title,
    }));
  }, [updateTarget]);

  const handleEvent = useCallback(
    (event: OpenskyStreamEvent) => {
      switch (event.kind) {
        case 'status':
          applyStatus(event.status);
          break;
        case 'note':
          pushTimeline('note', event.text);
          break;
        case 'transcript':
          pushTimeline('transcript', event.text);
          break;
        case 'voice_level':
          break;
        case 'action_proposed':
          pushTimeline('action', `${event.proposal} (${event.risk_cost})`);
          break;
        case 'action_completed':
          pushTimeline(
            'action',
            `${event.action}: ${event.ok ? 'ok' : 'failed'}${event.detail ? ` - ${event.detail}` : ''}`,
          );
          break;
        case 'consent_required':
          pushTimeline('consent', `${event.title} [${event.risk_cost}]`);
          break;
        case 'consent_resolved':
          pushTimeline('consent', event.approved ? 'Approved' : 'Denied');
          break;
        case 'badges_updated':
          setBadges(event.badges);
          break;
        case 'workflow_progress':
          pushTimeline(
            'workflow',
            `${event.workflow_id} ${event.step_index + 1}/${event.total_steps}: ${event.status}`,
          );
          break;
        case 'error':
          pushTimeline('error', `${event.code}: ${event.message}`);
          break;
      }
    },
    [pushTimeline, applyStatus],
  );

  useOpenskyStream(sdk, handleEvent);

  const handleToggleWindowLock = async (): Promise<void> => {
    if (!status || changingLock || loading) return;
    setChangingLock(true);
    setError(null);
    try {
      const locked = windowLock?.window_locked ?? status?.window_locked ?? false;
      const next = await setWindowLock(sdk, locked ? { release: true } : { lock: true });
      updateTarget({...status,window_locked:next.window_locked,locked_window_title:next.title});
      setWindowLockState(next);
      setStatus((prev) =>
        prev
          ? {
              ...prev,
              window_locked: next.window_locked,
              locked_window_title: next.title,
            }
          : prev,
      );
    } catch (err) {
      setStatus(null);
      setWindowLockState(null);
      setBadges([]);
      setError(formatOpenskyError(err, tr));
    } finally {
      setChangingLock(false);
    }
  };

  const emergency = useEmergencyStop(sdk, tr, setStatus, (message) => pushTimeline('stop', message));

  const handleClickBadge = async (num: number): Promise<void> => {
    try {
      await submitCommand(sdk, {
        text: `/badges click ${num}`,
        locale: activeLocale,
        source: 'live_tab',
        session_id: null,
        display_id: status?.selected_display_id ?? null,
        window_only: null,
      });
    } catch (err) {
      setError(formatOpenskyError(err, tr));
    }
  };

  const isLocked = windowLock?.window_locked ?? status?.window_locked ?? false;
  const lockedTitle = windowLock?.title ?? status?.locked_window_title ?? '';

  return (
    <div className="opensky-live-root" data-testid="opensky-live-tab">
      <div className="opensky-live-header">
        <div className="opensky-inline-title">
          <Sparkles size={15} />
          <strong>{tr('opensky.live.title')}</strong>
          <span className={status?.active ? 'pill ok' : 'pill'}>
            {status?.mode ?? tr('opensky.settings.displayUnknown')}
          </span>
        </div>
        <div className="opensky-row-actions">
          <button
            type="button"
            className="btn sm"
            disabled={loading || changingLock}
            onClick={() => void loadSnapshot()}
          >
            <RefreshCw size={12} />
            {tr('opensky.workbench.refresh')}
          </button>
          <button
            type="button"
            className="btn danger sm"
            data-testid="opensky-live-stop-btn"
            onClick={() => {
              ++serial.current;
              setLoading(false);
              setBadges([]);
              setWindowLockState(null);
              void emergency.stop();
            }}
          >
            <OctagonAlert size={12} />
            {tr('opensky.bar.stop')}
          </button>
        </div>
      </div>

      {emergency.notice('opensky-live-notice')}
      <ScreenSharing sdk={sdk} status={status} onStatus={applyStatus} onError={setError} tr={tr} />
      {error && (
        <div className="opensky-error" role="alert" data-testid="opensky-live-error">
          {error}
        </div>
      )}

      <div className="opensky-muted">{tr('opensky.live.stopScope')}</div>
      {status && <section className="opensky-live-card" data-testid="opensky-live-window-lock">
        <div>{tr('opensky.settings.display')} · <strong>{status.selected_display_id || tr('opensky.settings.displayUnknown')}</strong></div>
        <div className="opensky-card-header">
          <div className="opensky-inline-title">
            {isLocked ? <Lock size={14} /> : <Unlock size={14} />}
            <strong>{tr('opensky.live.windowLock')}</strong>
          </div>
          <button
            type="button"
            className="btn sm"
            data-testid="opensky-live-window-lock-toggle"
            disabled={loading || changingLock}
            onClick={() => void handleToggleWindowLock()}
          >
            {isLocked ? tr('opensky.live.releaseLock') : tr('opensky.live.lockWindow')}
          </button>
        </div>
        <p className="opensky-muted">
          {isLocked
            ? tr('opensky.live.lockedTo', { title: lockedTitle || tr('opensky.settings.displayUnknown') })
            : tr('opensky.live.unlocked')}
        </p>
        {(status.active_model || status.active_realtime_model) && <details>
          <summary>{tr('opensky.live.models')}</summary>
          {status.active_model && <div>{status.active_model}</div>}
          {status.active_realtime_model && <div>{status.active_realtime_model}</div>}
        </details>}
      </section>}

      {status && badges.length > 0 && (
        <section className="opensky-live-card" data-testid="opensky-live-badges">
          <div className="opensky-card-header">
            <strong>{tr('opensky.live.badges')}</strong>
            <span className="count-badge">{badges.length}</span>
          </div>
          <div className="opensky-badges-strip">
            {badges.slice(0, 16).map((badge) => (
              <button
                key={badge.control_ref}
                type="button"
                className="btn sm"
                onClick={() => void handleClickBadge(badge.number)}
              >
                <span className="count-badge">{badge.number}</span>
                <span>{badge.label}</span>
              </button>
            ))}
          </div>
        </section>
      )}

      <section className="opensky-live-card" data-testid="opensky-live-timeline">
        <div className="opensky-card-header">
          <div className="opensky-inline-title">
            <Activity size={14} />
            <strong>{tr('opensky.live.timeline')}</strong>
          </div>
        </div>
        {timeline.length === 0 ? (
          <p className="opensky-muted">{tr('opensky.live.emptyTimeline')}</p>
        ) : (
          <ul className="opensky-timeline-list">
            {timeline.map((item) => (
              <li key={item.id} className="opensky-timeline-item">
                <span className="pill">{item.kind}</span>
                <span>{item.summary}</span>
              </li>
            ))}
          </ul>
        )}
      </section>
    </div>
  );
}
