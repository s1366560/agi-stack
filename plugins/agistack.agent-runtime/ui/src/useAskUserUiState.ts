import { useCallback, useEffect, useMemo, useRef, useState } from 'react';

import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';
import type { ApprovalCardFeedback } from './ApprovalCard';
import {
  askUserCopy,
  classifyAskUserResolveError,
  isResolveApprovalOutcome,
  type ResolveApprovalOutcome,
} from './askUserFeedback';
import {
  isResolvingForApproval,
  type BoundResolvingApproval,
} from './sessionApprovalProjection';

export type ResolveApprovalHandler = (
  callId: string,
  decision: string,
  text?: string,
) => void | ResolveApprovalOutcome | Promise<ResolveApprovalOutcome | void>;

export type AskUserTarget = string | Pick<PendingApprovalDto, 'call_id' | 'created_at_ms'>;

export type ResolvingLookup =
  | ReadonlySet<string>
  | Readonly<Record<string, BoundResolvingApproval>>;

export interface AskUserReceiptNotice {
  readonly callId: string;
  readonly text: string;
}

export interface AskUserSessionProgress {
  readonly lastSeq?: number;
  readonly snapshotEventCount?: number;
  readonly lastTurnEndReason?: string | null;
  readonly pendingHitlCalls?: readonly string[];
  readonly snapshot?: SessionSnapshotDto;
  readonly events?: readonly SessionEventDto[];
  readonly hasMoreEvents?: boolean;
}

interface StoredReceipt {
  readonly callId: string;
  readonly text: string;
  readonly atProgressCount: number;
  readonly atLastSeq: number;
  readonly startedWhileAwaitingHuman: boolean;
}

interface ProgressSnapshot {
  readonly progressCount: number;
  readonly lastSeq: number;
  readonly endReason: string | null;
  readonly pendingHitlCalls: readonly string[];
}

function isReceiptSuperseded(entry: StoredReceipt, current: ProgressSnapshot): boolean {
  if (current.progressCount > entry.atProgressCount) return true;
  if (current.lastSeq > entry.atLastSeq) return true;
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

export interface AskUserUiState {
  readonly visibleApprovals: PendingApprovalDto[];
  readonly receiptNotice: AskUserReceiptNotice | null;
  readonly dismissReceiptNotice: () => void;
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
 * Keeps unsubmitted drafts, honest inline receipt/error notices, and in-flight
 * or offline card visibility across transient `approvalsBySession` refreshes
 * without modifying shared `tool_approval`, `RecoveryStore`, or backend paths.
 */
export function useAskUserUiState(
  activeSessionId: string | null,
  approvals: readonly PendingApprovalDto[],
  resolving: ResolvingLookup,
  eventCount: number,
  locale: string,
  onResolveApproval?: ResolveApprovalHandler,
  progress?: AskUserSessionProgress,
): AskUserUiState {
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [feedback, setFeedback] = useState<Record<string, ApprovalCardFeedback | null>>({});
  const [retained, setRetained] = useState<Record<string, PendingApprovalDto>>({});
  const [inflight, setInflight] = useState<Record<string, boolean>>({});
  const [receiptsBySession, setReceiptsBySession] = useState<Record<string, StoredReceipt>>({});
  const inflightRef = useRef<Set<string>>(new Set());
  const progressCount = Math.max(eventCount, progress?.snapshotEventCount ?? 0);
  const lastSeq = progress?.lastSeq ?? -1;
  const endReason = progress?.lastTurnEndReason ?? null;
  const pendingHitlCalls = progress?.pendingHitlCalls;
  const currentProgress = useMemo<ProgressSnapshot>(
    () => ({
      progressCount,
      lastSeq,
      endReason,
      pendingHitlCalls: pendingHitlCalls ?? [],
    }),
    [endReason, lastSeq, pendingHitlCalls, progressCount],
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

  const liveAskCallIds = useMemo(
    () => new Set(approvals.filter((ap) => ap.kind === 'ask_user').map((ap) => ap.call_id)),
    [approvals],
  );

  // Drop retained fallback entries once a live ask_user with the same call_id arrives
  // (exact instance OR a newer turn reusing call_id) and that retained key is not in flight.
  useEffect(() => {
    if (!activeSessionId || liveAskCallIds.size === 0) return;
    setRetained((prev) => {
      let changed = false;
      const next = { ...prev };
      const prefix = `${activeSessionId}:`;
      for (const [k, ap] of Object.entries(next)) {
        if (k.startsWith(prefix) && liveAskCallIds.has(ap.call_id) && !inflight[k]) {
          delete next[k];
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, [activeSessionId, inflight, liveAskCallIds]);

  // Clear standalone receipt notice once session progress or terminal snapshot advances.
  useEffect(() => {
    if (!activeSessionId) return;
    setReceiptsBySession((prev) => {
      const current = prev[activeSessionId];
      if (!current || !isReceiptSuperseded(current, currentProgress)) return prev;
      const next = { ...prev };
      delete next[activeSessionId];
      return next;
    });
  }, [activeSessionId, currentProgress]);

  const visibleApprovals = useMemo(() => {
    const isSet = resolving instanceof Set;
    const base = approvals.filter((ap) => {
      if (ap.kind === 'ask_user') return true;
      if (isSet) return !(resolving as ReadonlySet<string>).has(ap.call_id);
      const map = resolving as Readonly<Record<string, BoundResolvingApproval>>;
      return !isResolvingForApproval(
        ap,
        map[ap.call_id],
        progress?.snapshot,
        progress?.events,
        progress?.hasMoreEvents,
      );
    });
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
  }, [
    activeSessionId,
    approvals,
    progress?.events,
    progress?.hasMoreEvents,
    progress?.snapshot,
    resolving,
    retained,
  ]);

  // Surface standalone receipt notice after a consumed ask_user card unmounts (P1-4 / P1-1).
  const receiptNotice = useMemo<AskUserReceiptNotice | null>(() => {
    if (!activeSessionId) return null;
    const entry = receiptsBySession[activeSessionId];
    if (!entry || isReceiptSuperseded(entry, currentProgress)) return null;
    if (visibleApprovals.some((ap) => ap.call_id === entry.callId)) return null;
    return { callId: entry.callId, text: entry.text };
  }, [activeSessionId, currentProgress, receiptsBySession, visibleApprovals]);

  const dismissReceiptNotice = useCallback((): void => {
    if (!activeSessionId) return;
    setReceiptsBySession((prev) => {
      if (!(activeSessionId in prev)) return prev;
      const next = { ...prev };
      delete next[activeSessionId];
      return next;
    });
  }, [activeSessionId]);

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

      // Snapshot the submitting session's progress BEFORE awaiting so WS->HTTP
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
              callId: approval.call_id,
              text: receiptText,
              atProgressCount: startProgress.progressCount,
              atLastSeq: startProgress.lastSeq,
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
              if (alreadySuperseded) {
                if (!(sid in prev)) return prev;
                const next = { ...prev };
                delete next[sid];
                return next;
              }
              return { ...prev, [sid]: stored };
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
                  (outcome.status === 'unconfirmed' ? copy.unconfirmed : copy.notSubmittedStale),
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
