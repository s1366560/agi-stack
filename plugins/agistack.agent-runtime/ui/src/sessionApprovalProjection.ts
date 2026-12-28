import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';

import { unwrapEventData, type ResolvingApproval } from './sessionStreamHelpers';

const HITL_PAUSE_CODES = new Set(['AWAITING_HUMAN', 'APPROVAL_REQUIRED']);
const MAX_SETTLED_INSTANCE_KEYS = 64;

/** Optional instance metadata bound to an optimistic `ResolvingApproval` at submission time. */
export interface ResolvingInstanceBinding {
  readonly approvalCreatedAtMs?: number;
  readonly approvalKind?: string;
  readonly approvalRawArguments?: string;
  readonly approvalReason?: string;
  readonly approvalTurn?: number;
  readonly approvalToolCallSeq?: number;
  readonly atSnapshotEventCount?: number;
  readonly atLastEventSeq?: number;
}

export type BoundResolvingApproval = ResolvingApproval & ResolvingInstanceBinding;

export interface ToolCallMeta {
  readonly seq: number;
  readonly turn: number;
  readonly name?: string;
  readonly rawArguments?: string;
}

interface EventSettlementProof {
  readonly settled: boolean;
  readonly settledTurn: number;
  readonly awaitingHumanAfterSettlement: boolean;
}

function eventTurnNumber(event: SessionEventDto): number {
  const turn = unwrapEventData(event).turn;
  return typeof turn === 'number' && Number.isFinite(turn) ? turn : 0;
}

function isZeroBasedHistory(events: readonly SessionEventDto[], hasMoreEvents: boolean): boolean {
  return hasMoreEvents || (events.length > 0 && events[0].seq === 0);
}

/** Stable instance key for a concrete pending approval occurrence. */
export function approvalInstanceKey(callId: string, createdAtMs: number): string {
  return `${callId}@${createdAtMs}`;
}

/** True when a session event is an HITL pause `turn_end` (`reason === 'awaiting_human'`). */
export function isAwaitingHumanTurnEndEvent(event: SessionEventDto): boolean {
  return (
    (event.event_type === 'turn_end' || event.event_type === 'turn_ended') &&
    String(unwrapEventData(event).reason ?? '').toLowerCase() === 'awaiting_human'
  );
}

/** True when a session event marks a terminal turn end (not an HITL pause). */
export function isTerminalTurnEndEvent(event: SessionEventDto): boolean {
  return (
    (event.event_type === 'turn_end' || event.event_type === 'turn_ended') &&
    String(unwrapEventData(event).reason ?? '').toLowerCase() !== 'awaiting_human'
  );
}

/** True when `events` form a gap-free contiguous sequence (`ev[i].seq === ev[i-1].seq + 1`). */
export function isEventSliceContiguous(events: readonly SessionEventDto[]): boolean {
  for (let i = 1; i < events.length; i += 1) {
    if (events[i].seq !== events[i - 1].seq + 1) return false;
  }
  return true;
}

/** Extracts a specific HITL `call_id` proven settled by a `tool_result` or injected `hitl_resolution`. */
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

/** Returns metadata for the latest `tool_call` event matching `callId`, if cached. */
export function findLatestToolCallMeta(
  events: readonly SessionEventDto[],
  callId: string,
): ToolCallMeta | null {
  for (let i = events.length - 1; i >= 0; i -= 1) {
    const ev = events[i];
    if (ev.event_type === 'tool_call') {
      const data = unwrapEventData(ev);
      if (data.call_id === callId) {
        return {
          seq: ev.seq,
          turn: eventTurnNumber(ev),
          name: typeof data.name === 'string' ? data.name : undefined,
          rawArguments: typeof data.raw_arguments === 'string' ? data.raw_arguments : undefined,
        };
      }
    }
  }
  return null;
}

