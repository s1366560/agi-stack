import { useState } from 'react';
import { AlertCircle, AlertTriangle, RotateCcw, Settings2 } from 'lucide-react';

import { ConfirmDialog } from '@agistack/ui-primitives';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { attemptReason } from './attemptFailure';
import { ToolCopyButton } from './ToolBlockBodies';
import { translateLocal, type I18nKey } from '../locale';

import type { TimelineBodyItem } from './timelineAssembler';
import type { TimelineTurnViewProps } from './TimelineTurnView';

interface Props extends Pick<TimelineTurnViewProps,
  'onOpenModelsSettings' | 'onRetry' | 'progress'> {
  item: Extract<TimelineBodyItem, { kind: 'turn_error' | 'turn_max_tokens' }>;
  prompt: string;
  images: string[];
  hasToolCalls: boolean;
  latest: boolean;
  duration: string | null;
  lastReply: string;
}

function networkReason(code: string): I18nKey {
  switch (code) {
    case 'synthetic': return 'timeline.network.synthetic';
    case 'mixed': return 'timeline.network.mixed';
    case 'dns_error': return 'timeline.network.dns';
    case 'revoked': return 'timeline.network.revoked';
    default: return 'timeline.network.denied';
  }
}

export function TurnErrorNotice({
  item, prompt, images, hasToolCalls, latest, onOpenModelsSettings, onRetry,
  duration, lastReply, progress,
}: Props): React.JSX.Element {
  const { t, locale } = useI18n();
  const tr = (key: I18nKey) => translateLocal(key, locale, t);
  const failed = item.kind === 'turn_error' ? item : undefined;
  const model = failed?.failure;
  const network = failed?.networkError;
  const policyUnavailable = model?.domain === 'model' && model.code === 'MODEL_POLICY_UNAVAILABLE';
  const diagnostic = network?.diagnostic_id ?? model?.diagnostic_id;
  const partial = item.kind === 'turn_max_tokens' && item.reason === 'max_tokens'
    ? lastReply : failed?.partial;
  const showSettings = network || policyUnavailable || (model?.domain === 'model' &&
    (model.actions.includes('open_settings') || model.code === 'AUTH_ERROR' || model.code === 'INSUFFICIENT_QUOTA'));
  const [continuation, setContinuation] = useState<string>();
  const [pendingRetryConfirm, setPendingRetryConfirm] = useState<'tools' | 'charges' | null>(null);
  const truncated = item.reason === 'max_tokens' ||
    model?.code === 'OUTPUT_LIMIT' || model?.code === 'INCOMPLETE_TOOL_CALL';
  const canContinue = latest && onRetry && (truncated || (!hasToolCalls && partial && model &&
    ['STREAM_INTERRUPTED', 'STREAM_IDLE_TIMEOUT'].includes(model.code)));
  const canRetry = failed && !truncated && !policyUnavailable && onRetry && (prompt || images.length > 0);
  const tone = failed ? 'error' : 'warning';
  const Icon = failed ? AlertCircle : AlertTriangle;

  const failureTitle = network ? tr('timeline.network.title')
    : model ? attemptReason(model, tr)
    : failed?.reason === 'refusal' ? tr('timeline.refusalTitle')
    : failed ? tr('timeline.errorTitle')
    : item.reason === 'max_steps' ? tr('timeline.maxStepsTitle')
    : tr('timeline.maxTokensTitle');

  function executeRetry() {
    if (images.length) onRetry?.(prompt, images);
    else onRetry?.(prompt);
  }

  function prepareContinuation() {
    if (hasToolCalls || !partial || (failed && truncated)) {
      setContinuation(tr('timeline.continueWorkPrompt'));
      return;
    }
    const excerpt = JSON.stringify(Array.from(partial ?? '').slice(-600).join(''));
    setContinuation(tr('timeline.continuePromptPrefix') + excerpt);
  }

  function retry() {
    if (hasToolCalls) {
      setPendingRetryConfirm('tools');
      return;
    }
    if (model && !network) {
      setPendingRetryConfirm('charges');
      return;
    }
    executeRetry();
  }

  const id = failed ? 'turn-error-' + failed.seq : 'turn-max-tokens-' + item.seq;
  return <>
    {partial && partial !== lastReply && (
      <article className="assistant-prose turn-result-partial">{partial}</article>
    )}
    <div className="turn-result" data-tone={tone} data-testid={id}>
      <div className="turn-result-heading" role="status">
        <Icon size={15} aria-hidden="true" />
        <span>{failureTitle}{failed?.failedModel && <> · <code>{failed.failedModel}</code></>}</span>
        {duration && <span className="turn-result-duration mono">{duration}</span>}
      </div>
      {progress}
      {showSettings && onOpenModelsSettings && (
        <button
          type="button" className="btn ghost sm"
          data-testid={network ? 'open-network-settings' : undefined}
          onClick={() => network ? onOpenModelsSettings(network) : onOpenModelsSettings()}
        >
          <Settings2 size={13} />
          {network ? tr('timeline.network.check') : tr('timeline.network.models')}
        </button>
      )}
      {canContinue && continuation === undefined && (
        <button type="button" className="btn sm" onClick={prepareContinuation}>
          {tr('timeline.continueAnswer')}</button>
      )}
      {canRetry && (
        <button type="button" className="btn ghost sm" onClick={retry}>
          <RotateCcw size={12} />
          {network ? tr('timeline.network.retry') : tr('timeline.retryTurn')}
        </button>
      )}
      {network && <div className="turn-result-detail" data-testid={'turn-network-error-' + failed?.seq}>
        {tr(networkReason(network.code))}
      </div>}
      {diagnostic && (
        <details className="turn-result-detail">
          <summary>{tr('timeline.network.details')}</summary>
          {failed?.httpStatus && <span>HTTP {failed.httpStatus} · </span>}
          {failed?.requestBytes !== undefined && <span>{failed.requestBytes} B · </span>}
          {model && !network && failed?.requestSent !== true && <span>
            {tr(failed?.requestSent === false ? 'timeline.failure.unsent' : 'timeline.failure.unconfirmed')} · </span>}
          {tr('timeline.network.diagnostic')} <code>{diagnostic}</code> <ToolCopyButton text={diagnostic} />
        </details>
      )}
      {canContinue && continuation !== undefined && (
        <div className="turn-result-detail">
          <label>{tr('timeline.continueReviewNote')}
            <textarea className="text-input" rows={4} value={continuation}
              onChange={e => setContinuation(e.target.value)} />
          </label>
          <div className="turn-error-actions">
            <button type="button" className="btn sm" onClick={() => setContinuation(undefined)}>
              {tr('timeline.continueKeepCurrent')}</button>
            <button type="button" className="btn primary sm" disabled={!continuation.trim()}
              onClick={() => { onRetry?.(continuation.trim()); setContinuation(undefined); }}>
              {tr('timeline.continueSendNew')}</button>
          </div>
        </div>
      )}
      <ConfirmDialog
        open={pendingRetryConfirm !== null}
        title={tr('timeline.confirmRetryTitle')}
        description={
          pendingRetryConfirm === 'tools'
            ? tr('timeline.confirmRetry')
            : tr('timeline.confirmRetryCharges')
        }
        confirmLabel={tr('common.confirm')}
        cancelLabel={tr('common.cancel')}
        onCancel={() => setPendingRetryConfirm(null)}
        onConfirm={() => {
          setPendingRetryConfirm(null);
          executeRetry();
        }}
      />
    </div>
  </>;
}
