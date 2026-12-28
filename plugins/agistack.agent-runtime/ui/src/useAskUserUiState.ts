import { useCallback, useEffect, useMemo, useRef, useState } from 'react';

import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { ApprovalCardFeedback } from './ApprovalCard';
import {
  askUserCopy,
  classifyAskUserResolveError,
  isResolveApprovalOutcome,
  type ResolveApprovalOutcome,
} from './askUserFeedback';

export type ResolveApprovalHandler = (
  callId: string,
  decision: string,
  text?: string,
) => void | ResolveApprovalOutcome | Promise<ResolveApprovalOutcome | void>;

export type AskUserTarget = string | Pick<PendingApprovalDto, 'call_id' | 'created_at_ms'>;

export interface AskUserReceiptNotice {
  readonly callId: string;
  readonly createdAtMs: number;
  readonly text: string;
}

export interface AskUserSessionProgress {
  readonly lastSeq?: number;
  readonly snapshotEventCount?: number;
  readonly lastTurnEndReason?: string | null;
  readonly pendingHitlCalls?: readonly string[];
}

interface StoredReceipt {
  readonly sessionId: string;
  readonly callId: string;
  readonly createdAtMs: number;
  readonly text: string;
  readonly atProgressCount: number;
  readonly atLastSeq: number;
  readonly hadSnapshotAtStart: boolean;
  readonly startedWhileAwaitingHuman: boolean;
}

interface ProgressSnapshot {
  readonly progressCount: number;
  readonly lastSeq: number;
  readonly hasSnapshot: boolean;
  readonly endReason: string | null;
  readonly pendingHitlCalls: readonly string[];
}

const MAX_SESSION_RECEIPTS = 8;

function isReceiptSuperseded(entry: StoredReceipt, current: ProgressSnapshot): boolean {
  if (current.lastSeq > entry.atLastSeq) return true;
  if (
    current.progressCount > entry.atProgressCount &&
    (entry.hadSnapshotAtStart || current.endReason !== 'awaiting_human')
  ) {
    return true;
  }
  if (
    entry.startedWhileAwaitingHuman &&
    current.endReason !== null &&
    current.endReason !== 'awaiting_human' &&
    !current.pendingHitlCalls.includes(entry.callId)
  ) {
    return true;
  }
  return false;
}

function isReusedCallIdSuperseded(
  entry: StoredReceipt,
  approvals: readonly PendingApprovalDto[],
): boolean {
  return approvals.some((ap) => ap.call_id === entry.callId && ap.created_at_ms > entry.createdAtMs);
}

export interface AskUserUiState {
  readonly visibleApprovals: PendingApprovalDto[];
  readonly receiptNotice: AskUserReceiptNotice | null;
  readonly receiptNotices: readonly AskUserReceiptNotice[];
  readonly dismissReceiptNotice: (
    target?: Pick<AskUserReceiptNotice, 'callId' | 'createdAtMs'>,
  ) => void;
  readonly isBusy: (target: AskUserTarget) => boolean;
  readonly draftFor: (target: AskUserTarget) => string;
  readonly feedbackFor: (target: AskUserTarget) => ApprovalCardFeedback | null;
  readonly setDraftFor: (target: AskUserTarget, value: string) => void;
  readonly setFeedbackFor: (target: AskUserTarget, next: ApprovalCardFeedback | null) => void;
  readonly canDismiss: (target: AskUserTarget) => boolean;
  readonly dismiss: (target: AskUserTarget) => void;
  readonly resolveApproval: (
    approval: PendingApprovalDto,
    decision: string,
    text?: string,
  ) => Promise<ResolveApprovalOutcome | void>;
}

/**
 * Pure UI presentation state for `ask_user` cards inside `ChatWorkbench`.
 *
 * Scopes unsubmitted drafts, honest inline receipt/error notices, and standalone
 * receipts strictly to the active mounted workbench, session, and approval instance
 * `(session_id, call_id, created_at_ms)` without modifying shared `tool_approval`,
 * `RecoveryStore`, submit-control paths, or backend behavior.
 */