/** True when a single event `ev` is strictly newer than `snapshot`'s watermark. */
export function isEventStrictlyAfterSnapshot(
  ev: SessionEventDto,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  if (!snapshot) return true;
  if (eventTurnNumber(ev) > snapshot.current_turn) return true;
  return isZeroBasedHistory(events, hasMoreEvents)
    ? ev.seq >= snapshot.event_count
    : ev.seq > snapshot.event_count;
}

/** True when `snapshot` lags behind live `events` (including paginated histories). */
export function isSnapshotBehindEvents(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  if (!snapshot) return true;
  if (events.length > snapshot.event_count) return true;
  return events.some((ev) => isEventStrictlyAfterSnapshot(ev, snapshot, events, hasMoreEvents));
}

/** True when `snapshot` is strictly ahead of cached `events`'s tail. */
export function isSnapshotAheadOfEvents(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  if (!snapshot || isSnapshotBehindEvents(snapshot, events, hasMoreEvents)) return false;
  if (events.length === 0) return snapshot.event_count > 0;
  let maxTurn = 0;
  for (const ev of events) {
    const turn = eventTurnNumber(ev);
    if (turn > maxTurn) maxTurn = turn;
  }
  if (maxTurn > 0 && snapshot.current_turn > maxTurn) return true;
  const lastSeq = events[events.length - 1].seq;
  const coveredCount = isZeroBasedHistory(events, hasMoreEvents)
    ? lastSeq + 1
    : Math.max(lastSeq, events.length);
  return snapshot.event_count > coveredCount;
}

/** True when cached `events` reach `snapshot`'s watermark with zero internal sequence gaps. */
export function hasCompleteEventCoverageToSnapshot(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  if (!snapshot || events.length === 0) return false;
  if (isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents)) return false;
  return isEventSliceContiguous(events);
}

/** True when `event` is at the live frontier (not replayed behind cached events or snapshot). */
export function isLatestSessionEvent(
  event: SessionEventDto,
  events: readonly SessionEventDto[],
  snapshot?: SessionSnapshotDto,
  hasMoreEvents = false,
): boolean {
  const atTail = events.length === 0 || event.seq >= events[events.length - 1].seq;
  return atTail && !isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents);
}

function evaluateEventSettlement(
  events: readonly SessionEventDto[],
  callId: string,
  initialSeenCall = false,
): EventSettlementProof {
  let seenCall = initialSeenCall;
  let settled = false;
  let settledTurn = 0;
  let gapSinceSettled = false;
  let awaitingHumanAfterSettlement = false;
  let prevSeq: number | null = null;

  for (const ev of events) {
    if (prevSeq !== null && ev.seq > prevSeq + 1 && settled) gapSinceSettled = true;
    prevSeq = ev.seq;
    if (ev.event_type === 'tool_call') {
      if (unwrapEventData(ev).call_id === callId) {
        seenCall = true;
        settled = false;
        settledTurn = 0;
        gapSinceSettled = false;
        awaitingHumanAfterSettlement = false;
      }
    } else if (extractSettledApprovalCallId(ev) === callId) {
      settled = true;
      settledTurn = eventTurnNumber(ev);
      gapSinceSettled = false;
      awaitingHumanAfterSettlement = false;
    } else if (isAwaitingHumanTurnEndEvent(ev)) {
      if (settled) {
        awaitingHumanAfterSettlement = true;
        // A sequence gap before an awaiting_human pause could hide a reused tool_call(callId).
        if (gapSinceSettled) {
          settled = false;
          settledTurn = 0;
        }
      }
    } else if (seenCall && isTerminalTurnEndEvent(ev)) {
      settled = true;
      settledTurn = eventTurnNumber(ev);
      gapSinceSettled = false;
      awaitingHumanAfterSettlement = false;
    }
  }
  return { settled, settledTurn, awaitingHumanAfterSettlement };
}

/** True when ordered events prove the latest occurrence of `callId` has settled. */
export function isApprovalSettledInEvents(
  events: readonly SessionEventDto[],
  callId: string,
): boolean {
  return evaluateEventSettlement(events, callId, false).settled;
}

