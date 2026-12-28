import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';

import { unwrapEventData, type ResolvingApproval } from './sessionStreamHelpers';

const HITL_PAUSE_CODES = new Set(['AWAITING_HUMAN', 'APPROVAL_REQUIRED']);

function eventTurnNumber(event: SessionEventDto): number {
  const data = unwrapEventData(event);
  return typeof data.turn === 'number' && Number.isFinite(data.turn) ? data.turn : 0;
}

/** True when a session event marks a terminal turn end (not an HITL pause). */
export function isTerminalTurnEndEvent(event: SessionEventDto): boolean {
  if (event.event_type !== 'turn_end' && event.event_type !== 'turn_ended') {
    return false;
  }
  const endReason = String(unwrapEventData(event).reason ?? '').toLowerCase();
  return endReason !== 'awaiting_human';
}

/**
 * Extracts a specific HITL `call_id` proven settled by a session event:
 * - A non-HITL `tool_result` (completed or non-pause error), or
 * - An injected `hitl_resolution|<decision>|<call_id>|<tool>` user message.
 */
export function extractSettledApprovalCallId(event: SessionEventDto): string | null {
  const data = unwrapEventData(event);
  if (event.event_type === 'tool_result') {
    const callId = typeof data.call_id === 'string' && data.call_id ? data.call_id : null;
    if (!callId) return null;
    const err = data.error;
    const code =
      err && typeof err === 'object' && typeof (err as { code?: unknown }).code === 'string'
        ? (err as { code: string }).code
        : null;
    return code && HITL_PAUSE_CODES.has(code) ? null : callId;
  }
  if (event.event_type === 'user_message') {
    const source = data.source;
    if (
      source &&
      typeof source === 'object' &&
      (source as { kind?: unknown }).kind === 'injected' &&
      typeof (source as { producer?: unknown }).producer === 'string'
    ) {
      const producer = (source as { producer: string }).producer;
      if (producer.startsWith('hitl_resolution|')) {
        const parts = producer.split('|');
        return parts.length >= 3 && parts[2] ? parts[2] : null;
      }
    }
  }
  return null;
}

/**
 * True when ordered session events prove the latest occurrence of `callId` has
 * settled. Walks the full event slice without early-returning so a reused
 * `call_id` (e.g., `call_0` in a newer turn) resets `settled` cleanly.
 */
export function isApprovalSettledInEvents(
  events: readonly SessionEventDto[],
  callId: string,
): boolean {
  let seenCall = false;
  let settled = false;
  for (const ev of events) {
    if (ev.event_type === 'tool_call') {
      const data = unwrapEventData(ev);
      if (data.call_id === callId) {
        seenCall = true;
        settled = false;
      }
    } else if (extractSettledApprovalCallId(ev) === callId) {
      settled = true;
    } else if (seenCall && isTerminalTurnEndEvent(ev)) {
      settled = true;
    }
  }
  return settled;
}

/**
 * True when `snapshot` lags behind live `events` (including paginated histories
 * where `events[0].seq > 0` or `hasMoreEvents` is true, and older-turn snapshots).
 */
export function isSnapshotBehindEvents(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  if (!snapshot) return true;
  if (events.length > snapshot.event_count) return true;
  if (events.length > 0) {
    const firstSeq = events[0].seq;
    const lastSeq = events[events.length - 1].seq;
    if (lastSeq > snapshot.event_count) return true;
    const isZeroBased = firstSeq === 0 || hasMoreEvents;
    if (isZeroBased && lastSeq >= snapshot.event_count) {
      return true;
    }
  }
  for (const ev of events) {
    if (eventTurnNumber(ev) > snapshot.current_turn) {
      return true;
    }
  }
  return false;
}

/**
 * True when `snapshot` is strictly ahead of cached `events` (for example, when
 * independent history/snapshot reads or a newer projection arrive before Turn-2 events).
 */
export function isSnapshotAheadOfEvents(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  if (!snapshot || isSnapshotBehindEvents(snapshot, events, hasMoreEvents)) {
    return false;
  }
  if (events.length === 0) return snapshot.event_count > 0;
  let maxTurn = 0;
  for (const ev of events) {
    const turn = eventTurnNumber(ev);
    if (turn > maxTurn) maxTurn = turn;
  }
  if (maxTurn > 0 && snapshot.current_turn > maxTurn) return true;
  const firstSeq = events[0].seq;
  const lastSeq = events[events.length - 1].seq;
  const coveredCount =
    firstSeq === 0 || hasMoreEvents ? lastSeq + 1 : Math.max(lastSeq, events.length);
  return snapshot.event_count > coveredCount;
}

/**
 * True when cached `events` settle `callId` and no strictly newer `snapshot`
 * explicitly re-declares `callId` as pending (e.g., reused `call_0` in a newer turn
 * whose `tool_call` event is not yet cached).
 */
