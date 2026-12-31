import { useEffect, useId, useRef, useState, type FormEvent } from 'react';
import type { ConfirmChallengeDto } from '@agistack/admin-contracts/generated/ConfirmChallengeDto';
import type { ConfirmSubmissionDto } from '@agistack/admin-contracts/generated/ConfirmSubmissionDto';
import { Badge, Button, StatusBanner } from '@agistack/ui-primitives';

import { adminApi } from '@/api/adminApi';
import { useAdminI18n } from '@/i18n';
import { errorMessage, generateIdempotencyKey } from '@/utils/format';

export interface ConfirmActionSpec {
  title: string;
  action: string;
  targetRef: string;
  payload: Record<string, unknown>;
  confirmButtonLabel?: string;
}

export interface ConfirmActionModalProps {
  spec: ConfirmActionSpec | null;
  onClose: () => void;
  onExecute: (submission: ConfirmSubmissionDto) => Promise<void>;
}

export function ConfirmActionModal({ spec, onClose, onExecute }: ConfirmActionModalProps) {
  const { t } = useAdminI18n();
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const titleId = useId();
  const phraseInputId = useId();
  const [challenge, setChallenge] = useState<ConfirmChallengeDto | null>(null);
  const [loading, setLoading] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [phrase, setPhrase] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [remainingSecs, setRemainingSecs] = useState<number>(0);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (!spec) {
      if (dialog?.open) dialog.close();
      setChallenge(null);
      setPhrase('');
      setError(null);
      return;
    }

    if (dialog && !dialog.open) {
      if (typeof dialog.showModal === 'function') {
        try {
          dialog.showModal();
        } catch {
          dialog.setAttribute('open', '');
        }
      } else {
        dialog.setAttribute('open', '');
      }
    }

    let cancelled = false;
    setLoading(true);
    setError(null);
    setPhrase('');
    setChallenge(null);

    adminApi
      .issueConfirmChallenge({
        action: spec.action,
        target_ref: spec.targetRef,
        payload: spec.payload,
      })
      .then((issued) => {
        if (cancelled) return;
        setChallenge(issued);
        setRemainingSecs(Math.max(0, Math.ceil((issued.expires_at_ms - Date.now()) / 1000)));
      })
      .catch((err) => {
        if (cancelled) return;
        setError(errorMessage(err));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });

    return () => {
      cancelled = true;
    };
  }, [spec]);

  useEffect(() => {
    if (!challenge) return;
    const tick = () => {
      setRemainingSecs(Math.max(0, Math.ceil((challenge.expires_at_ms - Date.now()) / 1000)));
    };
    tick();
    const timer = window.setInterval(tick, 1000);
    return () => window.clearInterval(timer);
  }, [challenge]);

  const expired = challenge !== null && remainingSecs <= 0;
  const phraseMatches = challenge !== null && phrase.trim() === challenge.required_phrase;

  const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!challenge || !spec) return;
    if (expired) {
      setError(t('common:confirm.expiredError'));
      return;
    }
    if (!phraseMatches) {
      setError(t('common:confirm.mismatchError', { phrase: challenge.required_phrase }));
      return;
    }
    setSubmitting(true);
    setError(null);
    try {
      const submission: ConfirmSubmissionDto = {
        confirm_token: challenge.confirm_token,
        confirm_phrase: phrase.trim(),
        idempotency_key: generateIdempotencyKey(spec.action.replace(/[^a-z0-9]+/gi, '-')),
      };
      await onExecute(submission);
      onClose();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  if (!spec) {
    return <dialog ref={dialogRef} className="admin-dialog" aria-labelledby={titleId} />;
  }

  return (
    <dialog
      ref={dialogRef}
      className="admin-dialog"
      aria-labelledby={titleId}
      onCancel={(event) => {
        event.preventDefault();
        if (!submitting) onClose();
      }}
    >
      <div className="admin-dialog-body">
        <h1 id={titleId} className="admin-dialog-title">
          {spec.title}
        </h1>

        {loading ? (
          <StatusBanner tone="info" title={t('common:confirm.loadingTitle')}>
            {t('common:confirm.loadingBody')}
          </StatusBanner>
        ) : null}

        {error ? (
          <StatusBanner tone="danger" title={t('common:confirm.blockedTitle')} role="alert">
            {error}
          </StatusBanner>
        ) : null}

        {challenge ? (
          <form onSubmit={handleSubmit} className="admin-section-stack">
            <div className="admin-dialog-meta">
              <div>
                <strong>{t('common:confirm.impactSummary')}</strong> {challenge.impact_summary}
              </div>
              <div>
                <strong>{t('common:confirm.target')}</strong>{' '}
                <span className="admin-mono">{challenge.target_ref}</span>
              </div>
              <div className="admin-badge-group">
                <strong>{t('common:confirm.affectedTenants')}</strong>
                {challenge.affected_tenants.length > 0 ? (
                  challenge.affected_tenants.map((tid) => (
                    <Badge key={tid} tone="warn">
                      {tid}
                    </Badge>
                  ))
                ) : (
                  <Badge tone="neutral">{t('common:confirm.noAffectedTenants')}</Badge>
                )}
              </div>
              <div>
                <strong>{t('common:confirm.rollbackGuidance')}</strong> {challenge.rollback_guidance}
              </div>
              <div className="admin-badge-group">
                <strong>{t('common:confirm.challengeWindow')}</strong>
                <Badge tone={expired ? 'err' : remainingSecs <= 30 ? 'warn' : 'ok'}>
                  {expired
                    ? t('common:confirm.expired')
                    : t('common:confirm.expiresIn', { seconds: remainingSecs })}
                </Badge>
              </div>
            </div>

            <div className="form-row">
              <label htmlFor={phraseInputId} className="form-label">
                {t('common:confirm.phraseLabel')}
              </label>
              <div>
                <code className="admin-dialog-phrase">{challenge.required_phrase}</code>
              </div>
              <input
                id={phraseInputId}
                name="confirm_phrase"
                type="text"
                className="text-input admin-mono"
                value={phrase}
                onChange={(e) => {
                  setPhrase(e.target.value);
                  if (error) setError(null);
                }}
                autoCorrect="off"
                autoCapitalize="none"
                spellCheck={false}
                required
                disabled={submitting || expired}
                placeholder={challenge.required_phrase}
              />
            </div>

            <div className="admin-dialog-actions">
              <Button
                type="button"
                variant="default"
                autoFocus
                disabled={submitting}
                onClick={onClose}
              >
                {t('common:actions.cancel')}
              </Button>
              <Button
                type="submit"
                variant="danger"
                disabled={submitting || expired || !phraseMatches}
              >
                {submitting
                  ? t('common:confirm.executing')
                  : (spec.confirmButtonLabel ?? t('common:confirm.defaultSubmit'))}
              </Button>
            </div>
          </form>
        ) : (
          <div className="admin-dialog-actions">
            <Button type="button" variant="default" autoFocus onClick={onClose}>
              {t('common:actions.close')}
            </Button>
          </div>
        )}
      </div>
    </dialog>
  );
}
