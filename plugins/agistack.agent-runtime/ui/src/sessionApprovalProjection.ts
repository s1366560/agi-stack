import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';

import { unwrapEventData, type ResolvingApproval } from './sessionStreamHelpers';

const HITL_PAUSE_CODES = new Set(['AWAITING_HUMAN', 'APPROVAL_REQUIRED']);
const MAX_SETTLED_INSTANCE_KEYS = 64;
const MAX_SETTLED_SESSIONS = 32;

export interface ResolvingInstanceBinding {
  readonly approvalCreatedAtMs?: number;
  readonly approvalKind?: string;
  readonly approvalRawArguments?: string;
  readonly approvalReason?: string;
  readonly approvalTurn?: number;
  readonly approvalToolCallSeq?: number;
  readonly boundWatermarkSeq?: number;
  readonly boundSnapshotEventCount?: number;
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
  readonly settledSeq: number;
  readonly awaitingHumanAfterSettlement: boolean;
}

function jsonValuesEqual(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (!a || !b || typeof a !== 'object' || typeof b !== 'object') return false;
  if (Array.isArray(a) || Array.isArray(b)) {
    return Array.isArray(a) && Array.isArray(b) && a.length === b.length && a.every((v, i) => jsonValuesEqual(v, b[i]));
  }
  const aObj = a as Record<string, unknown>;
  const bObj = b as Record<string, unknown>;
  const aKeys = Object.keys(aObj);
  if (aKeys.length !== Object.keys(bObj).length) return false;
  return aKeys.every((k) => Object.prototype.hasOwnProperty.call(bObj, k) && jsonValuesEqual(aObj[k], bObj[k]));
}

export function areRawArgumentsEquivalent(a: string, b: string): boolean {
  if (a === b) return true;
  const ta = a.trim();
  const tb = b.trim();
  if (ta === tb) return true;
  try {
    return jsonValuesEqual(JSON.parse(ta), JSON.parse(tb));
  } catch {
    return false;
  }
}

function doesToolCallMatchPayload(call: ToolCallMeta | null, toolName: string | undefined, rawArgs: string | undefined): boolean {
  if (!call) return false;
  if (call.name && toolName && call.name !== toolName) return false;
  if (call.rawArguments && rawArgs && !areRawArgumentsEquivalent(call.rawArguments, rawArgs)) return false;
  return true;
}

function eventTurnNumber(event: SessionEventDto): number {
  const turn = unwrapEventData(event).turn;
  return typeof turn === 'number' && Number.isFinite(turn) ? turn : 0;
}

function isZeroBasedHistory(events: readonly SessionEventDto[], hasMoreEvents: boolean): boolean {
  return hasMoreEvents || events.length === 0 || events[0].seq === 0;
}

function isTerminalSnapshot(snapshot: SessionSnapshotDto | undefined): boolean {
  return snapshot !== undefined && snapshot.last_turn_end_reason !== null && snapshot.last_turn_end_reason !== 'awaiting_human';
}

export function approvalInstanceKey(callId: string, createdAtMs: number): string {
  return `${callId}@${createdAtMs}`;
}

export function isAwaitingHumanTurnEndEvent(event: SessionEventDto): boolean {
  return (event.event_type === 'turn_end' || event.event_type === 'turn_ended') && String(unwrapEventData(event).reason ?? '').toLowerCase() === 'awaiting_human';
}

export function isTerminalTurnEndEvent(event: SessionEventDto): boolean {
  return (event.event_type === 'turn_end' || event.event_type === 'turn_ended') && String(unwrapEventData(event).reason ?? '').toLowerCase() !== 'awaiting_human';
}

export function isEventSliceContiguous(events: readonly SessionEventDto[]): boolean {
  for (let i = 1; i < events.length; i += 1) {
    if (events[i].seq !== events[i - 1].seq + 1) return false;
  }
  return true;
}