/**
 * Unified settlement proof against both `snapshot` and `events`:
 * - When `snapshot` explicitly lists `callId` in `pending_hitl_calls`, events strictly after
 *   `snapshot`'s watermark prove settlement even if earlier history had gaps.
 * - Pre-watermark events may override `snapshot.pending_hitl_calls` ONLY with contiguous gap-free
 *   coverage through `snapshot`, no subsequent `awaiting_human`, and matching turn.
 */
export function isApprovalSettledAgainstSnapshot(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  callId: string,
  hasMoreEvents = false,
): boolean {
  if (snapshot && snapshot.pending_hitl_calls.includes(callId)) {
    const postEvents = events.filter((ev) =>
      isEventStrictlyAfterSnapshot(ev, snapshot, events, hasMoreEvents),
    );
    if (postEvents.length > 0) {
      return evaluateEventSettlement(postEvents, callId, true).settled;
    }
    if (!hasCompleteEventCoverageToSnapshot(snapshot, events, hasMoreEvents)) return false;
    const proof = evaluateEventSettlement(events, callId, false);
    if (!proof.settled || proof.awaitingHumanAfterSettlement) return false;
    if (proof.settledTurn > 0 && snapshot.current_turn > 0 && proof.settledTurn < snapshot.current_turn) {
      return false;
    }
    return true;
  }
  return evaluateEventSettlement(events, callId, false).settled;
}

/** Builds an optimistic resolving record bound to the concrete pending approval instance. */
export function createBoundResolvingApproval(opts: {
  readonly callId: string;
  readonly toolName: string;
  readonly decision: string;
  readonly text?: string;
  readonly matchedApproval?: PendingApprovalDto;
  readonly snapshot?: SessionSnapshotDto;
  readonly events?: readonly SessionEventDto[];
  readonly hasMoreEvents?: boolean;
  readonly startedAtMs?: number;
}): BoundResolvingApproval {
  const { callId, toolName, decision, text, matchedApproval, snapshot, startedAtMs } = opts;
  const events = opts.events ?? [];
  const hasMoreEvents = opts.hasMoreEvents ?? false;
  const latestCall = findLatestToolCallMeta(events, callId);
  const turnFromCall = latestCall && latestCall.turn > 0 ? latestCall.turn : undefined;
  const effectiveSnapTurn =
    !isSnapshotBehindEvents(snapshot, events, hasMoreEvents) && snapshot && snapshot.current_turn > 0
      ? snapshot.current_turn
      : undefined;
  const approvalTurn =
    effectiveSnapTurn !== undefined && turnFromCall !== undefined
      ? Math.max(effectiveSnapTurn, turnFromCall)
      : (effectiveSnapTurn ?? turnFromCall);
  // Only bind toolCallSeq when the cached tool_call is not from an older turn (e.g., gapped cache).
  const approvalToolCallSeq =
    latestCall && (latestCall.turn === 0 || approvalTurn === undefined || latestCall.turn >= approvalTurn)
      ? latestCall.seq
      : undefined;
  return {
    callId,
    toolName: matchedApproval?.tool_name ?? toolName,
    decision,
    text,
    startedAtMs: startedAtMs ?? Date.now(),
    approvalCreatedAtMs: matchedApproval?.created_at_ms,
    approvalKind: matchedApproval?.kind,
    approvalRawArguments: matchedApproval?.raw_arguments,
    approvalReason: matchedApproval?.reason,
    approvalTurn,
    approvalToolCallSeq,
    atSnapshotEventCount: snapshot?.event_count,
    atLastEventSeq: events.length > 0 ? events[events.length - 1].seq : undefined,
  };
}