export function isApprovalSettledAgainstSnapshot(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  callId: string,
  hasMoreEvents = false,
): boolean {
  if (
    snapshot &&
    snapshot.pending_hitl_calls.includes(callId) &&
    isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents)
  ) {
    return false;
  }
  return isApprovalSettledInEvents(events, callId);
}

/** Immutably updates `resolvingApprovalsBySession[sessionId]` without churn. */
export function applySessionResolving(
  map: Record<string, Record<string, ResolvingApproval>>,
  sessionId: string,
  nextForSession: Record<string, ResolvingApproval> | undefined,
): Record<string, Record<string, ResolvingApproval>> {
  const prev = map[sessionId];
  if (prev === nextForSession) return map;
  const next = { ...map };
  if (!nextForSession || Object.keys(nextForSession).length === 0) {
    if (!(sessionId in next)) return map;
    delete next[sessionId];
    return next;
  }
  next[sessionId] = nextForSession;
  return next;
}

/** Immutably updates `approvalsBySession[sessionId]` without churn. */
export function applySessionApprovals(
  map: Record<string, PendingApprovalDto[]>,
  sessionId: string,
  nextApprovals: PendingApprovalDto[] | undefined,
): Record<string, PendingApprovalDto[]> {
  if (map[sessionId] === nextApprovals) return map;
  return { ...map, [sessionId]: nextApprovals ?? [] };
}

/** Pure display-state pruning of optimistic resolving entries on a live `session_event`. */
export function pruneResolvingForSessionEvent(
  curResolving: Record<string, ResolvingApproval> | undefined,
  event: SessionEventDto,
  events: readonly SessionEventDto[] = [],
  snapshot?: SessionSnapshotDto,
  hasMoreEvents = false,
): Record<string, ResolvingApproval> | undefined {
  if (!curResolving) return undefined;
  const settledCallId = extractSettledApprovalCallId(event);
  if (
    settledCallId &&
    settledCallId in curResolving &&
    (events.length === 0 ||
      isApprovalSettledAgainstSnapshot(snapshot, events, settledCallId, hasMoreEvents))
  ) {
    const next = { ...curResolving };
    delete next[settledCallId];
    return Object.keys(next).length > 0 ? next : undefined;
  }
  const isLatestEvent =
    (events.length === 0 || event.seq >= events[events.length - 1].seq) &&
    !isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents);
  const evType = event.event_type;
  if (
    isLatestEvent &&
    settledCallId === null &&
    (evType === 'user_message' ||
      evType === 'assistant_message' ||
      isTerminalTurnEndEvent(event))
  ) {
    return undefined;
  }
  return curResolving;
}

/** Returns `snapshot` only when it is not behind live `events` (for status derivation). */
export function authoritativeSnapshot(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): SessionSnapshotDto | undefined {
  return isSnapshotBehindEvents(snapshot, events, hasMoreEvents) ? undefined : snapshot;
}

/**
 * Pure display-state pruning of optimistic resolving entries against an
 * incoming projection, HTTP hydration snapshot, or refreshed approval list.
 */
export function pruneResolvingForSnapshot(
  curResolving: Record<string, ResolvingApproval> | undefined,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  opts?: {
    readonly terminalSnapshotOnly?: boolean;
    readonly liveApprovals?: readonly PendingApprovalDto[];
    readonly hasMoreEvents?: boolean;
  },
): Record<string, ResolvingApproval> | undefined {
  if (!curResolving) return undefined;
  const hasMoreEvents = opts?.hasMoreEvents ?? false;
  const authoritative =
    Boolean(snapshot) && !isSnapshotBehindEvents(snapshot, events, hasMoreEvents);
  const liveIds = opts?.liveApprovals
    ? new Set(opts.liveApprovals.map((ap) => ap.call_id))
    : null;
  let changed = false;
  const nextForSession: Record<string, ResolvingApproval> = {};

  for (const [cid, rec] of Object.entries(curResolving)) {
    let settled = isApprovalSettledAgainstSnapshot(snapshot, events, cid, hasMoreEvents);
    if (!settled && authoritative && snapshot) {
      const stillPendingInSnap = snapshot.pending_hitl_calls.includes(cid);
      const stillPendingInLive = liveIds ? liveIds.has(cid) : false;
      const isTerminal =
        snapshot.last_turn_end_reason !== null &&
        snapshot.last_turn_end_reason !== 'awaiting_human';
      if (opts?.terminalSnapshotOnly) {
        if (isTerminal && !stillPendingInSnap && !stillPendingInLive) {
          settled = true;
        }
      } else if (
        (snapshot.last_turn_end_reason !== 'awaiting_human' && !stillPendingInSnap) ||
        (snapshot.pending_hitl_calls.length > 0 && !stillPendingInSnap)
      ) {
        settled = true;
      }
    }
    if (settled) {
      changed = true;
    } else {
      nextForSession[cid] = rec;
    }
  }

  if (!changed) return curResolving;
  return Object.keys(nextForSession).length > 0 ? nextForSession : undefined;
}

