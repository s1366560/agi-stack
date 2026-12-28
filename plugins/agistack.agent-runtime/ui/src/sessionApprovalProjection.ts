import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';
import type { ToolCardDto } from '@agistack/plugin-contracts/generated/ToolCardDto';

import { unwrapEventData } from './sessionStreamHelpers';
import type { TimelineBodyItem, TimelineToolItem, TimelineTurn } from './timeline/timelineExtractors';

function eventTurnNumber(event: SessionEventDto): number {
  const turn = unwrapEventData(event).turn;
  return typeof turn === 'number' && Number.isFinite(turn) ? turn : 0;
}

export function isZeroBasedHistory(
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
): boolean {
  return hasMoreEvents || events.length === 0 || events[0].seq === 0 || events[0].seq > 1;
}

function isTerminalSnapshot(snapshot: SessionSnapshotDto | undefined): boolean {
  return (
    snapshot !== undefined &&
    snapshot.last_turn_end_reason !== null &&
    snapshot.last_turn_end_reason !== 'awaiting_human'
  );
}

function isEventSliceContiguous(events: readonly SessionEventDto[]): boolean {
  for (let i = 1; i < events.length; i += 1) {
    if (events[i].seq !== events[i - 1].seq + 1) return false;
  }
  return true;
}

function isSnapshotAheadOfContiguousEvents(
  snapshot: SessionSnapshotDto,
  events: readonly SessionEventDto[],
  hasMoreEvents: boolean,
): boolean {
  if (events.length === 0) return false;
  if (events.length > snapshot.event_count) return false;
  const zeroBased = isZeroBasedHistory(events, hasMoreEvents);
  let maxTurn = 0;
  for (const ev of events) {
    const turn = eventTurnNumber(ev);
    if (turn > snapshot.current_turn) return false;
    if (zeroBased ? ev.seq >= snapshot.event_count : ev.seq > snapshot.event_count) return false;
    if (turn > maxTurn) maxTurn = turn;
  }
  if (maxTurn > 0 && snapshot.current_turn > maxTurn) return true;
  const lastSeq = events[events.length - 1].seq;
  const coveredCount = zeroBased ? lastSeq + 1 : Math.max(lastSeq, events.length);
  return snapshot.event_count > coveredCount;
}

/**
 * Pure read-only display predicate: true ONLY when `snapshot` represents trusted
 * forward terminal progress strictly ahead of contiguous cached `events` for `turnNum`
 * (never triggered by pagination, duplicate events, historical backfill, cold empty
 * caches, discontinuous/gapped caches, or unhydrated cold WS tails at watermark).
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
  return isSnapshotAheadOfContiguousEvents(snapshot, events, hasMoreEvents);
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

export interface DisplayTimelineProjection {
  /**
   * Turns for `<TimelineTurnView>`: preserves `rawTurn.status`, `rawTurn.endReason`,
   * `rawTurn.uncertainTool`, and `rawTurn.reviewOperationIds` identically to baseline so
   * per-row `Retry`, `Fork`, `Edit`, `TurnProgress`, and `ToolReview` controls never change,
   * while clearing stale read-only `awaiting_human` tool pills on trusted forward terminal snapshots.
   */
  readonly viewTurns: TimelineTurn[];
  /**
   * Turns for read-only `<TurnNavigator>`: clears the stale amber `awaiting` rail dot
   * on trusted forward terminal snapshots without affecting any interactive control.
   */
  readonly navigatorTurns: TimelineTurn[];
}

/**
 * Computes strictly read-only display projections for stale trailing `awaiting_human`
 * tool pills and navigator dots when an authoritative forward terminal snapshot has
 * already closed that turn. Never mutates assembler caches, never alters `turn.status`
 * on `<TimelineTurnView>` or any Composer/Retry/Fork/Stop/approval control, never alters
 * `turn.uncertainTool` (`TOOL_OUTCOME_UNKNOWN`), never forges tool `'succeeded'` without
 * explicit non-error `snapshot.tool_cards` proof, and never treats retained HITL pause
 * cards (`builtin.rs` `Failed` + `is_error: true`) as execution failures.
 */