/** True when `events` contain a newer `tool_call` post-dating `resolving`'s bound instance. */
export function isResolvingSupersededByEvents(
  resolving: BoundResolvingApproval,
  events: readonly SessionEventDto[],
): boolean {
  const latestCall = findLatestToolCallMeta(events, resolving.callId);
  if (!latestCall) return false;
  if (resolving.approvalToolCallSeq !== undefined && latestCall.seq > resolving.approvalToolCallSeq) {
    return true;
  }
  if (resolving.atLastEventSeq !== undefined && latestCall.seq > resolving.atLastEventSeq) {
    return true;
  }
  return resolving.approvalTurn !== undefined && latestCall.turn > 0 && latestCall.turn > resolving.approvalTurn;
}

/** True when an authoritative `snapshot` proves the session advanced past `resolving.approvalTurn`. */
export function isResolvingSupersededBySnapshot(
  resolving: BoundResolvingApproval,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  if (!snapshot || isSnapshotBehindEvents(snapshot, events, hasMoreEvents)) return false;
  return resolving.approvalTurn !== undefined && snapshot.current_turn > resolving.approvalTurn;
}

/** True when `approval` is proven to be a different instance than `resolving`. */
export function isApprovalDifferentFromResolving(
  approval: PendingApprovalDto,
  resolving: BoundResolvingApproval | undefined,
  snapshot?: SessionSnapshotDto,
  events: readonly SessionEventDto[] = [],
  hasMoreEvents = false,
): boolean {
  if (!resolving || approval.call_id !== resolving.callId) return false;
  if (resolving.approvalCreatedAtMs !== undefined && approval.created_at_ms !== resolving.approvalCreatedAtMs) {
    return true;
  }
  if (resolving.approvalKind !== undefined && approval.kind !== resolving.approvalKind) return true;
  if (resolving.toolName && approval.tool_name && approval.tool_name !== resolving.toolName) return true;
  if (resolving.approvalRawArguments !== undefined && approval.raw_arguments !== resolving.approvalRawArguments) {
    return true;
  }
  if (resolving.approvalReason !== undefined && approval.reason !== resolving.approvalReason) return true;
  return (
    isResolvingSupersededByEvents(resolving, events) ||
    isResolvingSupersededBySnapshot(resolving, snapshot, events, hasMoreEvents)
  );
}

/** True when `resolving` belongs to the exact live `approval` instance. */
export function isResolvingForApproval(
  approval: PendingApprovalDto,
  resolving: BoundResolvingApproval | undefined,
  snapshot?: SessionSnapshotDto,
  events: readonly SessionEventDto[] = [],
  hasMoreEvents = false,
): boolean {
  return (
    Boolean(resolving && approval.call_id === resolving.callId) &&
    !isApprovalDifferentFromResolving(approval, resolving, snapshot, events, hasMoreEvents)
  );
}

/** Collects `call_id`s whose resolving entry is still valid for the current turn/events. */
export function collectActiveResolvingIds(
  resolvingApprovals: Readonly<Record<string, BoundResolvingApproval>>,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): Set<string> {
  const active = new Set<string>();
  for (const [cid, rec] of Object.entries(resolvingApprovals)) {
    if (
      !isResolvingSupersededByEvents(rec, events) &&
      !isResolvingSupersededBySnapshot(rec, snapshot, events, hasMoreEvents)
    ) {
      active.add(cid);
    }
  }
  return active;
}

