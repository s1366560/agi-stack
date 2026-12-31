import type { DesktopReviewAction } from '@agistack/plugin-contracts/generated/DesktopReviewAction';
import type { DesktopReviewRequest } from '@agistack/plugin-contracts/generated/DesktopReviewRequest';
import { DesktopReview } from './DesktopReview';
import { InterruptedProgress } from './timeline/InterruptedProgress';
import { latestReceipt, operationPath } from './operationPath';
import { useEffect, useRef, useState } from 'react';
import type { AgentResumeRequest } from '@agistack/plugin-contracts/generated/AgentResumeRequest';
import type { OperationReceipt } from '@agistack/plugin-contracts/generated/OperationReceipt';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { translateLocal } from './locale';

interface Props {
  sessionId: string;
  operationId: string;
  routes: Pick<PluginUiSdk['routes'], 'fetch'>;
  navigate?: (view: string) => void;
  application?: string;
  successorId?: string;
}

export function ResumeTurn({sessionId, operationId, routes, navigate, application, successorId}: Props) {
  const { t, locale } = useI18n();
  const tr = (key: Parameters<typeof translateLocal>[0]) => translateLocal(key, locale, t);
  const [verifyTarget, setVerifyTarget] = useState(false);
  const [receipt, setReceipt] = useState<OperationReceipt>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(false);
  const request = useRef<{ id: string; body: AgentResumeRequest } | undefined>(undefined);
  const [refresh, setRefresh] = useState(0);
  const serial = useRef(0);
  useEffect(() => {
    const generation = ++serial.current;
    let stopped = false;
    setError(false);
    latestReceipt(routes, sessionId, operationId)
      .then(r => {
        if (stopped || serial.current !== generation) return;
        if (r.desktop_review && (r.successor_id || r.desktop_review.state === 'waiting')) setVerifyTarget(false);
        setReceipt(r);
      })
      .catch(() => { if (!stopped && serial.current === generation) setError(true); });
    return () => { stopped = true; };
  }, [sessionId, operationId, routes, refresh]);

  const code = receipt?.failure?.code;
  const consent = code === 'CUA_APP_CONSENT_REQUIRED';
  const permission = consent ? tr('resume.application') : code === 'CUA_ACCESSIBILITY_REQUIRED' || code === 'OPENSKY_ACCESSIBILITY_REQUIRED'
    ? tr('resume.accessibility') : code === 'CUA_SCREEN_RECORDING_REQUIRED' || code === 'OPENSKY_SCREEN_RECORDING_REQUIRED'
      ? tr('resume.screen') : code === 'OPENSKY_MICROPHONE_REQUIRED' ? tr('resume.microphone') : null;
  const submitting = useRef(false);
  useEffect(() => {
    if (!permission || busy) return;
    const recheck = () => setRefresh(n => n + 1);
    window.addEventListener('focus', recheck);
    return () => window.removeEventListener('focus', recheck);
  }, [permission, busy]);

  const waiting = receipt?.desktop_review?.state === 'waiting';
  useEffect(() => {
    if (!waiting || busy || error) return;
    const timer = window.setTimeout(() => setRefresh(n => n + 1), 1200);
    return () => window.clearTimeout(timer);
  }, [waiting, busy, error, receipt]);

  async function decide(action: DesktopReviewAction) {
    if (submitting.current || busy || !receipt?.desktop_review || receipt.revision == null) return;
    const id = receipt.operation_id;
    const body: DesktopReviewRequest = {
      session_id: sessionId, expected_revision: receipt.revision, request_id: crypto.randomUUID(),
      permission_revision: receipt.desktop_review.revision, action,
    };
    submitting.current = true;
    serial.current++;
    setError(false);
    setBusy(true);
    setVerifyTarget(false);
    try {
      const next = await routes.fetch<OperationReceipt>(operationPath(id) + '/review?action=desktop', {
        method: 'POST', body: JSON.stringify(body),
      });
      if (next.session_id !== sessionId || next.operation_id !== id) throw new Error();
      setReceipt(next);
    } catch {
      setVerifyTarget(true);
      setRefresh(n => n + 1);
    } finally { submitting.current = false; setBusy(false); }
  }

  async function resume() {
    if (submitting.current || busy || receipt?.revision == null) return;
    submitting.current = true;
    setBusy(true);
    try {
      const id = receipt.operation_id;
      if (request.current?.id !== id || request.current.body.expected_revision !== receipt.revision) {
        request.current = { id, body: { session_id:sessionId, expected_revision:receipt.revision, request_id:crypto.randomUUID() } };
      }
      const next = await routes.fetch<OperationReceipt>(operationPath(id) + '/review?action=resume', {
        method:'POST', body:JSON.stringify(request.current.body),
      });
      if (next.session_id !== sessionId) throw new Error();
      setVerifyTarget(false);
      setReceipt(next);
    } catch {
      if (permission) {
        setVerifyTarget(true);
        setRefresh(n => n + 1);
      } else setError(true);
    } finally { submitting.current = false; setBusy(false); }
  }
  if (successorId && (receipt?.operation_id !== operationId || receipt.successor_id !== successorId ||
    !consent || !receipt.desktop_review || !['allowed','revoked','cleanup_required'].includes(receipt.desktop_review.state))) {
    return null;
  }
  if (error && !receipt?.desktop_review) return <button className="btn sm" onClick={() => setRefresh(n => n + 1)}>
    {tr('resume.connectionLost')}</button>;
  if (receipt?.status === 'completed') return <p role="status">{tr('resume.completed')}</p>;
  if (receipt && ['unknown','accepted','running','cancelling'].includes(receipt.status)) {
    return <div role="status">
      {receipt.status === 'unknown' ? tr('resume.continuationUnconfirmed') : tr('resume.resuming')}
      <button className="btn sm" onClick={() => setRefresh(n => n + 1)}>{tr('resume.checkProgress')}</button>
    </div>;
  }
  if (permission && receipt?.status === 'failed') {
    if (receipt.desktop_review && receipt.revision != null && receipt.operation_id === operationId) {
      return <DesktopReview receipt={receipt} busy={busy} failed={verifyTarget || error}
        decide={decide} resume={resume} recheck={() => { setVerifyTarget(false); setRefresh(n => n + 1); }} />;
    }
    const ready = receipt.failure?.actions.includes('resume');
    const view = code?.startsWith('CUA_') ? 'agistack.cua:computer-use' : 'agistack.opensky:opensky-workbench';
    return <div role="status" className="turn-resume">
      <span>{permission}{consent && receipt.operation_id === operationId && application && <> · <code>{application}</code></>}
        {' · '}{tr(ready ? 'resume.permissionReady' : consent ? 'resume.approveApp'
          : code === 'OPENSKY_SCREEN_RECORDING_REQUIRED' ? 'resume.sharing' : 'resume.permissionPending')}</span>
      {receipt.failure?.effect === 'applied' && <span>{tr('resume.progress')}</span>}
      {verifyTarget && <span role="alert">{tr('resume.verifyTarget')}</span>}
      {!ready && navigate && <button className="btn sm" onClick={() => navigate(view)}>{tr('resume.permissions')}</button>}
      <button className="btn sm" disabled={busy} onClick={() => setRefresh(n => n + 1)}>{tr('resume.recheck')}</button>
      {ready && <button className="btn sm" disabled={busy} onClick={() => void resume()}>{tr('resume.continue')}</button>}
    </div>;
  }
  if (!receipt || receipt.operation_id !== operationId || receipt.status !== 'failed' ||
      !receipt.failure?.actions.includes('resume')) return null;
  if (code === 'OUTPUT_LIMIT' || code === 'INCOMPLETE_TOOL_CALL') {
    return <div role="status" className="turn-resume">
      {tr('resume.truncationNote')}
      <button type="button" className="btn sm" disabled={busy} onClick={() => void resume()}>
        {tr('resume.smallerSteps')}
      </button>
    </div>;
  }
  const partial = receipt.failure.code === 'PARTIAL_RESPONSE';
  return <div role="status" className="turn-resume">
    {partial ? tr('resume.partialInterrupted') : tr('resume.checkpointSaved')}
    <button type="button" className="btn sm" disabled={busy} onClick={() => void resume()}>
      {partial ? tr('resume.confirmRegeneration') : tr('resume.continue')}
    </button>
  </div>;
}