export function extractSettledApprovalCallId(event: SessionEventDto): string | null {
  const data = unwrapEventData(event);
  if (event.event_type === 'tool_result') {
    const callId = typeof data.call_id === 'string' && data.call_id ? data.call_id : null;
    if (!callId) return null;
    const err = data.error;
    const code = err && typeof err === 'object' && typeof (err as { code?: unknown }).code === 'string' ? (err as { code: string }).code : null;
    return code && HITL_PAUSE_CODES.has(code) ? null : callId;
  }
  if (event.event_type === 'user_message') {
    const src = data.source as { kind?: unknown; producer?: unknown } | undefined;
    if (src?.kind === 'injected' && typeof src.producer === 'string' && src.producer.startsWith('hitl_resolution|')) {
      const parts = src.producer.split('|');
      return parts.length >= 3 && parts[2] ? parts[2] : null;
    }
  }
  return null;
}

export function findLatestToolCallMeta(events: readonly SessionEventDto[], callId: string): ToolCallMeta | null {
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

export function isEventStrictlyAfterSnapshot(
  ev: SessionEventDto,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  if (!snapshot) return true;
  if (eventTurnNumber(ev) > snapshot.current_turn) return true;
  if (isZeroBasedHistory(events, hasMoreEvents)) return ev.seq >= snapshot.event_count;
  if (ev.seq > snapshot.event_count) return true;
  // Cold WS-only 0-based tail before hydrateSession sets hasMoreEvents (e.g., [seq 50] with event_count: 50).
  if (ev.seq === snapshot.event_count && events.length > 0 && events[0].seq > 1) {
    const settledId = extractSettledApprovalCallId(ev);
    if (settledId && snapshot.pending_hitl_calls.includes(settledId)) return true;
    if (snapshot.last_turn_end_reason === 'awaiting_human' && isTerminalTurnEndEvent(ev)) return true;
  }
  return false;
}

export function isSnapshotBehindEvents(snapshot: SessionSnapshotDto | undefined, events: readonly SessionEventDto[], hasMoreEvents = false): boolean {
  if (!snapshot) return true;
  if (events.length > snapshot.event_count) return true;
  return events.some((ev) => isEventStrictlyAfterSnapshot(ev, snapshot, events, hasMoreEvents));
}

export function isSnapshotAheadOfEvents(snapshot: SessionSnapshotDto | undefined, events: readonly SessionEventDto[], hasMoreEvents = false): boolean {
  if (!snapshot || isSnapshotBehindEvents(snapshot, events, hasMoreEvents)) return false;
  if (events.length === 0) return snapshot.event_count > 0;
  let maxTurn = 0;
  for (const ev of events) {
    const turn = eventTurnNumber(ev);
    if (turn > maxTurn) maxTurn = turn;
  }
  if (maxTurn > 0 && snapshot.current_turn > maxTurn) return true;
  const lastSeq = events[events.length - 1].seq;
  const coveredCount = isZeroBasedHistory(events, hasMoreEvents) ? lastSeq + 1 : Math.max(lastSeq, events.length);
  return snapshot.event_count > coveredCount;
}

export function hasCompleteEventCoverageToSnapshot(snapshot: SessionSnapshotDto | undefined, events: readonly SessionEventDto[], hasMoreEvents = false): boolean {
  return Boolean(snapshot && events.length > 0 && !isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents) && isEventSliceContiguous(events));
}

export function isLatestSessionEvent(event: SessionEventDto, events: readonly SessionEventDto[], snapshot?: SessionSnapshotDto, hasMoreEvents = false): boolean {
  return (events.length === 0 || event.seq >= events[events.length - 1].seq) && !isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents);
}

