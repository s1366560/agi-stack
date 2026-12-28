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
  readonly isZeroBased?: boolean;
}

interface StoredReceipt {
  readonly sessionId: string;
  readonly callId: string;
  readonly createdAtMs: number;
  readonly text: string;
  readonly atProgressCount: number;
  readonly atLastSeq: number;
  readonly atMinNextSeq: number;
  readonly watermarkAnchored: boolean;
  readonly isZeroBased: boolean;
  readonly startedWhileAwaitingHuman: boolean;
}

interface ProgressSnapshot {
  readonly progressCount: number;
  readonly lastSeq: number;
  readonly hasSnapshot: boolean;
  readonly isZeroBased: boolean;
  readonly endReason: string | null;
  readonly pendingHitlCalls: readonly string[];
}

const MAX_SESSION_RECEIPTS = 8;

function snapshotWatermarkMinNextSeq(eventCount: number, isZeroBased: boolean): number {
  return isZeroBased ? eventCount : eventCount + 1;
}

function eventWatermarkMinProgressCount(lastSeq: number): number {
  return lastSeq >= 0 ? lastSeq + 1 : 0;
}

function anchorReceiptWatermark(entry: StoredReceipt, current: ProgressSnapshot): StoredReceipt {
  if (
    entry.watermarkAnchored ||
    !current.hasSnapshot ||
    current.progressCount <= 0 ||
    current.endReason !== 'awaiting_human'
  ) {
    return entry;
  }
  return {
    ...entry,
    atProgressCount: current.progressCount,
    watermarkAnchored: true,
    isZeroBased: entry.isZeroBased || current.isZeroBased,
    startedWhileAwaitingHuman: true,
  };
}

