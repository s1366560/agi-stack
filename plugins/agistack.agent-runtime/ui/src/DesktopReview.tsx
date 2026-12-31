import type { DesktopReviewAction } from '@agistack/plugin-contracts/generated/DesktopReviewAction';
import type { OperationReceipt } from '@agistack/plugin-contracts/generated/OperationReceipt';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { translateLocal, type I18nKey } from './locale';

interface Props {
  receipt: OperationReceipt;
  busy: boolean;
  failed: boolean;
  decide: (action: DesktopReviewAction) => void;
  recheck: () => void;
  resume: () => void;
}

export function DesktopReview({ receipt, busy, failed, decide, recheck, resume }: Props) {
  const { t, locale } = useI18n();
  const tr = (key: I18nKey) => translateLocal(key, locale, t);
  const review = receipt.desktop_review;
  if (!review || receipt.revision == null) return null;
  const { application_name: name, application_id: id, state, access, granted } = review;
  const app = receipt.failure?.code === 'CUA_APP_CONSENT_REQUIRED';
  const control = access === 'control';
  const accessibility = review.system_permission ? review.system_permission === 'accessibility'
    : receipt.failure?.code === 'CUA_ACCESSIBILITY_REQUIRED';
  const ready = state === 'allowed' && receipt.failure?.actions.includes('resume') && !receipt.successor_id;
  const button = (action: DesktopReviewAction, key: I18nKey, primary = false) =>
    <button type="button" disabled={busy} className={primary ? 'btn sm primary' : 'btn sm'}
      onClick={() => decide(action)}>{tr(key)}</button>;
  const message = () => {
    switch (state) {
      case 'system': return tr('review.system');
      case 'request': return tr(review.launch_if_needed ? 'review.launch' : control ? 'review.control' : 'review.view');
      case 'declined': return tr(granted === 'view' ? 'review.retained' : 'review.declined');
      case 'cleanup_required': return tr('review.cleanup');
      case 'revoked': return tr('review.revoked');
      case 'unavailable': return tr(app && !review.launch_if_needed ? 'review.unavailable' : 'resume.verifyTarget');
      case 'paused': return tr('review.paused');
      case 'waiting': return tr(app ? 'review.saved' : 'review.waiting');
      case 'allowed': return tr(!app ? 'review.ready' : granted === 'control' ? 'review.full' : 'review.read');
    }
  };
  return <section className="turn-desktop-review" aria-busy={busy}>
    <div><strong dir="auto">{name}</strong>{name !== id && <> · <code>{id}</code></>}
      {!app && <> · {tr(accessibility
        ? 'resume.accessibility' : 'resume.screen')}</>}</div>
    <span role="status">{busy ? tr('review.checking') : message()}</span>
    {failed && <span role="alert">{tr('review.changed')}</span>}
    {receipt.failure?.effect === 'applied' && !receipt.successor_id && <span>{tr('resume.progress')}</span>}
    <div className="turn-resume">
      {state === 'request' && <>
        {button('allow', control ? 'review.allowControl' : 'review.allowView', true)}
        {button('decline', granted === 'view' ? 'review.keep' : 'review.decline')}
      </>}
      {state === 'system' && button('request_system', 'review.open', true)}
      {state === 'waiting' && button('cancel_auto', 'review.cancel')}
      {ready && <button type="button" className="btn sm primary" disabled={busy}
        onClick={resume}>{tr('resume.continue')}</button>}
      {app && granted && state !== 'request' && state !== 'waiting' && <>
        {granted === 'control' && button('downgrade', 'review.downgrade')}
        {button('revoke', 'review.revoke')}
      </>}
      {(failed || state === 'cleanup_required' || state === 'unavailable' || state === 'paused' ||
        (state === 'allowed' && !ready && !receipt.successor_id)) &&
        <button type="button" className="btn sm" disabled={busy} onClick={recheck}>{tr('resume.recheck')}</button>}
    </div>
  </section>;
}