function evaluateEventSettlement(
  events: readonly SessionEventDto[],
  callId: string,
  initialSeenCall = false,
): EventSettlementProof {
  let seenCall = initialSeenCall;
  let settled = false;
  let settledTurn = 0;
  let settledSeq = -1;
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
        settledSeq = -1;
        gapSinceSettled = false;
        awaitingHumanAfterSettlement = false;
      }
    } else if (extractSettledApprovalCallId(ev) === callId) {
      settled = true;
      settledTurn = eventTurnNumber(ev);
      settledSeq = ev.seq;
      gapSinceSettled = false;
      awaitingHumanAfterSettlement = false;
    } else if (isAwaitingHumanTurnEndEvent(ev)) {
      if (settled) {
        awaitingHumanAfterSettlement = true;
        if (gapSinceSettled) {
          settled = false;
          settledTurn = 0;
          settledSeq = -1;
        }
      }
    } else if (seenCall && isTerminalTurnEndEvent(ev)) {
      settled = true;
      settledTurn = eventTurnNumber(ev);
      settledSeq = ev.seq;
      gapSinceSettled = false;
      awaitingHumanAfterSettlement = false;
    }
  }
  return { settled, settledTurn, settledSeq, awaitingHumanAfterSettlement };
}

export function isApprovalSettledInEvents(events: readonly SessionEventDto[], callId: string): boolean {
  return evaluateEventSettlement(events, callId, false).settled;
}

function resolveSettlementProof(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  callId: string,
  hasMoreEvents = false,
): EventSettlementProof | null {
  if (snapshot && snapshot.pending_hitl_calls.includes(callId)) {
    const postEvents = events.filter((ev) => isEventStrictlyAfterSnapshot(ev, snapshot, events, hasMoreEvents));
    if (postEvents.length > 0) {
      const postProof = evaluateEventSettlement(postEvents, callId, true);
      return postProof.settled ? postProof : null;
    }
    if (!hasCompleteEventCoverageToSnapshot(snapshot, events, hasMoreEvents)) return null;
    const proof = evaluateEventSettlement(events, callId, false);
    if (!proof.settled || proof.awaitingHumanAfterSettlement) return null;
    if (proof.settledTurn > 0 && snapshot.current_turn > 0 && proof.settledTurn < snapshot.current_turn) return null;
    return proof;
  }
  const proof = evaluateEventSettlement(events, callId, false);
  if (!proof.settled) return null;
  if (
    snapshot &&
    !isTerminalSnapshot(snapshot) &&
    isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents) &&
    proof.settledTurn > 0 &&
    snapshot.current_turn > proof.settledTurn
  ) {
    return null;
  }
  return proof;
}

export function isApprovalSettledAgainstSnapshot(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  callId: string,
  hasMoreEvents = false,
): boolean {
  return resolveSettlementProof(snapshot, events, callId, hasMoreEvents) !== null;
}

function isResolvingSettledAgainstSnapshot(
  rec: BoundResolvingApproval,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  const proof = resolveSettlementProof(snapshot, events, rec.callId, hasMoreEvents);
  if (!proof) return false;
  if (rec.approvalToolCallSeq === undefined) {
    if (rec.atLastEventSeq !== undefined) {
      if (proof.settledSeq <= rec.atLastEventSeq) return false;
    } else if (isEventSliceContiguous(events)) {
      const latestCall = findLatestToolCallMeta(events, rec.callId);
      if (latestCall !== null && !doesToolCallMatchPayload(latestCall, rec.toolName, rec.approvalRawArguments)) return false;
    }
  }
  return true;
}

