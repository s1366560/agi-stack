import { useEffect, useRef, useState, type Dispatch, type SetStateAction } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { OpenskyStatusDto } from '@agistack/opensky-contracts/generated/OpenskyStatusDto';
import type { OpenskyStopReceiptDto } from '@agistack/opensky-contracts/generated/OpenskyStopReceiptDto';
import type { OpenskyI18nKey } from './locale';
import { fetchStatus, triggerEmergencyStop } from './openskyApi';

type Translate = (key: OpenskyI18nKey, params?: Record<string, string | number>) => string;
type Feedback = { message: string; alert?: boolean; check?: boolean };

const steps = ['modifiers', 'voice', 'recording', 'browser', 'agent'] as const;

function describeReceipt(receipt: OpenskyStopReceiptDto, tr: Translate): Feedback {
  const unresolved = steps.filter((step) =>
    receipt[step] !== 'confirmed' && (step === 'modifiers' || receipt[step] !== 'not_active'));
  if (!unresolved.length) return { message: tr('opensky.stop.confirmed') };
  return {
    message: tr('opensky.stop.partial', {
      steps: unresolved.map((step) => tr(`opensky.stop.${step}`)).join(', '),
    }),
    alert: true,
    check: unresolved.some((step) => receipt[step] === 'pending'),
  };
}

// A hung transport must not hide the emergency action. Timing out the UI wait
// neither cancels cleanup on the host nor sends another stop.
async function bounded<T>(work: Promise<T>, ms: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      work,
      new Promise<never>((_, reject) => { timer = setTimeout(reject, ms); }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

export function useEmergencyStop(
  sdk: PluginUiSdk,
  tr: Translate,
  setStatus: Dispatch<SetStateAction<OpenskyStatusDto | null>>,
  onResult?: (message: string) => void,
) {
  const [feedback, setFeedback] = useState<Feedback | null>(null);
  const request = useRef<string | undefined>(undefined);
  const principal = sdk.auth?.getPrincipal?.();
  useEffect(() => {
    setFeedback(null);
    return () => { request.current = undefined; };
  }, [sdk, principal?.tenant_id, principal?.user_id]);

  const report = (id: string, result: Feedback, status?: OpenskyStatusDto, scope: 'tenant' | 'user' = 'tenant') => {
    if (request.current !== id) return;
    if (status) setStatus((prev) => {
      if (prev && prev.updated_at_ms > status.updated_at_ms) return prev;
      // Only GET /status includes the current user's workflow checkpoint.
      return scope === 'user' ? status : { ...status, pending_workflow: prev?.pending_workflow };
    });
    setFeedback(result);
    onResult?.(result.message);
  };

  const uncertain = (): Feedback => ({
    message: tr('opensky.stop.unknown'), alert: true, check: true,
  });

  const check = async (id: string) => {
    if (request.current !== id) return;
    setFeedback({ message: tr('opensky.stop.checking') });
    const snapshot = await bounded(fetchStatus(sdk), 2500).catch(() => undefined);
    const receipt = snapshot?.last_stop;
    if (receipt?.request_id === id && receipt.scope === 'tenant') {
      report(id, describeReceipt(receipt, tr), snapshot, 'user');
    } else {
      report(id, uncertain());
    }
  };

  const stop = async () => {
    // randomUUID is secure-context only. getRandomValues is also available on
    // non-TLS intranet hosts, and the server accepts UUIDs in simple hex form.
    const id = typeof crypto.randomUUID === 'function'
      ? crypto.randomUUID()
      : Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, '0')).join('');
    request.current = id;
    setFeedback({ message: tr('opensky.bar.stopping') });
    try {
      const res = await bounded(triggerEmergencyStop(sdk, { request_id: id }), 8000);
      if (!res.receipt) {
        // Older hosts acknowledge the request without evidence for individual steps.
        report(id, res.stopped === true ? { message: tr('opensky.stop.requested') } : uncertain(), res.status);
      } else if (res.receipt.request_id === id && res.receipt.scope === 'tenant') {
        const result = describeReceipt(res.receipt, tr);
        report(id, res.stopped === true || result.alert ? result : uncertain(), res.status);
      } else {
        report(id, uncertain());
      }
    } catch (err) {
      const status = (err as { status?: number } | null)?.status;
      if (status === 401 || status === 403) {
        report(id, { message: tr(status === 401 ? 'opensky.error.unauthorized' : 'opensky.error.forbidden'), alert: true });
      } else {
        // Sandboxed SDK errors redact response bodies. Re-read only our own receipt.
        await check(id);
      }
    }
  };

  const notice = (testId: string) => feedback && (
    <div className={feedback.alert ? 'opensky-error' : 'opensky-notice'}
      role={feedback.alert ? 'alert' : 'status'} data-testid={testId}>
      <span>{feedback.message}</span>
      {feedback.check && (
        <button type="button" className="btn sm" onClick={() => request.current && void check(request.current)}>
          {tr('opensky.stop.check')}
        </button>
      )}
    </div>
  );

  return { stop, notice };
}
