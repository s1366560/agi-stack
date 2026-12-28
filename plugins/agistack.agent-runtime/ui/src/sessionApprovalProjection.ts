import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';
import type { ToolCardDto } from '@agistack/plugin-contracts/generated/ToolCardDto';

import { unwrapEventData } from './sessionStreamHelpers';
import type { TimelineBodyItem, TimelineToolItem, TimelineTurn } from './timeline/timelineExtractors';

const HITL_PAUSE_CODES = new Set(['AWAITING_HUMAN', 'APPROVAL_REQUIRED']);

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
  return hasMoreEvents || events.length === 0 || events[0].seq === 0;
}

export function isTerminalSnapshot(snapshot: SessionSnapshotDto | undefined): boolean {
  return (
    snapshot !== undefined &&
    snapshot.last_turn_end_reason !== null &&
    snapshot.last_turn_end_reason !== 'awaiting_human'
  );
}

export function isAwaitingHumanTurnEndEvent(event: SessionEventDto): boolean {
  return (
    (event.event_type === 'turn_end' || event.event_type === 'turn_ended') &&
    String(unwrapEventData(event).reason ?? '').toLowerCase() === 'awaiting_human'
  );
}

export function isTerminalTurnEndEvent(event: SessionEventDto): boolean {
  return (
    (event.event_type === 'turn_end' || event.event_type === 'turn_ended') &&
    String(unwrapEventData(event).reason ?? '').toLowerCase() !== 'awaiting_human'
  );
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
    const code =
      err && typeof err === 'object' && typeof (err as { code?: unknown }).code === 'string'
        ? (err as { code: string }).code
        : null;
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

export function isSnapshotBehindEvents(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  if (!snapshot) return true;
  if (events.length > snapshot.event_count) return true;
  return events.some((ev) => isEventStrictlyAfterSnapshot(ev, snapshot, events, hasMoreEvents));
}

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
  const coveredCount =
    isZeroBasedHistory(events, hasMoreEvents) || events[0].seq > 1
      ? lastSeq + 1
      : Math.max(lastSeq, events.length);
  return snapshot.event_count > coveredCount;
}

export function hasCompleteEventCoverageToSnapshot(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  return Boolean(
    snapshot &&
      events.length > 0 &&
      !isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents) &&
      isEventSliceContiguous(events),
  );
}

export function isLatestSessionEvent(
  event: SessionEventDto,
  events: readonly SessionEventDto[],
  snapshot?: SessionSnapshotDto,
  hasMoreEvents = false,
): boolean {
  return (
    (events.length === 0 || event.seq >= events[events.length - 1].seq) &&
    !isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents)
  );
}

export function authoritativeSnapshot(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): SessionSnapshotDto | undefined {
  return isSnapshotBehindEvents(snapshot, events, hasMoreEvents) ? undefined : snapshot;
}

function evaluateEventSettlement(
  events: readonly SessionEventDto[],
  callId: string,
  initialSeenCall = false,
  turnBoundaryAfterTurn = 0,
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
    } else if (
      seenCall &&
      ev.event_type === 'turn_start' &&
      turnBoundaryAfterTurn > 0 &&
      eventTurnNumber(ev) > turnBoundaryAfterTurn
    ) {
      // Mirrors Rust SessionProjection (builtin.rs): TurnStart clears prior turn's pending_hitl_calls.
      settled = true;
      settledTurn = eventTurnNumber(ev);
      gapSinceSettled = false;
      awaitingHumanAfterSettlement = false;
    }
  }
  return { settled, settledTurn, awaitingHumanAfterSettlement };
}

/**
 * Pure read-only predicate for display-only `unresolvedHitlCalls` filtering.
 * Retains pending state on discontinuous/gapped/incomplete caches rather than guessing.
 */
export function isApprovalSettledAgainstSnapshot(
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  callId: string,
  hasMoreEvents = false,
): boolean {
  if (snapshot && snapshot.pending_hitl_calls.includes(callId)) {
    const postEvents = events.filter((ev) => isEventStrictlyAfterSnapshot(ev, snapshot, events, hasMoreEvents));
    if (postEvents.length > 0) {
      return evaluateEventSettlement(postEvents, callId, true, snapshot.current_turn).settled;
    }
    if (!hasCompleteEventCoverageToSnapshot(snapshot, events, hasMoreEvents)) return false;
    const proof = evaluateEventSettlement(events, callId, false);
    if (!proof.settled || proof.awaitingHumanAfterSettlement) return false;
    return !(proof.settledTurn > 0 && snapshot.current_turn > 0 && proof.settledTurn < snapshot.current_turn);
  }
  const proof = evaluateEventSettlement(events, callId, false);
  if (!proof.settled) return false;
  if (
    snapshot &&
    !isTerminalSnapshot(snapshot) &&
    isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents) &&
    proof.settledTurn > 0 &&
    snapshot.current_turn > proof.settledTurn
  ) {
    return false;
  }
  return true;
}