function isResolvingCoveredByTerminalSnapshot(rec: BoundResolvingApproval, snapshot: SessionSnapshotDto | undefined): boolean {
  if (!snapshot) return false;
  if (rec.approvalToolCallSeq !== undefined) return true;
  return rec.boundSnapshotEventCount !== undefined && snapshot.event_count > rec.boundSnapshotEventCount;
}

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
  const snapIsCurrent = Boolean(snapshot && !isSnapshotBehindEvents(snapshot, events, hasMoreEvents));
  const effectiveSnapTurn = snapIsCurrent && snapshot && snapshot.current_turn > 0 ? snapshot.current_turn : undefined;
  const approvalTurn =
    effectiveSnapTurn !== undefined && turnFromCall !== undefined
      ? Math.max(effectiveSnapTurn, turnFromCall)
      : (effectiveSnapTurn ?? turnFromCall);
  const effectiveToolName = matchedApproval?.tool_name ?? toolName;
  const callTurnMatches =
    latestCall !== null &&
    (latestCall.turn === 0 ? approvalTurn === undefined : approvalTurn === undefined || latestCall.turn >= approvalTurn);
  const callPayloadMatches = doesToolCallMatchPayload(latestCall, effectiveToolName, matchedApproval?.raw_arguments);
  const approvalToolCallSeq =
    latestCall && callTurnMatches && callPayloadMatches && !isApprovalSettledInEvents(events, callId) ? latestCall.seq : undefined;
  const snapConfirmsPending = Boolean(snapIsCurrent && snapshot && snapshot.pending_hitl_calls.includes(callId) && snapshot.event_count > 0);
  const zeroBasedWatermark = hasMoreEvents || events.length === 0 || events[0].seq === 0 || events[0].seq > 1;
  const boundWatermarkSeq = snapConfirmsPending && snapshot ? (zeroBasedWatermark ? snapshot.event_count - 1 : snapshot.event_count) : undefined;
  return {
    callId,
    toolName: effectiveToolName,
    decision,
    text,
    startedAtMs: startedAtMs ?? Date.now(),
    approvalCreatedAtMs: matchedApproval?.created_at_ms,
    approvalKind: matchedApproval?.kind,
    approvalRawArguments: matchedApproval?.raw_arguments,
    approvalReason: matchedApproval?.reason,
    approvalTurn,
    approvalToolCallSeq,
    boundWatermarkSeq,
    boundSnapshotEventCount: snapConfirmsPending && snapshot ? snapshot.event_count : undefined,
    atLastEventSeq: events.length > 0 ? events[events.length - 1].seq : undefined,
  };
}

export function isResolvingSupersededByEvents(resolving: BoundResolvingApproval, events: readonly SessionEventDto[]): boolean {
  const latestCall = findLatestToolCallMeta(events, resolving.callId);
  if (!latestCall) return false;
  if (resolving.approvalToolCallSeq !== undefined) {
    if (latestCall.seq > resolving.approvalToolCallSeq) return true;
  } else if (resolving.boundWatermarkSeq !== undefined && latestCall.seq > resolving.boundWatermarkSeq) {
    return true;
  }
  if (resolving.approvalTurn !== undefined && latestCall.turn > 0 && latestCall.turn > resolving.approvalTurn) return true;
  if (resolving.approvalToolCallSeq === undefined) {
    const isNewerThanSubmit = resolving.atLastEventSeq === undefined || latestCall.seq > resolving.atLastEventSeq;
    const matchesBoundScope =
      isNewerThanSubmit && ((resolving.approvalTurn !== undefined && latestCall.turn === resolving.approvalTurn) || latestCall.turn === 0);
    if (matchesBoundScope && !doesToolCallMatchPayload(latestCall, resolving.toolName, resolving.approvalRawArguments)) {
      return true;
    }
  }
  return false;
}

export function isResolvingSupersededBySnapshot(
  resolving: BoundResolvingApproval,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  return Boolean(
    snapshot &&
      !isSnapshotBehindEvents(snapshot, events, hasMoreEvents) &&
      resolving.approvalTurn !== undefined &&
      snapshot.current_turn > resolving.approvalTurn,
  );
}

/** True when `approval` does not match `resolving`'s bound instance (used for display matching). */
export function isApprovalDifferentFromResolving(
  approval: PendingApprovalDto,
  resolving: BoundResolvingApproval | undefined,
  snapshot?: SessionSnapshotDto,
  events: readonly SessionEventDto[] = [],
  hasMoreEvents = false,
): boolean {
  if (!resolving || approval.call_id !== resolving.callId) return false;
  if (resolving.approvalCreatedAtMs !== undefined && approval.created_at_ms !== resolving.approvalCreatedAtMs) return true;
  if (resolving.approvalKind !== undefined && approval.kind !== resolving.approvalKind) return true;
  if (resolving.toolName && approval.tool_name && approval.tool_name !== resolving.toolName) return true;
  if (resolving.approvalRawArguments && approval.raw_arguments && !areRawArgumentsEquivalent(approval.raw_arguments, resolving.approvalRawArguments)) {
    return true;
  }
  if (resolving.approvalReason !== undefined && approval.reason !== resolving.approvalReason) return true;
  return isResolvingSupersededByEvents(resolving, events) || isResolvingSupersededBySnapshot(resolving, snapshot, events, hasMoreEvents);
}