export function useAskUserUiState(
  activeSessionId: string | null,
  approvals: readonly PendingApprovalDto[],
  resolvingIds: ReadonlySet<string>,
  eventCount: number,
  locale: string,
  onResolveApproval?: ResolveApprovalHandler,
  progress?: AskUserSessionProgress,
): AskUserUiState {
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [feedback, setFeedback] = useState<Record<string, ApprovalCardFeedback | null>>({});
  const [retained, setRetained] = useState<Record<string, PendingApprovalDto>>({});
  const [inflight, setInflight] = useState<Record<string, boolean>>({});
  const [receiptsBySession, setReceiptsBySession] = useState<
    Record<string, readonly StoredReceipt[]>
  >({});
  const inflightRef = useRef<Set<string>>(new Set());
  // Use forward-only progress (snapshot event_count + tail seq) when provided so
  // `prependOlderEvents` history pagination never falsely dismisses active receipts.
  const hasSnapshot = progress === undefined || progress.snapshotEventCount !== undefined;
  const progressCount =
    progress === undefined ? eventCount : (progress.snapshotEventCount ?? 0);
  const lastSeq = progress?.lastSeq ?? -1;
  const endReason = progress?.lastTurnEndReason ?? null;
  const pendingHitlCalls = progress?.pendingHitlCalls;
  const currentProgress = useMemo<ProgressSnapshot>(
    () => ({
      progressCount,
      lastSeq,
      hasSnapshot,
      endReason,
      pendingHitlCalls: pendingHitlCalls ?? [],
    }),
    [endReason, hasSnapshot, lastSeq, pendingHitlCalls, progressCount],
  );
  const progressRef = useRef(currentProgress);
  progressRef.current = currentProgress;
  const activeSessionIdRef = useRef(activeSessionId);
  activeSessionIdRef.current = activeSessionId;

  const keyFor = useCallback(
    (target: AskUserTarget): string => {
      const sid = activeSessionId ?? '';
      if (typeof target !== 'string') {
        return `${sid}:${target.call_id}:${target.created_at_ms}`;
      }
      const live = approvals.find((ap) => ap.call_id === target);
      if (live) return `${sid}:${live.call_id}:${live.created_at_ms}`;
      const prefix = `${sid}:${target}:`;
      for (const k of Object.keys(retained)) {
        if (k.startsWith(prefix)) return k;
      }
      return `${sid}:${target}`;
    },
    [activeSessionId, approvals, retained],
  );

  const liveAskKeys = useMemo(
    () =>
      new Set(
        approvals
          .filter((ap) => ap.kind === 'ask_user')
          .map((ap) => `${activeSessionId ?? ''}:${ap.call_id}:${ap.created_at_ms}`),
      ),
    [activeSessionId, approvals],
  );

  const liveApprovalCallIds = useMemo(
    () => new Set(approvals.map((ap) => ap.call_id)),
    [approvals],
  );

  // Drop retained fallback entries once any live approval with the same call_id arrives
  // (exact instance, same-kind reuse, or cross-kind reuse) and that retained key is not in flight.
  useEffect(() => {
    if (!activeSessionId || liveApprovalCallIds.size === 0) return;
    setRetained((prev) => {
      let changed = false;
      const next = { ...prev };
      const prefix = `${activeSessionId}:`;
      for (const [k, ap] of Object.entries(next)) {
        if (k.startsWith(prefix) && liveApprovalCallIds.has(ap.call_id) && !inflight[k]) {
          delete next[k];
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, [activeSessionId, inflight, liveApprovalCallIds]);

  // Clear standalone receipts once their owning session advances forward or a newer
  // instance reuses the same call_id.
  useEffect(() => {
    if (!activeSessionId) return;
    setReceiptsBySession((prev) => {
      const list = prev[activeSessionId];
      if (!list || list.length === 0) return prev;
      const remaining = list.filter(
        (entry) =>
          !isReceiptSuperseded(entry, currentProgress) &&
          !isReusedCallIdSuperseded(entry, approvals),
      );
      if (remaining.length === list.length) return prev;
      const next = { ...prev };
      if (remaining.length === 0) {
        delete next[activeSessionId];
      } else {
        next[activeSessionId] = remaining;
      }
      return next;
    });
  }, [activeSessionId, approvals, currentProgress]);

  const visibleApprovals = useMemo(() => {
    const base = approvals.filter((ap) => ap.kind === 'ask_user' || !resolvingIds.has(ap.call_id));
    if (!activeSessionId) return base;
    const present = new Set(base.map((ap) => ap.call_id));
    const prefix = `${activeSessionId}:`;
    const extras: PendingApprovalDto[] = [];
    for (const [k, ap] of Object.entries(retained)) {
      if (k.startsWith(prefix) && !present.has(ap.call_id)) {
        extras.push(ap);
      }
    }
    return extras.length > 0 ? [...base, ...extras] : base;
  }, [activeSessionId, approvals, resolvingIds, retained]);

  // Surface per-instance standalone receipt notices after consumed ask_user cards unmount.
  const receiptNotices = useMemo<readonly AskUserReceiptNotice[]>(() => {
    if (!activeSessionId) return [];
    const list = receiptsBySession[activeSessionId];
    if (!list || list.length === 0) return [];
    return list
      .filter(
        (entry) =>
          !isReceiptSuperseded(entry, currentProgress) &&
          !isReusedCallIdSuperseded(entry, approvals) &&
          !visibleApprovals.some((ap) => ap.call_id === entry.callId),
      )
      .map((entry) => ({
        callId: entry.callId,
        createdAtMs: entry.createdAtMs,
        text: entry.text,
      }));
  }, [activeSessionId, approvals, currentProgress, receiptsBySession, visibleApprovals]);

  const receiptNotice =
    receiptNotices.length > 0 ? receiptNotices[receiptNotices.length - 1] : null;

  const dismissReceiptNotice = useCallback(
    (target?: Pick<AskUserReceiptNotice, 'callId' | 'createdAtMs'>): void => {
      if (!activeSessionId) return;
      const hasTarget =
        target != null &&
        typeof target.callId === 'string' &&
        typeof target.createdAtMs === 'number';
      setReceiptsBySession((prev) => {
        const list = prev[activeSessionId];
        if (!list || list.length === 0) return prev;
        const next = { ...prev };
        if (!hasTarget) {
          delete next[activeSessionId];
          return next;
        }
        const remaining = list.filter(
          (entry) => !(entry.callId === target.callId && entry.createdAtMs === target.createdAtMs),
        );
        if (remaining.length === list.length) return prev;
        if (remaining.length === 0) {
          delete next[activeSessionId];
        } else {
          next[activeSessionId] = remaining;
        }
        return next;
      });
    },
    [activeSessionId],
  );

  const isBusy = useCallback(
    (target: AskUserTarget): boolean => Boolean(inflight[keyFor(target)]),
    [inflight, keyFor],
  );

  const draftFor = useCallback(
    (target: AskUserTarget): string => drafts[keyFor(target)] ?? '',
    [drafts, keyFor],
  );

  const feedbackFor = useCallback(
    (target: AskUserTarget): ApprovalCardFeedback | null => feedback[keyFor(target)] ?? null,
    [feedback, keyFor],
  );

  const setDraftFor = useCallback(
    (target: AskUserTarget, value: string): void => {
      const k = keyFor(target);
      setDrafts((prev) => (prev[k] === value ? prev : { ...prev, [k]: value }));
    },
    [keyFor],
  );

  const setFeedbackFor = useCallback(
    (target: AskUserTarget, next: ApprovalCardFeedback | null): void => {
      const k = keyFor(target);
      setFeedback((prev) => ({ ...prev, [k]: next }));
    },
    [keyFor],
  );

  const canDismiss = useCallback(
    (target: AskUserTarget): boolean => {
      const k = keyFor(target);
      return Boolean(retained[k]) && !liveAskKeys.has(k) && !inflight[k];
    },
    [inflight, keyFor, liveAskKeys, retained],
  );

  const dismiss = useCallback(
    (target: AskUserTarget): void => {
      const k = keyFor(target);
      setRetained((prev) => {
        if (!(k in prev)) return prev;
        const next = { ...prev };
        delete next[k];
        return next;
      });
      setFeedback((prev) => ({ ...prev, [k]: null }));
    },
    [keyFor],
  );

  const resolveApproval = useCallback(
    async (
      approval: PendingApprovalDto,
      decision: string,
      text?: string,
    ): Promise<ResolveApprovalOutcome | void> => {
      if (approval.kind !== 'ask_user') {
        return onResolveApproval?.(approval.call_id, decision, text);
      }
      const sid = activeSessionId ?? approval.session_id;
      const k = `${sid}:${approval.call_id}:${approval.created_at_ms}`;
      const copy = askUserCopy(locale);

      // Guard missing handler without wiping the user's draft (P2-2).
      if (!onResolveApproval) {
        const blocked: ResolveApprovalOutcome = {
          status: 'not_submitted',
          message: copy.notSubmittedBlocked,
        };
        setFeedback((prev) => ({ ...prev, [k]: { tone: 'error', text: copy.notSubmittedBlocked } }));
        return blocked;
      }

      // Guard concurrent submissions across unmount/remount or session switches (P1-3).
      if (inflightRef.current.has(k)) {
        return { status: 'not_submitted' };
      }

      // Snapshot the submitting session's forward progress BEFORE awaiting so WS->HTTP
      // completions and mid-flight session switches cannot leave a stuck or mis-scoped notice.
      const startProgress = progressRef.current;

      inflightRef.current.add(k);
      setInflight((prev) => ({ ...prev, [k]: true }));
      setRetained((prev) => ({ ...prev, [k]: approval }));
      setFeedback((prev) => ({ ...prev, [k]: null }));
      try {
        const outcome = await onResolveApproval(approval.call_id, decision, text);
        if (isResolveApprovalOutcome(outcome)) {
          if (outcome.status === 'submitted') {
            const receiptText = outcome.message ?? copy.received;
            const stored: StoredReceipt = {
              sessionId: sid,
              callId: approval.call_id,
              createdAtMs: approval.created_at_ms,
              text: receiptText,
              atProgressCount: startProgress.progressCount,
              atLastSeq: startProgress.lastSeq,
              hadSnapshotAtStart: startProgress.hasSnapshot,
              startedWhileAwaitingHuman: startProgress.endReason === 'awaiting_human',
            };
            const alreadySuperseded =
              activeSessionIdRef.current === sid &&
              isReceiptSuperseded(stored, progressRef.current);
            setDrafts((prev) => ({ ...prev, [k]: '' }));
            setFeedback((prev) => ({
              ...prev,
              [k]: { tone: 'status', text: receiptText },
            }));
            setReceiptsBySession((prev) => {
              const existing = prev[sid] ?? [];
              const withoutSame = existing.filter(
                (entry) =>
                  !(entry.callId === stored.callId && entry.createdAtMs === stored.createdAtMs),
              );
              if (alreadySuperseded) {
                if (withoutSame.length === existing.length) return prev;
                const next = { ...prev };
                if (withoutSame.length === 0) {
                  delete next[sid];
                } else {
                  next[sid] = withoutSame;
                }
                return next;
              }
              const updated = [...withoutSame, stored].slice(-MAX_SESSION_RECEIPTS);
              return { ...prev, [sid]: updated };
            });
            setRetained((prev) => {
              if (!(k in prev)) return prev;
              const next = { ...prev };
              delete next[k];
              return next;
            });
          } else {
            // Re-assert retention so an intermediate live refresh cannot drop the
            // card and hide the preserved draft / honest error notice (P1-2).
            setRetained((prev) => ({ ...prev, [k]: approval }));
            setFeedback((prev) => ({
              ...prev,
              [k]: {
                tone: 'error',
                text:
                  outcome.message ??
                  (outcome.status === 'unconfirmed' ? copy.unconfirmed : copy.notSubmittedBlocked),
              },
            }));
          }
          return outcome;
        }
        setDrafts((prev) => ({ ...prev, [k]: '' }));
        setRetained((prev) => {
          if (!(k in prev)) return prev;
          const next = { ...prev };
          delete next[k];
          return next;
        });
        return outcome;
      } catch (err) {
        const classified = classifyAskUserResolveError(err, locale);
        setRetained((prev) => ({ ...prev, [k]: approval }));
        setFeedback((prev) => ({
          ...prev,
          [k]: { tone: 'error', text: classified.message ?? copy.unconfirmed },
        }));
        return classified;
      } finally {
        inflightRef.current.delete(k);
        setInflight((prev) => {
          if (!(k in prev)) return prev;
          const next = { ...prev };
          delete next[k];
          return next;
        });
      }
    },
    [activeSessionId, locale, onResolveApproval],
  );

  return {
    visibleApprovals,
    receiptNotice,
    receiptNotices,
    dismissReceiptNotice,
    isBusy,
    draftFor,
    feedbackFor,
    setDraftFor,
    setFeedbackFor,
    canDismiss,
    dismiss,
    resolveApproval,
  };
}