/**
 * Pure display check: true ONLY when `snapshot` represents trusted forward terminal progress
 * strictly ahead of contiguous cached `events` for `turnNum` (never triggered by pagination,
 * duplicate events, historical backfill, cold empty caches, or discontinuous/gapped caches).
 */
export function isTrustedTerminalSnapshotForTurn(
  snapshot: SessionSnapshotDto | undefined,
  turnNum: number,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  if (!snapshot || !isTerminalSnapshot(snapshot)) return false;
  if (snapshot.pending_hitl_calls.length > 0) return false;
  if (snapshot.current_turn < turnNum) return false;
  if (events.length === 0 || !isEventSliceContiguous(events)) return false;
  return isSnapshotAheadOfEvents(snapshot, events, hasMoreEvents);
}

function terminalTurnStatusFromReason(reason: string): 'completed' | 'stopped' | 'failed' {
  const normalized = reason.toLowerCase();
  if (normalized === 'aborted' || normalized === 'cancelled' || normalized === 'max_steps') {
    return 'stopped';
  }
  if (normalized === 'error' || normalized === 'refusal') {
    return 'failed';
  }
  return 'completed';
}

/**
 * Reconciles a stale trailing `awaiting_human` display turn when an authoritative forward
 * terminal snapshot has already closed that turn without mutating assembler caches or
 * ever altering `turn.uncertainTool` (`TOOL_OUTCOME_UNKNOWN`) or forging tool success.
 */
export function reconcileDisplayTimelineTurns(
  turns: TimelineTurn[],
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
  hasActiveOverlay = false,
): TimelineTurn[] {
  if (turns.length === 0 || hasActiveOverlay || !snapshot || !snapshot.last_turn_end_reason) {
    return turns;
  }
  const lastTurn = turns[turns.length - 1];
  if (lastTurn.status !== 'awaiting_human' || lastTurn.uncertainTool) {
    return turns;
  }
  if (!isTrustedTerminalSnapshotForTurn(snapshot, lastTurn.turn, events, hasMoreEvents)) {
    return turns;
  }
  const sameTurn = snapshot.current_turn === lastTurn.turn;
  const nextStatus = sameTurn
    ? terminalTurnStatusFromReason(snapshot.last_turn_end_reason)
    : 'stopped';
  const cardsByKey = new Map<string, ToolCardDto>();
  for (const card of snapshot.tool_cards) {
    if (card.turn === lastTurn.turn) {
      cardsByKey.set(`${card.turn}:${card.step}:${card.call_id}`, card);
    }
  }
  const nextItems: TimelineBodyItem[] = lastTurn.items.map((item) => {
    if (item.kind !== 'process_group') return item;
    let groupChanged = false;
    const updatedByOriginal = new Map<TimelineToolItem, TimelineToolItem>();
    const nextTools = item.tools.map((tool) => {
      if (
        (tool.status !== 'awaiting_human' && tool.status !== 'running' && tool.status !== 'preparing') ||
        tool.unknownOutcome
      ) {
        return tool;
      }
      const candidateCard = cardsByKey.get(`${tool.turn}:${tool.step}:${tool.callId}`);
      const snapCard = candidateCard && candidateCard.name === tool.name ? candidateCard : undefined;
      // 1. Explicit non-error snapshot tool_card proof takes precedence over turn-level fallback.
      // Never treat `status === 'failed' || is_error` on a snapshot card as real failure proof here:
      // `crates/core/src/agent/projections/builtin.rs` sets `Failed`/`is_error: true` for
      // `AWAITING_HUMAN` and `APPROVAL_REQUIRED` pause results without an error code and retains
      // those cards across turns.
      if (snapCard?.status === 'succeeded' && !snapCard.is_error) {
        groupChanged = true;
        const updated: TimelineToolItem = { ...tool, status: 'succeeded', isError: false, card: snapCard };
        updatedByOriginal.set(tool, updated);
        return updated;
      }
      // 2. Turn-level fallback (superseded earlier turns settle neutrally as 'stopped', never 'failed').
      if (nextStatus === 'stopped') {
        groupChanged = true;
        const updated: TimelineToolItem = { ...tool, status: 'stopped', isAborted: true };
        updatedByOriginal.set(tool, updated);
        return updated;
      }
      if (sameTurn && nextStatus === 'failed') {
        groupChanged = true;
        const updated: TimelineToolItem = { ...tool, status: 'failed', isError: true };
        updatedByOriginal.set(tool, updated);
        return updated;
      }
      return tool;
    });
    if (!groupChanged) return item;
    const nextEntries = item.entries.map((entry) =>
      entry.kind === 'tool'
        ? { kind: 'tool' as const, item: updatedByOriginal.get(entry.item) ?? entry.item }
        : entry,
    );
    return { ...item, running: false, tools: nextTools, entries: nextEntries };
  });
  const updatedLast: TimelineTurn = {
    ...lastTurn,
    status: nextStatus,
    endReason: sameTurn ? snapshot.last_turn_end_reason.toLowerCase() : lastTurn.endReason,
    items: nextItems,
  };
  return [...turns.slice(0, -1), updatedLast];
}