/**
 * Directional supersession check: true ONLY when `approval` is genuinely newer than `resolving`
 * (never when a stale HTTP refresh returns an older `created_at_ms < resolving.approvalCreatedAtMs`).
 */
export function isApprovalNewerThanResolving(
  approval: PendingApprovalDto,
  resolving: BoundResolvingApproval | undefined,
  snapshot?: SessionSnapshotDto,
  events: readonly SessionEventDto[] = [],
  hasMoreEvents = false,
): boolean {
  if (!resolving || approval.call_id !== resolving.callId) return false;
  if (resolving.approvalCreatedAtMs !== undefined) {
    if (approval.created_at_ms < resolving.approvalCreatedAtMs) return false;
    if (approval.created_at_ms > resolving.approvalCreatedAtMs) return true;
  }
  return isApprovalDifferentFromResolving(approval, resolving, snapshot, events, hasMoreEvents);
}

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

export function filterActiveResolvingApprovals(
  resolvingApprovals: Readonly<Record<string, BoundResolvingApproval>>,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): Readonly<Record<string, BoundResolvingApproval>> {
  let changed = false;
  const filtered: Record<string, BoundResolvingApproval> = {};
  for (const [cid, rec] of Object.entries(resolvingApprovals)) {
    if (isResolvingSupersededByEvents(rec, events) || isResolvingSupersededBySnapshot(rec, snapshot, events, hasMoreEvents)) {
      changed = true;
    } else {
      filtered[cid] = rec;
    }
  }
  return changed ? filtered : resolvingApprovals;
}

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

export function applySessionApprovals(
  map: Record<string, PendingApprovalDto[]>,
  sessionId: string,
  nextApprovals: PendingApprovalDto[] | undefined,
): Record<string, PendingApprovalDto[]> {
  return map[sessionId] === nextApprovals ? map : { ...map, [sessionId]: nextApprovals ?? [] };
}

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
    if (settledBySession.size > MAX_SETTLED_SESSIONS) {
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

export function filterPreviouslySettledApprovals(
  approvals: PendingApprovalDto[],
  settledKeys: ReadonlySet<string> | undefined,
  prevResolving?: Readonly<Record<string, BoundResolvingApproval>>,
): PendingApprovalDto[] {
  if (approvals.length === 0) return approvals;
  const filtered = approvals.filter((ap) => {
    if (settledKeys && settledKeys.has(approvalInstanceKey(ap.call_id, ap.created_at_ms))) return false;
    const active = prevResolving?.[ap.call_id];
    return !(active?.approvalCreatedAtMs !== undefined && ap.created_at_ms < active.approvalCreatedAtMs);
  });
  return filtered.length === approvals.length ? approvals : filtered;
}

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
    (events.length === 0 || isResolvingSettledAgainstSnapshot(curResolving[settledCallId], snapshot, events, hasMoreEvents))
  ) {
    const next = { ...curResolving };
    delete next[settledCallId];
    return Object.keys(next).length > 0 ? next : undefined;
  }
  const evType = event.event_type;
  if (
    isLatestSessionEvent(event, events, snapshot, hasMoreEvents) &&
    settledCallId === null &&
    (evType === 'user_message' || evType === 'assistant_message' || isTerminalTurnEndEvent(event))
  ) {
    return undefined;
  }
  if (evType === 'tool_call') {
    const callId = unwrapEventData(event).call_id;
    if (typeof callId === 'string' && callId in curResolving && isResolvingSupersededByEvents(curResolving[callId], events)) {
      const next = { ...curResolving };
      delete next[callId];
      return Object.keys(next).length > 0 ? next : undefined;
    }
  }
  return curResolving;
}

export function authoritativeSnapshot(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): SessionSnapshotDto | undefined {
  return isSnapshotBehindEvents(snapshot, events, hasMoreEvents) ? undefined : snapshot;
}