export function projectDisplayTimelineTurns(
  turns: TimelineTurn[],
  snapshot: SessionSnapshotDto | undefined,
  events: readonly SessionEventDto[],
  hasMoreEvents = false,
  hasActiveOverlay = false,
): DisplayTimelineProjection {
  if (turns.length === 0 || hasActiveOverlay || !snapshot || !snapshot.last_turn_end_reason) {
    return { viewTurns: turns, navigatorTurns: turns };
  }
  const lastTurn = turns[turns.length - 1];
  if (lastTurn.status !== 'awaiting_human' || lastTurn.uncertainTool) {
    return { viewTurns: turns, navigatorTurns: turns };
  }
  if (!isTrustedTerminalSnapshotForTurn(snapshot, lastTurn.turn, events, hasMoreEvents)) {
    return { viewTurns: turns, navigatorTurns: turns };
  }

  const sameTurn = snapshot.current_turn === lastTurn.turn;
  const nextNavStatus = sameTurn
    ? terminalTurnStatusFromReason(snapshot.last_turn_end_reason)
    : 'stopped';
  const cardsByKey = new Map<string, ToolCardDto>();
  for (const card of snapshot.tool_cards) {
    if (card.turn === lastTurn.turn) {
      cardsByKey.set(`${card.turn}:${card.step}:${card.call_id}`, card);
    }
  }

  let itemsChanged = false;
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
      // Never treat `status === 'failed' || is_error` on a snapshot card as real failure proof:
      // `crates/core/src/agent/projections/builtin.rs` sets `Failed`/`is_error: true` for
      // `AWAITING_HUMAN` and `APPROVAL_REQUIRED` pause results without an error code and retains
      // those cards across turns.
      if (snapCard?.status === 'succeeded' && !snapCard.is_error) {
        groupChanged = true;
        const updated: TimelineToolItem = { ...tool, status: 'succeeded', isError: false, card: snapCard };
        updatedByOriginal.set(tool, updated);
        return updated;
      }
      // 2. Same-turn explicit terminal error settles un-succeeded active tool to 'failed'.
      if (sameTurn && nextNavStatus === 'failed') {
        groupChanged = true;
        const updated: TimelineToolItem = { ...tool, status: 'failed', isError: true };
        updatedByOriginal.set(tool, updated);
        return updated;
      }
      // 3. Neutral read-only close (superseded Turn 1, aborted Turn 1, or completed Turn 1
      // without explicit non-error card proof): clears stale "Awaiting answer" pill without
      // forging 'succeeded' or mis-displaying retained HITL pause cards as 'failed'.
      groupChanged = true;
      const updated: TimelineToolItem = {
        ...tool,
        status: 'stopped',
        isError: false,
        isAborted: !sameTurn || nextNavStatus === 'stopped',
      };
      updatedByOriginal.set(tool, updated);
      return updated;
    });
    if (!groupChanged) return item;
    itemsChanged = true;
    const nextEntries = item.entries.map((entry) =>
      entry.kind === 'tool'
        ? { kind: 'tool' as const, item: updatedByOriginal.get(entry.item) ?? entry.item }
        : entry,
    );
    return { ...item, running: false, tools: nextTools, entries: nextEntries };
  });

  const viewLast: TimelineTurn = itemsChanged ? { ...lastTurn, items: nextItems } : lastTurn;
  const navLast: TimelineTurn = {
    ...viewLast,
    status: nextNavStatus,
    endReason: sameTurn ? snapshot.last_turn_end_reason.toLowerCase() : lastTurn.endReason,
  };
  const prefix = turns.slice(0, -1);
  return {
    viewTurns: itemsChanged ? [...prefix, viewLast] : turns,
    navigatorTurns: [...prefix, navLast],
  };
}
