import { useLayoutEffect, useRef, useState } from 'react';
import { ShieldCheck } from 'lucide-react';

import type { PluginReleaseDto } from '@/generated/PluginReleaseDto';
import type { PluginUpdateReviewDto } from '@/generated/PluginUpdateReviewDto';
import { useI18n } from '@/i18n/localeRuntime';
import { hostApiClient } from '@/services/hostApiClient';
import { HttpError, onHostAuthTokenChange } from '@/services/httpBase';
import { needsApproval, PluginUpdateChanges, validReview } from './PluginUpdateReview';

export type RollbackAction = (id: string, revision: string, review?: PluginUpdateReviewDto) => Promise<void>;

type Preview = 'checking' | 'stale' | 'failed' | PluginUpdateReviewDto | null;

export function PluginRollback({
  pluginId, labelId, version, release, canManageGrants, patchRevision, disabled, onRollback,
}: {
  pluginId: string;
  labelId?: string;
  version: string;
  release: PluginReleaseDto;
  canManageGrants: boolean;
  patchRevision?: number;
  disabled: boolean;
  onRollback: RollbackAction;
}) {
  const { t } = useI18n();
  const { revision, artifact, previous_artifact: previous } = release;
  const [preview, setPreview] = useState<Preview>(null);
  const request = useRef<AbortController | null>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const dismiss = useRef<HTMLButtonElement>(null);
  const returnFocus = useRef(false);

  function cancel() {
    request.current?.abort();
    request.current = null;
    setPreview(null);
  }
  function dismissReview() {
    returnFocus.current = true;
    cancel();
  }

  useLayoutEffect(() => {
    if (returnFocus.current) {
      returnFocus.current = false;
      trigger.current?.focus({preventScroll:true});
    } else if (preview && typeof preview === 'object' &&
        (document.activeElement === document.body || document.activeElement === trigger.current)) {
      dismiss.current?.focus({preventScroll:true});
    }
  }, [preview]);

  // Both the displayed release and the person granting access must stay
  // unchanged. Leaving the tab (or collapsing this plugin) unmounts this row.
  useLayoutEffect(() => {
    setPreview(null);
    const unsubscribe = onHostAuthTokenChange(cancel);
    return () => {
      unsubscribe();
      request.current?.abort();
      request.current = null;
    };
  }, [pluginId, version, revision, artifact, previous, patchRevision, canManageGrants, disabled]);

  if (!previous) return null;

  async function check() {
    if (disabled || request.current) return;
    const controller = new AbortController();
    request.current = controller;
    setPreview('checking');
    try {
      const row = await hostApiClient.previewPluginRollback(pluginId, revision, controller.signal);
      if (controller.signal.aborted) return;
      if (row && row.plugin_id === pluginId && row.current_version === version
          && row.target_version?.trim() && validReview(row)) {
        setPreview(row);
      } else {
        request.current = null;
        setPreview('stale');
      }
    } catch (err) {
      if (controller.signal.aborted) return;
      request.current = null;
      setPreview(err instanceof HttpError && [400, 409].includes(err.status) ? 'stale' : 'failed');
    }
  }

  const review = typeof preview === 'object' && preview;
  const changesGrants = review && needsApproval(review);
  const blocked = changesGrants && !canManageGrants;
  return (
    <>
      <button type="button" className="btn sm" title={previous} ref={trigger}
        id={labelId && labelId + ':rollback'}
        aria-labelledby={labelId && labelId + ':rollback ' + labelId}
        disabled={disabled || preview === 'checking' || !!review} onClick={() => void check()}>
        {release.previous_version
          ? t('plugin.rollback.toVersion', { version: release.previous_version })
          : t('plugin.rollback')}
      </button>
      {preview === 'checking' && <small role="status">{t('plugin.rollback.checking')}</small>}
      {(preview === 'stale' || preview === 'failed') && (
        <div role="alert">{t(preview === 'stale' ? 'plugin.rollback.stale' : 'plugin.rollback.failed')}</div>
      )}
      {review && (
        <section className="card" data-testid="plugin-rollback-review"
          onKeyDown={event => {
            if (event.key !== 'Escape' || event.defaultPrevented || event.nativeEvent.isComposing ||
                event.keyCode === 229) return;
            event.preventDefault();
            event.stopPropagation();
            dismissReview();
          }}
          style={{ display: 'grid', flexBasis: '100%', minWidth: 0, gap: 8, overflowWrap: 'anywhere' }}>
          <strong>{t('plugin.rollback.review')}</strong>
          <div>{pluginId} <span className="mono">v{version} → v{review.target_version}</span></div>
          <div>{t('plugin.rollback.builds')} <code>{artifact.slice(0,12)} → {previous.slice(0,12)}</code></div>
          <p>{t('plugin.rollback.impact')}</p>
          <details>
            <summary>{t('plugin.rollback.details')}</summary>
            <div>{t('plugin.rollback.revision', { revision })}</div>
            <div>{t('plugin.activeRelease')} <code>{artifact}</code></div>
            <div>{t('plugin.rollback.artifact')} <code>{previous}</code></div>
            <div>{t('plugin.rollback.package')} <code>{review.expected_sha256}</code></div>
          </details>
          {changesGrants && <PluginUpdateChanges review={review} />}
          {blocked && <div role="alert">{t('plugin.update.noGrantAccess')}</div>}
          <div className="plugin-summary">
            <button ref={dismiss} type="button" className="btn ghost sm" onClick={dismissReview}>{t('common.cancel')}</button>
            <button type="button" className="btn primary sm" data-testid="plugin-rollback-confirm"
              disabled={disabled || !!blocked} onClick={() => {
                if (disabled || blocked || !request.current) return;
                cancel();
                void onRollback(pluginId, revision, review);
              }}>
              {changesGrants && <ShieldCheck size={14} />} {t(changesGrants ? 'plugin.rollback.confirm' : 'plugin.rollback.proceed')}
            </button>
          </div>
        </section>
      )}
    </>
  );
}