/** Immutably updates `resolvingApprovalsBySession[sessionId]` without churn. */
export function applySessionResolving(
  map: Record<string, Record<string, BoundResolvingApproval>>,
  sessionId: string,
  nextForSession: Record<string, BoundResolvingApproval> | undefined,
): Record<string, Record<string, BoundResolvingApproval>> {
  if (map[sessionId] === nextForSession) return map;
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

/** Records positively proven settled `(call_id, created_at_ms)` keys with bounded memory. */
export function recordSettledApprovalKeys(
  settledBySession: Map<string, Set<string>>,
  sessionId: string,
  keys: readonly string[],
): void {
  if (keys.length === 0) return;
  let set = settledBySession.get(sessionId);
  if (!set) {
    set = new Set<string>();
    settledBySession.set(sessionId, set);
    if (settledBySession.size > 32) {
      const oldestSid = settledBySession.keys().next().value;
      if (oldestSid !== undefined) settledBySession.delete(oldestSid);
    }
  }
  for (const key of keys) {
    set.add(key);
    if (set.size > MAX_SETTLED_INSTANCE_KEYS) {
      const oldest = set.values().next().value;
      if (oldest !== undefined) set.delete(oldest);
    }
  }
}

/** Drops late HTTP approvals whose exact `(call_id, created_at_ms)` was already proven settled. */
export function filterPreviouslySettledApprovals(
  approvals: PendingApprovalDto[],
  settledKeys: ReadonlySet<string> | undefined,
): PendingApprovalDto[] {
  if (!settledKeys || settledKeys.size === 0 || approvals.length === 0) return approvals;
  const filtered = approvals.filter(
    (ap) => !settledKeys.has(approvalInstanceKey(ap.call_id, ap.created_at_ms)),
  );
  return filtered.length === approvals.length ? approvals : filtered;
}

/** Pure display-state pruning of optimistic resolving entries on a live `session_event`. */
export function pruneResolvingForSessionEvent(
  curResolving: Record<string, BoundResolvingApproval> | undefined,
  event: SessionEventDto,
  events: readonly SessionEventDto[] = [],
  snapshot?: SessionSnapshotDto,
  hasMoreEvents = false,
): Record<string, BoundResolvingApproval> | undefined {
  if (!curResolving) return undefined;
  const settledCallId = extractSettledApprovalCallId(event);
  if (
    settledCallId &&
    settledCallId in curResolving &&
    (events.length === 0 || isApprovalSettledAgainstSnapshot(snapshot, events, settledCallId, hasMoreEvents))
  ) {
    const next = { ...curResolving };
    delete next[settledCallId];
    return Object.keys(next).length > 0 ? next : undefined;
  }
  const isLatest = isLatestSessionEvent(event, events, snapshot, hasMoreEvents);
  const evType = event.event_type;
  if (
    isLatest &&
    settledCallId === null &&
    (evType === 'user_message' || evType === 'assistant_message' || isTerminalTurnEndEvent(event))
  ) {
    return undefined;
  }
  if (evType === 'tool_call') {
    const callId = unwrapEventData(event).call_id;
    if (
      typeof callId === 'string' &&
      callId in curResolving &&
      isResolvingSupersededByEvents(curResolving[callId], events)
    ) {
      const next = { ...curResolving };
      delete next[callId];
      return Object.keys(next).length > 0 ? next : undefined;
    }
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

/** Pure display-state pruning of optimistic resolving entries against snapshot / refreshed approvals. */
export function pruneResolvingForSnapshot(
  curResolving: Record<string, BoundResolvingApproval> | undefined,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  opts?: {
    readonly terminalSnapshotOnly?: boolean;
    readonly liveApprovals?: readonly PendingApprovalDto[];
    readonly hasMoreEvents?: boolean;
  },
): Record<string, BoundResolvingApproval> | undefined {
  if (!curResolving) return undefined;
  const hasMoreEvents = opts?.hasMoreEvents ?? false;
  const authoritative = Boolean(snapshot) && !isSnapshotBehindEvents(snapshot, events, hasMoreEvents);
  const liveByCallId = opts?.liveApprovals
    ? new Map(opts.liveApprovals.map((ap) => [ap.call_id, ap]))
    : null;
  let changed = false;
  const nextForSession: Record<string, BoundResolvingApproval> = {};

  for (const [cid, rec] of Object.entries(curResolving)) {
    const liveMatch = liveByCallId?.get(cid);
    const supersededByLive =
      liveMatch !== undefined &&
      isApprovalDifferentFromResolving(liveMatch, rec, snapshot, events, hasMoreEvents);
    let settled =
      supersededByLive ||
      isResolvingSupersededByEvents(rec, events) ||
      isResolvingSupersededBySnapshot(rec, snapshot, events, hasMoreEvents) ||
      isApprovalSettledAgainstSnapshot(snapshot, events, cid, hasMoreEvents);

    if (!settled && authoritative && snapshot) {
      const stillPendingInSnap = snapshot.pending_hitl_calls.includes(cid);
      const stillPendingInLive = liveMatch !== undefined && !supersededByLive;
      const isTerminal =
        snapshot.last_turn_end_reason !== null && snapshot.last_turn_end_reason !== 'awaiting_human';
      if (opts?.terminalSnapshotOnly) {
        if (isTerminal && !stillPendingInSnap && !stillPendingInLive) settled = true;
      } else if (
        (snapshot.last_turn_end_reason !== 'awaiting_human' && !stillPendingInSnap) ||
        (snapshot.pending_hitl_calls.length > 0 && !stillPendingInSnap)
      ) {
        settled = true;
      }
    }
    if (settled) changed = true;
    else nextForSession[cid] = rec;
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
  if (settledCallId && isApprovalSettledAgainstSnapshot(snapshot, events, settledCallId, hasMoreEvents)) {
    const filtered = curApprovals.filter((ap) => ap.call_id !== settledCallId);
    return filtered.length === curApprovals.length ? curApprovals : filtered;
  }
  if (isTerminalTurnEndEvent(event)) {
    const isLatest = isLatestSessionEvent(event, events, snapshot, hasMoreEvents);
    const endTurn = eventTurnNumber(event);
    const filtered = curApprovals.filter((ap) => {
      if (isApprovalSettledAgainstSnapshot(snapshot, events, ap.call_id, hasMoreEvents)) return false;
      if (!isLatest) return true;
      if (endTurn <= 0) return false;
      const latestCall = findLatestToolCallMeta(events, ap.call_id);
      return latestCall !== null && latestCall.turn > endTurn;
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
  const authoritative = Boolean(snapshot) && !isSnapshotBehindEvents(snapshot, events, hasMoreEvents);
  const isTerminal =
    authoritative &&
    snapshot !== undefined &&
    snapshot.last_turn_end_reason !== null &&
    snapshot.last_turn_end_reason !== 'awaiting_human';
  const hasExplicitPendingSet =
    authoritative && snapshot !== undefined && snapshot.pending_hitl_calls.length > 0;

  const filtered = curApprovals.filter((ap) => {
    if (isApprovalSettledAgainstSnapshot(snapshot, events, ap.call_id, hasMoreEvents)) return false;
    if ((isTerminal || hasExplicitPendingSet) && snapshot) {
      return snapshot.pending_hitl_calls.includes(ap.call_id);
    }
    return true;
  });
  return filtered.length === curApprovals.length ? curApprovals : filtered;
}

function collectSettledKeysFromDiff(
  prevApprovals: readonly PendingApprovalDto[] | undefined,
  nextApprovals: readonly PendingApprovalDto[] | undefined,
  prevResolving: Readonly<Record<string, BoundResolvingApproval>> | undefined,
  nextResolving: Readonly<Record<string, BoundResolvingApproval>> | undefined,
  allowApprovalProof: (ap: PendingApprovalDto) => boolean,
): string[] {
  const keys: string[] = [];
  if (prevApprovals && prevApprovals.length > 0) {
    const remaining = new Set(
      (nextApprovals ?? []).map((ap) => approvalInstanceKey(ap.call_id, ap.created_at_ms)),
    );
    for (const ap of prevApprovals) {
      const k = approvalInstanceKey(ap.call_id, ap.created_at_ms);
      if (!remaining.has(k) && allowApprovalProof(ap)) keys.push(k);
    }
  }
  if (prevResolving) {
    for (const [cid, rec] of Object.entries(prevResolving)) {
      if (rec.approvalCreatedAtMs !== undefined && (!nextResolving || !(cid in nextResolving))) {
        keys.push(approvalInstanceKey(rec.callId, rec.approvalCreatedAtMs));
      }
    }
  }
  return keys;
}

/** Combined pure display reconciliation for `session_event` wire frames. */
export function reconcileEventApprovals(
  approvalsBySession: Record<string, PendingApprovalDto[]>,
  resolvingBySession: Record<string, Record<string, BoundResolvingApproval>>,
  sessionId: string,
  event: SessionEventDto,
  events: readonly SessionEventDto[],
  snapshot?: SessionSnapshotDto,
  hasMoreEvents = false,
) {
  const prevApprovals = approvalsBySession[sessionId];
  const prevResolving = resolvingBySession[sessionId];
  const nextApprovals = pruneApprovalsForSessionEvent(prevApprovals, event, events, snapshot, hasMoreEvents);
  const nextResolving = pruneResolvingForSessionEvent(prevResolving, event, events, snapshot, hasMoreEvents);
  return {
    approvalsBySession: applySessionApprovals(approvalsBySession, sessionId, nextApprovals),
    resolvingApprovalsBySession: applySessionResolving(resolvingBySession, sessionId, nextResolving),
    settledInstanceKeys: collectSettledKeysFromDiff(
      prevApprovals, nextApprovals, prevResolving, nextResolving, () => true,
    ),
  };
}

/** Combined pure display reconciliation for `projection` and `hydrateSession`. */
export function reconcileSnapshotApprovals(
  approvalsBySession: Record<string, PendingApprovalDto[]>,
  resolvingBySession: Record<string, Record<string, BoundResolvingApproval>>,
  sessionId: string,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
) {
  const prevApprovals = approvalsBySession[sessionId];
  const prevResolving = resolvingBySession[sessionId];
  const nextApprovals = pruneApprovalsForSnapshot(prevApprovals, snapshot, events, hasMoreEvents);
  const nextResolving = pruneResolvingForSnapshot(prevResolving, snapshot, events, { hasMoreEvents });
  return {
    approvalsBySession: applySessionApprovals(approvalsBySession, sessionId, nextApprovals),
    resolvingApprovalsBySession: applySessionResolving(resolvingBySession, sessionId, nextResolving),
    settledInstanceKeys: collectSettledKeysFromDiff(
      prevApprovals,
      nextApprovals,
      prevResolving,
      nextResolving,
      (ap) =>
        isApprovalSettledAgainstSnapshot(snapshot, events, ap.call_id, hasMoreEvents) ||
        findLatestToolCallMeta(events, ap.call_id) !== null,
    ),
  };
}

/** Combined pure display reconciliation for `setApprovals` HTTP refresh payloads. */
export function reconcileSetApprovals(
  approvalsBySession: Record<string, PendingApprovalDto[]>,
  resolvingBySession: Record<string, Record<string, BoundResolvingApproval>>,
  sessionId: string,
  incomingApprovals: PendingApprovalDto[],
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents: boolean,
  settledKeys: ReadonlySet<string> | undefined,
) {
  const filteredApprovals = filterPreviouslySettledApprovals(incomingApprovals, settledKeys);
  const prevResolving = resolvingBySession[sessionId];
  const nextResolving = pruneResolvingForSnapshot(prevResolving, snapshot, events, {
    terminalSnapshotOnly: true,
    liveApprovals: filteredApprovals,
    hasMoreEvents,
  });
  return {
    approvals: filteredApprovals,
    approvalsBySession: { ...approvalsBySession, [sessionId]: filteredApprovals },
    resolvingApprovalsBySession: applySessionResolving(resolvingBySession, sessionId, nextResolving),
    settledInstanceKeys: collectSettledKeysFromDiff(
      undefined, undefined, prevResolving, nextResolving, () => false,
    ),
  };
}