function isReceiptSuperseded(entry: StoredReceipt, current: ProgressSnapshot): boolean {
  const effectiveZeroBased = entry.isZeroBased || current.isZeroBased;
  const effectiveMinNextSeq =
    entry.watermarkAnchored && entry.atProgressCount > 0
      ? Math.max(
          entry.atMinNextSeq,
          snapshotWatermarkMinNextSeq(entry.atProgressCount, effectiveZeroBased),
        )
      : entry.atMinNextSeq;
  if (current.lastSeq >= effectiveMinNextSeq) return true;

  const effectiveMinProgressCount = Math.max(
    entry.atProgressCount,
    eventWatermarkMinProgressCount(entry.atLastSeq),
  );
  if (
    current.hasSnapshot &&
    current.progressCount > effectiveMinProgressCount &&
    (entry.watermarkAnchored || current.endReason !== 'awaiting_human')
  ) {
    return true;
  }

  const endReasonMinProgressCount = Math.max(
    entry.atProgressCount,
    entry.atLastSeq >= 0 ? (effectiveZeroBased ? entry.atLastSeq + 1 : entry.atLastSeq) : 0,
  );
  if (
    entry.startedWhileAwaitingHuman &&
    current.hasSnapshot &&
    current.progressCount >= endReasonMinProgressCount &&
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
 * Preserves baseline `origin/main` submission, re-entrancy (`session:call_id`),
 * and `retained`/`visibleApprovals` control semantics verbatim while scoping
 * display-only drafts, feedback, and standalone receipts to `(session, call_id, created_at_ms)`
 * with watermark-safe forward progress tracking.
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

  const hasSnapshot = progress === undefined || progress.snapshotEventCount !== undefined;
  const progressCount =
    progress === undefined ? eventCount : (progress.snapshotEventCount ?? 0);
  const lastSeq = progress?.lastSeq ?? -1;
  const isZeroBased = Boolean(progress?.isZeroBased);
  const endReason = progress?.lastTurnEndReason ?? null;
  const pendingHitlCalls = progress?.pendingHitlCalls;
  const currentProgress = useMemo<ProgressSnapshot>(
    () => ({
      progressCount,
      lastSeq,
      hasSnapshot,
      isZeroBased,
      endReason,
      pendingHitlCalls: pendingHitlCalls ?? [],
    }),
    [endReason, hasSnapshot, isZeroBased, lastSeq, pendingHitlCalls, progressCount],
  );
  const progressRef = useRef(currentProgress);
  progressRef.current = currentProgress;
  const hasProgressArgRef = useRef(progress !== undefined);
  hasProgressArgRef.current = progress !== undefined;
  const activeSessionIdRef = useRef(activeSessionId);
  activeSessionIdRef.current = activeSessionId;
  const approvalsRef = useRef(approvals);
  approvalsRef.current = approvals;
  const pendingReceiptTrackersRef = useRef<
    Map<string, { entry: StoredReceipt; superseded: boolean }>
  >(new Map());

  if (activeSessionId && pendingReceiptTrackersRef.current.size > 0) {
    for (const tracker of pendingReceiptTrackersRef.current.values()) {
      if (tracker.entry.sessionId !== activeSessionId || tracker.superseded) continue;
      const anchored = anchorReceiptWatermark(tracker.entry, currentProgress);
      tracker.entry = anchored;
      if (
        isReusedCallIdSuperseded(anchored, approvals) ||
        ((anchored.watermarkAnchored || currentProgress.hasSnapshot) &&
          isReceiptSuperseded(anchored, currentProgress))
      ) {
        tracker.superseded = true;
      }
    }
  }

  const callIdOf = (target: AskUserTarget): string =>
    typeof target === 'string' ? target : target.call_id;

  // Baseline `session:call_id` key for submission re-entrancy, busy state, and retained cards.
  const submitKeyFor = useCallback(
    (target: AskUserTarget): string => `${activeSessionId ?? ''}:${callIdOf(target)}`,
    [activeSessionId],
  );

  // Per-instance key strictly for display-only drafts and inline feedback notices.
  const displayKeyFor = useCallback(
    (target: AskUserTarget): string => {
      const sid = activeSessionId ?? '';
      if (typeof target !== 'string') {
        return `${sid}:${target.call_id}:${target.created_at_ms}`;
      }
      const live = approvals.find((ap) => ap.call_id === target);
      if (live) return `${sid}:${live.call_id}:${live.created_at_ms}`;
      const retainedEntry = retained[`${sid}:${target}`];
      if (retainedEntry) return `${sid}:${retainedEntry.call_id}:${retainedEntry.created_at_ms}`;
      return `${sid}:${target}`;
    },
    [activeSessionId, approvals, retained],
  );

  const liveAskCallIds = useMemo(
    () => new Set(approvals.filter((ap) => ap.kind === 'ask_user').map((ap) => ap.call_id)),
    [approvals],
  );

  // Baseline retained drop semantics: drop once the live ask_user list contains call_id
  // and no submission is currently in flight for `session:call_id`.
  useEffect(() => {
    if (!activeSessionId || liveAskCallIds.size === 0) return;
    setRetained((prev) => {
      let changed = false;
      const next = { ...prev };
      for (const cid of liveAskCallIds) {
        const k = submitKeyFor(cid);
        if (k in next && !inflight[k]) {
          delete next[k];
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, [activeSessionId, inflight, liveAskCallIds, submitKeyFor]);

  // Clear standalone receipts on genuine post-submit forward progress (crossing the
  // submit-time or once-anchored initial hydration watermark) or reused call_id.
  useEffect(() => {
    if (!activeSessionId) return;
    setReceiptsBySession((prev) => {
      const list = prev[activeSessionId];
      if (!list || list.length === 0) return prev;
      let changed = false;
      const remaining: StoredReceipt[] = [];
      for (const entry of list) {
        const anchored = anchorReceiptWatermark(entry, currentProgress);
        if (
          isReceiptSuperseded(anchored, currentProgress) ||
          isReusedCallIdSuperseded(anchored, approvals)
        ) {
          changed = true;
          continue;
        }
        if (anchored !== entry) {
          changed = true;
        }
        remaining.push(anchored);
      }
      if (!changed) return prev;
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
    const base = approvals.filter(
      (ap) => ap.kind === 'ask_user' || !resolvingIds.has(ap.call_id),
    );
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

  // Surface per-instance read-only receipt notices after consumed ask_user cards unmount.
  const receiptNotices = useMemo<readonly AskUserReceiptNotice[]>(() => {
    if (!activeSessionId) return [];
    const list = receiptsBySession[activeSessionId];
    if (!list || list.length === 0) return [];
    return list
      .filter((entry) => {
        const anchored = anchorReceiptWatermark(entry, currentProgress);
        return (
          !isReceiptSuperseded(anchored, currentProgress) &&
          !isReusedCallIdSuperseded(anchored, approvals) &&
          !visibleApprovals.some((ap) => ap.call_id === entry.callId)
        );
      })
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
    (target: AskUserTarget): boolean => Boolean(inflight[submitKeyFor(target)]),
    [inflight, submitKeyFor],
  );

  const draftFor = useCallback(
    (target: AskUserTarget): string => drafts[displayKeyFor(target)] ?? '',
    [displayKeyFor, drafts],
  );

  const feedbackFor = useCallback(
    (target: AskUserTarget): ApprovalCardFeedback | null =>
      feedback[displayKeyFor(target)] ?? null,
    [displayKeyFor, feedback],
  );

  const setDraftFor = useCallback(
    (target: AskUserTarget, value: string): void => {
      const k = displayKeyFor(target);
      setDrafts((prev) => (prev[k] === value ? prev : { ...prev, [k]: value }));
    },
    [displayKeyFor],
  );

  const setFeedbackFor = useCallback(
    (target: AskUserTarget, next: ApprovalCardFeedback | null): void => {
      const k = displayKeyFor(target);
      setFeedback((prev) => ({ ...prev, [k]: next }));
    },
    [displayKeyFor],
  );

  const canDismiss = useCallback(
    (target: AskUserTarget): boolean => {
      const sk = submitKeyFor(target);
      return Boolean(retained[sk]) && !liveAskCallIds.has(callIdOf(target)) && !inflight[sk];
    },
    [inflight, liveAskCallIds, retained, submitKeyFor],
  );

  const dismiss = useCallback(
    (target: AskUserTarget): void => {
      const sk = submitKeyFor(target);
      const dk = displayKeyFor(target);
      setRetained((prev) => {
        if (!(sk in prev)) return prev;
        const next = { ...prev };
        delete next[sk];
        return next;
      });
      setFeedback((prev) => ({ ...prev, [dk]: null }));
    },
    [displayKeyFor, submitKeyFor],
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
      const submitKey = `${sid}:${approval.call_id}`;
      const displayKey = `${sid}:${approval.call_id}:${approval.created_at_ms}`;
      const copy = askUserCopy(locale);

      // Guard missing handler without wiping the user's draft (P2-2).
      if (!onResolveApproval) {
        const blocked: ResolveApprovalOutcome = {
          status: 'not_submitted',
          message: copy.notSubmittedBlocked,
        };
        setFeedback((prev) => ({
          ...prev,
          [displayKey]: { tone: 'error', text: copy.notSubmittedBlocked },
        }));
        return blocked;
      }

      // Baseline re-entrancy guard keyed strictly by `session:call_id` (P1-3).
      if (inflightRef.current.has(submitKey)) {
        return { status: 'not_submitted' };
      }

      // Snapshot the submitting session's forward progress + snapshot watermark BEFORE awaiting.
      const startProgress = progressRef.current;
      const atMinNextSeq = !hasProgressArgRef.current
        ? Number.POSITIVE_INFINITY
        : startProgress.lastSeq + 1;
      const baseReceipt: StoredReceipt = {
        sessionId: sid,
        callId: approval.call_id,
        createdAtMs: approval.created_at_ms,
        text: '',
        atProgressCount: startProgress.progressCount,
        atLastSeq: startProgress.lastSeq,
        atMinNextSeq,
        watermarkAnchored: startProgress.hasSnapshot,
        isZeroBased: startProgress.isZeroBased,
        startedWhileAwaitingHuman: startProgress.endReason === 'awaiting_human',
      };
      pendingReceiptTrackersRef.current.set(displayKey, {
        entry: baseReceipt,
        superseded: false,
      });

      inflightRef.current.add(submitKey);
      setInflight((prev) => ({ ...prev, [submitKey]: true }));
      setRetained((prev) => ({ ...prev, [submitKey]: approval }));
      setFeedback((prev) => ({ ...prev, [displayKey]: null }));
      try {
        const outcome = await onResolveApproval(approval.call_id, decision, text);
        if (isResolveApprovalOutcome(outcome)) {
          if (outcome.status === 'submitted') {
            const receiptText = outcome.message ?? copy.received;
            const tracker = pendingReceiptTrackersRef.current.get(displayKey);
            const rawStored: StoredReceipt = {
              ...(tracker ? tracker.entry : baseReceipt),
              text: receiptText,
            };
            const stored =
              activeSessionIdRef.current === sid
                ? anchorReceiptWatermark(rawStored, progressRef.current)
                : rawStored;
            const alreadySuperseded =
              Boolean(tracker?.superseded) ||
              (activeSessionIdRef.current === sid &&
                (isReceiptSuperseded(stored, progressRef.current) ||
                  isReusedCallIdSuperseded(stored, approvalsRef.current)));
            setDrafts((prev) => ({ ...prev, [displayKey]: '' }));
            setFeedback((prev) => ({
              ...prev,
              [displayKey]: { tone: 'status', text: receiptText },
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
              if (!(submitKey in prev)) return prev;
              const next = { ...prev };
              delete next[submitKey];
              return next;
            });
          } else {
            // Re-assert retention so an intermediate live refresh cannot drop the
            // card and hide the preserved draft / honest error notice (P1-2).
            setRetained((prev) => ({ ...prev, [submitKey]: approval }));
            setFeedback((prev) => ({
              ...prev,
              [displayKey]: {
                tone: 'error',
                text:
                  outcome.message ??
                  (outcome.status === 'unconfirmed' ? copy.unconfirmed : copy.notSubmittedBlocked),
              },
            }));
          }
          return outcome;
        }
        setDrafts((prev) => ({ ...prev, [displayKey]: '' }));
        setRetained((prev) => {
          if (!(submitKey in prev)) return prev;
          const next = { ...prev };
          delete next[submitKey];
          return next;
        });
        return outcome;
      } catch (err) {
        const classified = classifyAskUserResolveError(err, locale);
        setRetained((prev) => ({ ...prev, [submitKey]: approval }));
        setFeedback((prev) => ({
          ...prev,
          [displayKey]: { tone: 'error', text: classified.message ?? copy.unconfirmed },
        }));
        return classified;
      } finally {
        pendingReceiptTrackersRef.current.delete(displayKey);
        inflightRef.current.delete(submitKey);
        setInflight((prev) => {
          if (!(submitKey in prev)) return prev;
          const next = { ...prev };
          delete next[submitKey];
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
