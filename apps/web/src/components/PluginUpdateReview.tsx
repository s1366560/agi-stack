import { declaresNotifications, NotificationGrant } from './NotificationGrant';
import { useState } from 'react';
import { ShieldCheck } from 'lucide-react';

import type { PluginUpdateCandidateDto } from '@/generated/PluginUpdateCandidateDto';
import type { PluginUpdatePreviewErrorDto } from '@/generated/PluginUpdatePreviewErrorDto';
import type { PluginUpdateReviewDto } from '@/generated/PluginUpdateReviewDto';
import { useI18n } from '@/i18n/localeRuntime';
import { displayText } from '@/host/notifications/displayText';
import { marketIssueText } from './marketIssues';

export type BatchUpdate =
  | { phase: 'previewing' | 'applying' }
  | { phase: 'review'; rows: PluginUpdateReviewDto[]; errors: PluginUpdatePreviewErrorDto[] };

export function needsApproval(review: PluginUpdateReviewDto): boolean {
  return review.missing_permissions.length > 0 || review.previous_signer_key_id !== review.signer_key_id;
}

export function validReview(review: PluginUpdateReviewDto): boolean {
  return /^[a-f0-9]{64}$/.test(review.expected_sha256) && /^[a-f0-9]{64}$/.test(review.review_token)
    && Boolean(review.signer_key_id?.trim() && review.previous_signer_key_id?.trim())
    && Array.isArray(review.missing_permissions)
    && review.missing_permissions.every(p => typeof p === 'string' && p.trim().length > 0);
}

// Never apply a partial preview or silently add a newly discovered release.
export function matchesSelection(updates: PluginUpdateCandidateDto[], reviews: PluginUpdateReviewDto[]) {
  return matchesBatchSelection(updates, reviews, []);
}

// Validate every review and error returned by preview-batch against the exact
// requested update selection so stale or unexpected candidates are never applied.
export function matchesBatchSelection(
  updates: PluginUpdateCandidateDto[],
  reviews: PluginUpdateReviewDto[],
  errors: readonly PluginUpdatePreviewErrorDto[] = [],
) {
  const selected = new Map(updates.map(row => [row.plugin_id, row]));
  if (updates.length === 0 || reviews.length + errors.length !== updates.length) return false;
  const reviewsOk = reviews.every(review => {
    const item = selected.get(review.plugin_id);
    selected.delete(review.plugin_id);
    return Boolean(item) && item!.current_version === review.current_version
      && item!.latest_version === review.target_version && validReview(review);
  });
  if (!reviewsOk) return false;
  return errors.every(err => {
    const item = selected.get(err.plugin_id);
    selected.delete(err.plugin_id);
    return Boolean(item) && typeof err.error === 'string' && err.error.trim().length > 0;
  });
}

export function PluginUpdateChanges({ review }: { review: PluginUpdateReviewDto }) {
  const { t } = useI18n();
  return (
    <div style={{ display: 'grid', gap: 6, fontSize: 12, overflowWrap: 'anywhere' }}>
      {review.previous_signer_key_id !== review.signer_key_id && (
        <div>
          <div>{t('plugin.update.signer')}</div>
          <code>{review.previous_signer_key_id}</code> → <code>{review.signer_key_id}</code>
        </div>
      )}
      {review.missing_permissions.length > 0 && (
        <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
          <span>{t('plugin.update.permissions')}</span>
          {review.missing_permissions.map(permission => (
            <code className="pill warn mono" style={{ whiteSpace: 'normal' }} key={permission}>{permission}</code>
          ))}
        </div>
      )}
    </div>
  );
}