export function pruneResolvingForSnapshot(
  curResolving: Record<string, BoundResolvingApproval> | undefined,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  opts?: { readonly terminalSnapshotOnly?: boolean; readonly liveApprovals?: readonly PendingApprovalDto[]; readonly hasMoreEvents?: boolean },
): Record<string, BoundResolvingApproval> | undefined {
  if (!curResolving) return undefined;
  const hasMoreEvents = opts?.hasMoreEvents ?? false;
  const authoritative = Boolean(snapshot) && !isSnapshotBehindEvents(snapshot, events, hasMoreEvents);
  const liveByCallId = opts?.liveApprovals ? new Map(opts.liveApprovals.map((ap) => [ap.call_id, ap])) : null;
  let changed = false;
  const nextForSession: Record<string, BoundResolvingApproval> = {};

  for (const [cid, rec] of Object.entries(curResolving)) {
    const liveMatch = liveByCallId?.get(cid);
    const supersededByLive = liveMatch !== undefined && isApprovalNewerThanResolving(liveMatch, rec, snapshot, events, hasMoreEvents);
    let settled =
      supersededByLive ||
      isResolvingSupersededByEvents(rec, events) ||
      isResolvingSupersededBySnapshot(rec, snapshot, events, hasMoreEvents) ||
      isResolvingSettledAgainstSnapshot(rec, snapshot, events, hasMoreEvents);
    if (!settled && authoritative && snapshot) {
      const stillPendingInSnap = snapshot.pending_hitl_calls.includes(cid);
      const stillPendingInLive = liveMatch !== undefined && !supersededByLive;
      if (opts?.terminalSnapshotOnly) {
        if (isTerminalSnapshot(snapshot) && !stillPendingInSnap && !stillPendingInLive) settled = true;
      } else if ((snapshot.last_turn_end_reason !== 'awaiting_human' && !stillPendingInSnap) || (snapshot.pending_hitl_calls.length > 0 && !stillPendingInSnap)) {
        settled = true;
      }
    }
    if (settled) changed = true;
    else nextForSession[cid] = rec;
  }
  if (!changed) return curResolving;
  return Object.keys(nextForSession).length > 0 ? nextForSession : undefined;
}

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

