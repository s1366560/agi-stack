import { useEffect, useRef, useState } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { OpenskyLessonDto } from '@agistack/opensky-contracts/generated/OpenskyLessonDto';
import type { OpenskyStatusDto } from '@agistack/opensky-contracts/generated/OpenskyStatusDto';
import type { OpenskyWorkflowDto } from '@agistack/opensky-contracts/generated/OpenskyWorkflowDto';
import type { OpenskyI18nKey } from './locale';
import { cancelLearning, formatOpenskyError, reviewLearning, saveLearning, startLearning } from './openskyApi';

type Props = {
  sdk: PluginUiSdk;
  status: OpenskyStatusDto | null;
  canManage: boolean;
  disabled: boolean;
  onSaved: (workflow: OpenskyWorkflowDto) => void;
  tr: (key: OpenskyI18nKey, params?: Record<string, string | number>) => string;
};
type Action = 'start' | 'review' | 'save' | 'discard';

export function LearningControls({ sdk, status, canManage, disabled, onSaved, tr }: Props) {
  const [name, setName] = useState('');
  const [draft, setDraft] = useState<OpenskyLessonDto | null>(null);
  const [seconds, setSeconds] = useState<number | undefined>();
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState<Action | null>(null);
  const [notice, setNotice] = useState('');
  const [error, setError] = useState('');
  const [needsReview, setNeedsReview] = useState(false);
  const generation = useRef(0);
  const blocked = busy !== null || disabled;
  const guardedWrites = status?.guarded_workflow_writes === true;

  function showDraft(next: OpenskyLessonDto | null) {
    setDraft(next);
    setSeconds(next?.remaining_seconds);
    setNeedsReview(false);
    setConfirm(false);
  }

  async function perform(action: Action, changed = false) {
    if (action !== 'review' && !guardedWrites) return;
    const current = ++generation.current;
    setBusy(action);
    setError('');
    setNotice(changed ? tr('opensky.workflow.changed') : '');
    try {
      if (action === 'start' || action === 'review') {
        const next = action === 'start' ? await startLearning(sdk, name.trim()) : await reviewLearning(sdk);
        if (current !== generation.current) return;
        if (!next?.active) throw new Error(tr('opensky.workflow.expired'));
        showDraft(next);
      } else if (action === 'save' && draft?.revision && canManage) {
        const workflow = await saveLearning(sdk, { expected_revision: draft.revision });
        if (current !== generation.current) return;
        if (!workflow?.id) throw new Error(tr('opensky.workflow.saveUnknown'));
        onSaved(workflow);
        setName('');
        showDraft(null);
        setNotice(tr('opensky.workflow.saved', { name: workflow.name }));
      } else if (action === 'discard' && draft?.revision && confirm) {
        const result = await cancelLearning(sdk, draft.revision);
        if (current !== generation.current) return;
        if (result?.active !== false) throw new Error(tr('opensky.workflow.discardUnknown'));
        showDraft(null);
        setNotice(tr('opensky.workflow.discarded'));
      }
    } catch (err) {
      if (current !== generation.current) return;
      const code = (err as { status?: number })?.status;
      if (code === 404 && action === 'review') {
        showDraft(null);
        setNotice(tr('opensky.workflow.expired'));
      } else if (code === 409 && action !== 'review') {
        setConfirm(false);
        setNeedsReview(true);
        void perform('review', true);
      } else {
        setError(formatOpenskyError(err, tr));
      }
    } finally {
      if (current === generation.current) setBusy(null);
    }
  }

  const refresh = useRef(() => perform('review'));
  refresh.current = () => perform('review');
  const lessonName = status?.learning_workflow_name;
  const statusTime = status?.updated_at_ms;
  const stopEpoch = status?.last_stop?.epoch;
  useEffect(() => {
    if (statusTime === undefined) return;
    // A newly read status, including an emergency stop, supersedes pending draft replies.
    generation.current += 1;
    setBusy(null);
    showDraft(null);
    setError('');
    setNotice('');
    if (lessonName) {
      setNeedsReview(true);
      void refresh.current();
    }
    return () => { generation.current += 1; };
  }, [sdk, lessonName, statusTime, stopEpoch]);

  useEffect(() => {
    if (draft?.remaining_seconds == null) return;
    const deadline = Date.now() + draft.remaining_seconds * 1000;
    const timer = setInterval(() => {
      const left = Math.max(0, Math.ceil((deadline - Date.now()) / 1000));
      setSeconds(left);
      if (left === 0) {
        clearInterval(timer);
        showDraft(null);
        setError('');
        setNotice(tr('opensky.workflow.expired'));
      }
    }, 1000);
    return () => clearInterval(timer);
  }, [draft, tr]);

  // Keep the step count up to date while recording, without replacing an open confirmation.
  useEffect(() => {
    if (!draft || blocked || confirm || error) return;
    const timer = setTimeout(() => { void refresh.current(); }, 5000);
    return () => clearTimeout(timer);
  }, [draft, blocked, confirm, error]);

  if ((!canManage || !guardedWrites) && !draft && !needsReview && !notice) return null;
  return (
    <div className="opensky-learning-box" aria-busy={busy !== null}>
      <h4>{tr('opensky.workbench.learningTitle')}</h4>
      {notice && <span role="status">{notice}</span>}
      {error && <span role="alert" className="opensky-error">{error}</span>}
      {!draft && !needsReview && canManage && guardedWrites && (
        <div className="opensky-inline-controls">
          <input
            type="text" className="text-input" data-testid="opensky-learning-name"
            placeholder={tr('opensky.workflow.nameHint')} aria-label={tr('opensky.workbench.workflowName')}
            disabled={blocked} value={name} onChange={(e) => setName(e.target.value)}
          />
          <button
            type="button" className="btn sm" data-testid="opensky-learning-start-btn"
            disabled={blocked || !status || !name.trim()} onClick={() => void perform('start')}
          >
            {tr('opensky.workbench.startLearning')}
          </button>
        </div>
      )}
      {draft && (
        <>
          <div className="opensky-inline-controls">
            <strong>{draft.name}</strong>
            <span>{tr('opensky.workflow.steps', { count: draft.steps.length, max: draft.max_steps })}</span>
            {seconds !== undefined && (
              <span role="timer">{tr('opensky.workflow.remaining', {
                time: `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`,
              })}</span>
            )}
          </div>
          {draft.failed && <span role="alert">{tr('opensky.workflow.invalid')}</span>}
          {draft.steps.length > 0 && <div className="opensky-lesson-draft mono">{draft.steps.join('\n')}</div>}
        </>
      )}
      {(draft || needsReview) && !confirm && (
        <div className="opensky-inline-controls">
          <button type="button" className="btn sm" disabled={blocked} onClick={() => void perform('review')}>
            {tr('opensky.workbench.reviewLearning')}
          </button>
          {draft?.revision && guardedWrites && canManage && (
            <button
              type="button" className="btn primary sm" data-testid="opensky-learning-save-btn"
              disabled={blocked || needsReview || draft.failed || draft.steps.length === 0}
              onClick={() => void perform('save')}
            >
              {tr('opensky.workbench.saveLearning')}
            </button>
          )}
          {draft?.revision && guardedWrites && (
            <button
              type="button" className="btn ghost sm" data-testid="opensky-learning-discard-btn"
              disabled={blocked || needsReview} onClick={() => setConfirm(true)}
            >
              {tr('opensky.workflow.discard')}
            </button>
          )}
        </div>
      )}
      {draft?.revision && guardedWrites && confirm && (
        <div className="opensky-inline-controls" onKeyDown={(event) => {
          if (event.key === 'Escape' && !busy) setConfirm(false);
        }}>
          <span role="status">{tr('opensky.workflow.confirmDiscard', { name: draft.name ?? '', count: draft.steps.length })}</span>
          <button type="button" className="btn sm" data-testid="opensky-learning-keep-btn"
            disabled={blocked} onClick={() => setConfirm(false)}>
            {tr('opensky.workbench.cancelLearning')}
          </button>
          <button type="button" className="btn danger sm" data-testid="opensky-learning-confirm-discard"
            disabled={blocked} onClick={() => void perform('discard')}>
            {tr('opensky.workflow.discard')}
          </button>
        </div>
      )}
    </div>
  );
}