export function PluginBatchUpdateReview({
  reviews, errors = [], canManageGrants, writesPaused = false, onConfirm, onCancel,
}: {
  reviews: PluginUpdateReviewDto[];
  errors?: readonly PluginUpdatePreviewErrorDto[];
  canManageGrants: boolean;
  writesPaused?: boolean;
  onConfirm: (reviews: PluginUpdateReviewDto[]) => void;
  onCancel: () => void;
}) {
  const { t } = useI18n();
  const [choices, setChoices] = useState<Record<string, boolean>>({});
  const [excluded, setExcluded] = useState<ReadonlySet<string>>(() => new Set());
  const selectedReviews = reviews.filter(row => !excluded.has(row.plugin_id));
  const changes = selectedReviews.filter(row => needsApproval(row) || declaresNotifications(row));
  const blocked = selectedReviews.length === 0 || (!canManageGrants && selectedReviews.some(needsApproval));
  const confirmDisabled = blocked || writesPaused;
  const toggleIncluded = (pluginId: string, included: boolean) => {
    setExcluded(prev => {
      const next = new Set(prev);
      if (included) next.delete(pluginId);
      else next.add(pluginId);
      return next;
    });
  };
  const confirm = () => {
    if (confirmDisabled) return;
    onConfirm(selectedReviews.map(row =>
      canManageGrants && declaresNotifications(row) && Object.hasOwn(choices, row.review_token)
        ? { ...row, allow_notifications: choices[row.review_token] } : row));
  };
  const formatErr = (raw: string) => marketIssueText(t, raw) || displayText(raw) || t('plugin.update.reviewFailed');
  return (
    <section className="card" data-testid="plugin-batch-update-review" style={{ display: 'grid', gap: 10 }}>
      <strong>{t('plugin.update.review')}</strong>
      <div>{t('plugin.update.summary', { count: changes.length, total: selectedReviews.length })}</div>
      {errors.length > 0 && (
        <div role="alert" data-testid="plugin-batch-preview-errors" style={{ display: 'grid', gap: 4, fontSize: 12 }}>
          <strong>{t('plugin.update.partialErrors', { count: errors.length })}</strong>
          {errors.map(err => (
            <div key={err.plugin_id} style={{ overflowWrap: 'anywhere' }}>
              <code className="mono">{err.plugin_id}</code>: {formatErr(err.error)}
            </div>
          ))}
        </div>
      )}
      <div style={{ maxHeight: '38vh', overflowY: 'auto' }}>
        {reviews.map(review => {
          const included = !excluded.has(review.plugin_id);
          return (
            <div key={review.plugin_id} style={{
              display: 'grid', gap: 6, padding: '10px 0', borderTop: '1px solid var(--border-subtle)',
              opacity: included ? 1 : 0.55,
            }}>
              <label style={{ display: 'flex', alignItems: 'center', gap: 8, cursor: 'pointer', overflowWrap: 'anywhere' }}>
                <input
                  type="checkbox"
                  checked={included}
                  disabled={writesPaused}
                  data-testid={`plugin-batch-select-${review.plugin_id}`}
                  aria-label={t('plugin.update.includePlugin', { plugin: review.plugin_id })}
                  onChange={e => toggleIncluded(review.plugin_id, e.target.checked)}
                />
                <strong>{review.plugin_id}</strong>{' '}
                <span className="mono">v{review.current_version} → v{review.target_version}</span>
              </label>
              {included && (
                <>
                  <PluginUpdateChanges review={review} />
                  {declaresNotifications(review) && <NotificationGrant disabled={!canManageGrants || writesPaused}
                    checked={choices[review.review_token] ?? review.notification_granted ?? false}
                    onChange={value => setChoices(previous => ({ ...previous, [review.review_token]: value }))} />}
                </>
              )}
            </div>
          );
        })}
      </div>
      {!canManageGrants && selectedReviews.some(needsApproval) && (
        <div role="alert">{t('plugin.update.noGrantAccess')}</div>
      )}
      <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
        <button type="button" className="btn primary" data-testid="plugin-batch-update-confirm"
          disabled={confirmDisabled} onClick={confirm}>
          <ShieldCheck size={14} /> {t('plugin.update.confirm', { count: selectedReviews.length })}
        </button>
        <button type="button" className="btn ghost" data-testid="plugin-batch-update-cancel" onClick={onCancel}>
          {t('common.cancel')}
        </button>
      </div>
    </section>
  );
}
