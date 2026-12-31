import { translateLocal } from './locale';
import { useEffect, useRef, useState } from 'react';
import { useI18n, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { OperationReceipt } from '@agistack/plugin-contracts/generated/OperationReceipt';
import { MarkdownBody } from '@agistack/ui-primitives';
import { getSessionStoreResetEpoch, useSessionStore, type PendingUserInput } from './sessionStore';
import { remoteAnswer, remoteReceipt, type RemoteDelivery } from './remoteDelivery';
import { receiptPath } from './operationPath';
import { UserAttachments } from './timeline/MessagePrimitives';

const polling = new Set(['accepted','running','pending','cancelling','unknown']);

export function RemoteTurn({sid, input, initial, routes, forget, stopping, error, onReply}: {
  sid: string; input: PendingUserInput; initial: RemoteDelivery; onReply?: () => void;
  routes: Pick<PluginUiSdk['routes'],'fetch'>; forget: () => Promise<void>; stopping: boolean; error: string;
}) {
  const { t, locale } = useI18n();
  const binding = useRef(initial);
  const [latest,setLatest] = useState(initial);
  const [answer,setAnswer] = useState<string>();
  const [unconfirmed,setUnconfirmed] = useState(false);
  const [checking,setChecking] = useState(false);
  const [manual,setManual] = useState(0);
  const created = useSessionStore(s => s.sessionSummaries[sid]?.created_at_ms);
  const attachments = useSessionStore(s => s.attachmentsBySession[sid]);
  const active = useSessionStore(s => s.activeSessionId === sid);
  const id = input.id;
  const stale = created != null && latest.session_created_at_ms != null &&
    latest.session_created_at_ms !== created;

  useEffect(() => {
    if (!active || stale) return;
    const epoch = getSessionStoreResetEpoch();
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const current = () => !cancelled && getSessionStoreResetEpoch() === epoch &&
      useSessionStore.getState().activeSessionId === sid &&
      useSessionStore.getState().sessionSummaries[sid]?.created_at_ms === created;
    const path = receiptPath(sid,id);
    let observed = binding.current;
    let polls = 0;
    const read = async (includeAnswer = false) => {
      if (!current()) return;
      setChecking(true);
      try {
        if (!includeAnswer) {
          const receipt = await routes.fetch<OperationReceipt>(path);
          if (!current()) return;
          const next = remoteReceipt(receipt,sid,id,created,observed);
          if (!next) throw new Error();
          binding.current = observed = next;
          setLatest(next);
        }
        if (observed.status === 'completed') {
          const result = await routes.fetch<OperationReceipt>(path+'&include_final_text=true',{cache:'no-store'});
          if (!current()) return;
          const text = remoteAnswer(result,sid,id,created,observed);
          if (text == null) throw new Error();
          setAnswer(text);
          onReply?.();
        }
        setUnconfirmed(false);
        if (polling.has(observed.status)) schedule();
      } catch {
        if (!current()) return;
        setUnconfirmed(true);
        if (polling.has(observed.status)) schedule();
      } finally {
        if (current()) setChecking(false);
      }
    };
    function schedule() {
      // Back off for offline devices. A manual check always starts a fresh window.
      if (polls < 20) timer = setTimeout(() => void read(), Math.min(1500 * 2 ** polls++, 15000));
    }
    if (manual) void read();
    else if (observed.status === 'completed') void read(true);
    else if (polling.has(observed.status)) schedule();
    return () => { cancelled = true; clearTimeout(timer); };
  }, [routes,sid,id,active,created,stale,manual,onReply]);

  if (!active) return null;
  const uncertain = stale || unconfirmed;
  const completed = !uncertain && latest.status === 'completed' && answer !== undefined;
  const title = uncertain ? translateLocal('remote.unconfirmed', locale, t)
    : latest.status === 'completed' && !completed ? translateLocal('remote.verifying', locale, t)
    : translateLocal(`remote.status.${latest.status}`, locale, t);
  return <section className="remote-turn" data-testid="remote-turn">
    <div className="user-turn-row">
      {!!input.attachmentIds?.length && <UserAttachments imageIds={input.attachmentIds}
        attachmentMetaById={new Map(attachments?.map(item => [item.id,item]))} />}
      {input.text && <article className="message-card user"><MarkdownBody text={input.text}/></article>}
    </div>
    <div className="remote-status">
      <span role="status">{title}</span>
      {!completed && <div className="delivery-actions">
        <button type="button" className="btn sm" disabled={stopping || checking || stale}
          onClick={() => setManual(n=>n+1)}>{translateLocal('delivery.checkReceipt', locale, t)}</button>
        <button type="button" className="btn ghost sm" disabled={stopping}
          onClick={() => void forget()}>{translateLocal('delivery.stopTracking', locale, t)}</button>
      </div>}
    </div>
    {error && <p role="alert">{error}</p>}
    {completed && <article className="assistant-prose"><MarkdownBody text={answer}/></article>}
  </section>;
}