export function TurnProgress({events, turn, status, endReason, sessionId, operationId, routes, navigate}: Omit<Props,'operationId'> & {
  events: readonly SessionEventDto[]; turn:number; status:string; endReason?:string | null; operationId?:string;
}) {
  const { t, locale } = useI18n();
  const tr = (key: Parameters<typeof translateLocal>[0]) => translateLocal(key, locale, t);
  let application: string | undefined;
  for (let i = events.length - 1; i >= 0; i--) {
    const e = events[i].payload;
    if (status === 'running' && (e.type === 'assistant_message' || e.type === 'step_end')) break;
    if (!application && e.type === 'tool_result' && e.data.turn === turn &&
        e.data.error?.code === 'CUA_APP_CONSENT_REQUIRED') {
      const wait = e.data.meta?.desktop_permission;
      const target = wait && typeof wait === 'object' && 'target' in wait ? wait.target : null;
      const id = target && typeof target === 'object' && 'consent_app' in target ? target.consent_app : null;
      if (typeof id === 'string' && id.length <= 255 && /^[A-Za-z0-9-]+(?:[.][A-Za-z0-9-]+)+$/.test(id)) application = id;
    }
    if (e.type !== 'plugin_custom' || e.data.plugin_id !== 'agistack.agent-runtime') continue;
    const data = e.data.payload;
    if (!data || typeof data !== 'object' || !('turn' in data) || data.turn !== turn) continue;
    if (e.data.event_type === 'operation.bound.v1' && 'message' in data &&
        typeof data.message === 'string' && data.message.startsWith('op-')) {
      operationId = data.message.slice(3);
      break;
    }
    if (status === 'running' && e.data.event_type === 'model.retry.v1' &&
        'attempt' in data && typeof data.attempt === 'number' && 'code' in data && typeof data.code === 'string') {
      return <p role="status">{tr('resume.modelRetry')} · {data.attempt}/6</p>;
    }
  }
  const interrupted = status === 'failed' || (status === 'stopped' && endReason === 'max_tokens');
  return interrupted ? <>
    <InterruptedProgress events={events} turn={turn} />
    {operationId && <ResumeTurn key={sessionId + '/' + operationId} {...{sessionId,operationId,routes,navigate,application}} />}
  </> : null;
}