export function pruneApprovalsForSnapshot(
  curApprovals: PendingApprovalDto[] | undefined,
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): PendingApprovalDto[] | undefined {
  if (!curApprovals || curApprovals.length === 0) return curApprovals;
  const authoritative = Boolean(snapshot) && !isSnapshotBehindEvents(snapshot, events, hasMoreEvents);
  const terminal = authoritative && isTerminalSnapshot(snapshot);
  const hasExplicitPendingSet = authoritative && snapshot !== undefined && snapshot.pending_hitl_calls.length > 0;
  const filtered = curApprovals.filter((ap) => {
    if (isApprovalSettledAgainstSnapshot(snapshot, events, ap.call_id, hasMoreEvents)) return false;
    if ((terminal || hasExplicitPendingSet) && snapshot) return snapshot.pending_hitl_calls.includes(ap.call_id);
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
  allowResolvingProof: (rec: BoundResolvingApproval) => boolean,
): string[] {
  const keys: string[] = [];
  if (prevApprovals && prevApprovals.length > 0) {
    const remaining = new Set((nextApprovals ?? []).map((ap) => approvalInstanceKey(ap.call_id, ap.created_at_ms)));
    for (const ap of prevApprovals) {
      const k = approvalInstanceKey(ap.call_id, ap.created_at_ms);
      if (!remaining.has(k) && allowApprovalProof(ap)) keys.push(k);
    }
  }
  if (prevResolving) {
    for (const [cid, rec] of Object.entries(prevResolving)) {
      if (rec.approvalCreatedAtMs !== undefined && (!nextResolving || !(cid in nextResolving)) && allowResolvingProof(rec)) {
        keys.push(approvalInstanceKey(rec.callId, rec.approvalCreatedAtMs));
      }
    }
  }
  return keys;
}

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
  const settledCallId = extractSettledApprovalCallId(event);
  const isLatestTerminal = isTerminalTurnEndEvent(event) && isLatestSessionEvent(event, events, snapshot, hasMoreEvents);
  const contiguous = isEventSliceContiguous(events);
  return {
    approvalsBySession: applySessionApprovals(approvalsBySession, sessionId, nextApprovals),
    resolvingApprovalsBySession: applySessionResolving(resolvingBySession, sessionId, nextResolving),
    settledInstanceKeys: collectSettledKeysFromDiff(
      prevApprovals, nextApprovals, prevResolving, nextResolving,
      (ap) => {
        if (!(settledCallId === ap.call_id || isLatestTerminal) || !isApprovalSettledAgainstSnapshot(snapshot, events, ap.call_id, hasMoreEvents)) {
          return false;
        }
        const latestCall = findLatestToolCallMeta(events, ap.call_id);
        return !contiguous || latestCall === null || doesToolCallMatchPayload(latestCall, ap.tool_name, ap.raw_arguments);
      },
      (rec) => (settledCallId === rec.callId || isLatestTerminal) && isResolvingSettledAgainstSnapshot(rec, snapshot, events, hasMoreEvents),
    ),
  };
}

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
  const snapAhead = isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents);
  const terminal = Boolean(snapshot) && !isSnapshotBehindEvents(snapshot, events, hasMoreEvents) && isTerminalSnapshot(snapshot);
  return {
    approvalsBySession: applySessionApprovals(approvalsBySession, sessionId, nextApprovals),
    resolvingApprovalsBySession: applySessionResolving(resolvingBySession, sessionId, nextResolving),
    settledInstanceKeys: collectSettledKeysFromDiff(
      prevApprovals, nextApprovals, prevResolving, nextResolving,
      (ap) =>
        doesToolCallMatchPayload(findLatestToolCallMeta(events, ap.call_id), ap.tool_name, ap.raw_arguments) &&
        ((!snapAhead && isApprovalSettledAgainstSnapshot(snapshot, events, ap.call_id, hasMoreEvents)) ||
          (terminal && snapshot !== undefined && !snapshot.pending_hitl_calls.includes(ap.call_id))),
      (rec) =>
        (!snapAhead && isResolvingSettledAgainstSnapshot(rec, snapshot, events, hasMoreEvents)) ||
        (terminal && snapshot !== undefined && !snapshot.pending_hitl_calls.includes(rec.callId) && isResolvingCoveredByTerminalSnapshot(rec, snapshot)),
    ),
  };
}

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
  const prevResolving = resolvingBySession[sessionId];
  const filteredApprovals = filterPreviouslySettledApprovals(incomingApprovals, settledKeys, prevResolving);
  const nextResolving = pruneResolvingForSnapshot(prevResolving, snapshot, events, {
    terminalSnapshotOnly: true,
    liveApprovals: filteredApprovals,
    hasMoreEvents,
  });
  const liveByCallId = new Map(filteredApprovals.map((ap) => [ap.call_id, ap]));
  const snapAhead = isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents);
  const terminal = Boolean(snapshot) && !isSnapshotBehindEvents(snapshot, events, hasMoreEvents) && isTerminalSnapshot(snapshot);
  return {
    approvals: filteredApprovals,
    approvalsBySession: { ...approvalsBySession, [sessionId]: filteredApprovals },
    resolvingApprovalsBySession: applySessionResolving(resolvingBySession, sessionId, nextResolving),
    settledInstanceKeys: collectSettledKeysFromDiff(
      undefined, undefined, prevResolving, nextResolving,
      () => false,
      (rec) => {
        const live = liveByCallId.get(rec.callId);
        return (
          (live !== undefined && isApprovalNewerThanResolving(live, rec, snapshot, events, hasMoreEvents)) ||
          (!snapAhead && live === undefined && isResolvingSettledAgainstSnapshot(rec, snapshot, events, hasMoreEvents)) ||
          (terminal && snapshot !== undefined && !snapshot.pending_hitl_calls.includes(rec.callId) && live === undefined && isResolvingCoveredByTerminalSnapshot(rec, snapshot))
        );
      },
    ),
  };
}