/** Pure display-state pruning of stale `approvalsBySession` entries on a live `session_event`. */
export function pruneApprovalsForSessionEvent(
  curApprovals: PendingApprovalDto[] | undefined,
  event: SessionEventDto,
  events: readonly SessionEventDto[],
  snapshot?: SessionSnapshotDto,
  hasMoreEvents = false,
): PendingApprovalDto[] | undefined {
  if (!curApprovals || curApprovals.length === 0) return curApprovals;
  const settledCallId = extractSettledApprovalCallId(event);
  if (
    settledCallId &&
    isApprovalSettledAgainstSnapshot(snapshot, events, settledCallId, hasMoreEvents)
  ) {
    const filtered = curApprovals.filter((ap) => ap.call_id !== settledCallId);
    return filtered.length === curApprovals.length ? curApprovals : filtered;
  }
  if (isTerminalTurnEndEvent(event)) {
    const isLatestEvent =
      (events.length === 0 || event.seq >= events[events.length - 1].seq) &&
      !isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents);
    const endTurn = eventTurnNumber(event);
    const filtered = curApprovals.filter((ap) => {
      if (isApprovalSettledAgainstSnapshot(snapshot, events, ap.call_id, hasMoreEvents)) {
        return false;
      }
      if (!isLatestEvent) return true;
      if (endTurn <= 0) return false;
      for (let i = events.length - 1; i >= 0; i -= 1) {
        const ev = events[i];
        if (ev.event_type === 'tool_call' && unwrapEventData(ev).call_id === ap.call_id) {
          return eventTurnNumber(ev) > endTurn;
        }
      }
      return false;
    });
    return filtered.length === curApprovals.length ? curApprovals : filtered;
  }
  return curApprovals;
}

/** Pure display-state pruning of stale `approvalsBySession` entries on projection or hydration. */
export function pruneApprovalsForSnapshot(
  curApprovals: PendingApprovalDto[] | undefined,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): PendingApprovalDto[] | undefined {
  if (!curApprovals || curApprovals.length === 0) return curApprovals;
  const authoritative =
    Boolean(snapshot) && !isSnapshotBehindEvents(snapshot, events, hasMoreEvents);
  const isTerminal =
    authoritative &&
    snapshot !== undefined &&
    snapshot.last_turn_end_reason !== null &&
    snapshot.last_turn_end_reason !== 'awaiting_human';
  const hasExplicitPendingSet =
    authoritative && snapshot !== undefined && snapshot.pending_hitl_calls.length > 0;

  const filtered = curApprovals.filter((ap) => {
    if (isApprovalSettledAgainstSnapshot(snapshot, events, ap.call_id, hasMoreEvents)) {
      return false;
    }
    if ((isTerminal || hasExplicitPendingSet) && snapshot) {
      return snapshot.pending_hitl_calls.includes(ap.call_id);
    }
    return true;
  });
  return filtered.length === curApprovals.length ? curApprovals : filtered;
}

/** Combined pure display reconciliation for `session_event` wire frames. */
export function reconcileEventApprovals(
  approvalsBySession: Record<string, PendingApprovalDto[]>,
  resolvingBySession: Record<string, Record<string, ResolvingApproval>>,
  sessionId: string,
  event: SessionEventDto,
  events: readonly SessionEventDto[],
  snapshot?: SessionSnapshotDto,
  hasMoreEvents = false,
) {
  return {
    approvalsBySession: applySessionApprovals(
      approvalsBySession,
      sessionId,
      pruneApprovalsForSessionEvent(
        approvalsBySession[sessionId],
        event,
        events,
        snapshot,
        hasMoreEvents,
      ),
    ),
    resolvingApprovalsBySession: applySessionResolving(
      resolvingBySession,
      sessionId,
      pruneResolvingForSessionEvent(
        resolvingBySession[sessionId],
        event,
        events,
        snapshot,
        hasMoreEvents,
      ),
    ),
  };
}

/** Combined pure display reconciliation for `projection` and `hydrateSession`. */
export function reconcileSnapshotApprovals(
  approvalsBySession: Record<string, PendingApprovalDto[]>,
  resolvingBySession: Record<string, Record<string, ResolvingApproval>>,
  sessionId: string,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
) {
  return {
    approvalsBySession: applySessionApprovals(
      approvalsBySession,
      sessionId,
      pruneApprovalsForSnapshot(approvalsBySession[sessionId], snapshot, events, hasMoreEvents),
    ),
    resolvingApprovalsBySession: applySessionResolving(
      resolvingBySession,
      sessionId,
      pruneResolvingForSnapshot(resolvingBySession[sessionId], snapshot, events, { hasMoreEvents }),
    ),
  };
}
