import '@testing-library/jest-dom/vitest';
import { act, cleanup, renderHook } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { ServerWireFrame } from '@agistack/plugin-contracts/generated/ServerWireFrame';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';

import { useAgentRuntime } from './AgentRuntimeContext';
import { askUserCopy, type ResolveApprovalOutcome } from './askUserFeedback';
import {
  authoritativeSnapshot,
  isApprovalSettledAgainstSnapshot,
  isTrustedTerminalSnapshotForTurn,
  reconcileDisplayTimelineTurns,
} from './sessionApprovalProjection';
import { createSessionStore } from './sessionStore';
import { assembleTimeline } from './timeline/timelineAssembler';
import { useAskUserUiState } from './useAskUserUiState';

function makeSnapshot(overrides: Partial<SessionSnapshotDto> = {}): SessionSnapshotDto {
  return {
    session_id: 'sess-sync',
    event_count: 3,
    plugin_projections: {},
    active_surface_count: 1,
    current_turn: 1,
    total_usage: { prompt_tokens: 0, completion_tokens: 0, cached_tokens: 0, cache_write_tokens: 0 },
    tool_cards: [],
    team_tasks: [],
    pending_inbox_next_turn: 0,
    pending_inbox_next_step: 0,
    pending_hitl_calls: ['ask-1'],
    last_turn_end_reason: 'awaiting_human',
    ...overrides,
  };
}

function makeAskApproval(
  callId = 'ask-1',
  sessionId = 'sess-sync',
  createdAtMs = 1700000001000,
): PendingApprovalDto {
  return {
    call_id: callId,
    session_id: sessionId,
    tool_name: 'ask_user',
    kind: 'ask_user',
    reason: 'Select deterministic local read-only mode',
    raw_arguments: '{"question":"Select deterministic local read-only mode"}',
    options: ['Proceed read-only'],
    created_at_ms: createdAtMs,
  };
}

const pausedTurnEvents: SessionEventDto[] = [
  { seq: 0, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
  {
    seq: 1,
    timestamp_ms: 110,
    event_type: 'tool_call',
    text: null,
    payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'ask-1', name: 'ask_user', raw_arguments: '{}' } },
  },
  { seq: 2, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
];

const completionFrames = (sessionId: string): ServerWireFrame[] => [
  {
    wire: 'session_event',
    session_id: sessionId,
    event: { seq: 3, timestamp_ms: 200, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
  },
  {
    wire: 'session_event',
    session_id: sessionId,
    event: {
      seq: 4,
      timestamp_ms: 210,
      event_type: 'user_message',
      text: '[Human Answer] Proceed read-only',
      payload: {
        type: 'user_message',
        data: {
          message_id: 'op-ans-1',
          source: { kind: 'injected', producer: 'hitl_resolution|answer|ask-1|ask_user' },
          content: [{ kind: 'text', text: '[Human Answer] Proceed read-only' }],
        },
      },
    },
  },
  {
    wire: 'session_event',
    session_id: sessionId,
    event: {
      seq: 5,
      timestamp_ms: 220,
      event_type: 'assistant_message',
      text: 'Verified read-only summary complete.',
      payload: {
        type: 'assistant_message',
        data: {
          turn: 2,
          step: 1,
          content: [{ kind: 'text', text: 'Verified read-only summary complete.' }],
          tool_calls: [],
          stream: [],
          interrupted: false,
        },
      },
    },
  },
  {
    wire: 'session_event',
    session_id: sessionId,
    event: { seq: 6, timestamp_ms: 230, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
  },
  {
    wire: 'projection',
    session_id: sessionId,
    snapshot: makeSnapshot({
      session_id: sessionId,
      event_count: 7,
      current_turn: 2,
      pending_hitl_calls: [],
      last_turn_end_reason: 'completed',
    }),
  },
];

function isClientShowingRunning(store: ReturnType<typeof createSessionStore>, sid: string): boolean {
  const s = store.getState();
  const events = s.eventsBySession[sid] ?? [];
  const hasMore = Boolean(s.hasMoreEventsBySession[sid]);
  const snapshot = s.snapshotsBySession[sid];
  const streaming = s.streamingBySession[sid];
  const resolving = s.resolvingApprovalsBySession[sid] ?? {};
  const approvals = s.approvalsBySession[sid] ?? [];
  const resolvingIds = new Set(Object.keys(resolving));
  const unresolvedHitl = (snapshot?.pending_hitl_calls ?? []).filter(
    (cid) => !resolvingIds.has(cid) && !isApprovalSettledAgainstSnapshot(snapshot, events, cid, hasMore),
  );
  const rawTurns = assembleTimeline(events, streaming, snapshot, [], resolving);
  const turns = reconcileDisplayTimelineTurns(
    rawTurns,
    snapshot,
    events,
    hasMore,
    Boolean(streaming?.active) || resolvingIds.size > 0 || approvals.length > 0,
  );
  const lastTurn = turns[turns.length - 1];
  const awaitingHuman =
    approvals.length > 0 ||
    unresolvedHitl.length > 0 ||
    (resolvingIds.size === 0 &&
      (lastTurn?.status === 'awaiting_human' ||
        (snapshot?.last_turn_end_reason === 'awaiting_human' &&
          authoritativeSnapshot(snapshot, events, hasMore) !== undefined)));
  return !awaitingHuman && (Boolean(streaming?.active) || resolvingIds.size > 0 || lastTurn?.status === 'running');
}

describe('ask_user pure-display state convergence (PR-A isolated scope)', () => {
  afterEach(() => {
    cleanup();
  });

  it('U1 + U2: dual-client convergence across HTTP->WS and WS->HTTP orderings with no stuck running or receipt', async () => {
    for (const order of ['http-first', 'ws-first'] as const) {
      const sid = `sess-${order}`;
      const clientA = createSessionStore();
      const clientB = createSessionStore();
      const ask = makeAskApproval('ask-1', sid);
      const initialSnap = makeSnapshot({ session_id: sid });

      for (const c of [clientA, clientB]) {
        c.getState().setActiveSession(sid);
        c.getState().hydrateSession(sid, pausedTurnEvents, initialSnap);
        c.getState().setApprovals(sid, [ask]);
      }

      let settleHttp!: (v: ResolveApprovalOutcome) => void;
      const onResolve = vi.fn(() => {
        clientA.getState().markApprovalResolving(sid, 'ask-1', 'ask_user', 'answer', 'Proceed read-only');
        return new Promise<ResolveApprovalOutcome>((resolve) => {
          settleHttp = resolve;
        });
      });

      const { result, rerender, unmount } = renderHook(() => {
        const s = clientA.getState();
        const evs = s.eventsBySession[sid] ?? [];
        const snap = s.snapshotsBySession[sid];
        return useAskUserUiState(
          sid,
          s.approvalsBySession[sid] ?? [],
          new Set(Object.keys(s.resolvingApprovalsBySession[sid] ?? {})),
          evs.length,
          'en',
          onResolve,
          {
            lastSeq: evs.length > 0 ? evs[evs.length - 1].seq : -1,
            snapshotEventCount: snap?.event_count,
            lastTurnEndReason: snap?.last_turn_end_reason,
            pendingHitlCalls: snap?.pending_hitl_calls,
          },
        );
      });

      let pending!: Promise<ResolveApprovalOutcome | void>;
      act(() => {
        pending = result.current.resolveApproval(ask, 'answer', 'Proceed read-only');
      });

      if (order === 'http-first') {
        await act(async () => {
          settleHttp({ status: 'submitted', message: askUserCopy('en').received });
          await pending;
        });
        rerender();
        expect(result.current.receiptNotice?.text).toContain('receipt alone does not mean the task is complete');
        expect(isClientShowingRunning(clientA, sid)).toBe(true);
      }

      act(() => {
        for (const frame of completionFrames(sid)) {
          clientA.getState().ingestWireFrame(frame);
          clientB.getState().ingestWireFrame(frame);
        }
        clientA.getState().setApprovals(sid, []);
        clientB.getState().setApprovals(sid, []);
      });
      rerender();

      if (order === 'ws-first') {
        await act(async () => {
          settleHttp({ status: 'submitted', message: askUserCopy('en').received });
          await pending;
        });
        rerender();
      }

      expect(result.current.receiptNotice).toBeNull();
      expect(result.current.receiptNotices).toEqual([]);
      expect(clientA.getState().sessionStatusById[sid]).toBe('idle');
      expect(clientB.getState().sessionStatusById[sid]).toBe('idle');
      expect(isClientShowingRunning(clientA, sid)).toBe(false);
      expect(isClientShowingRunning(clientB, sid)).toBe(false);
      unmount();
    }
  });

  it('M12-NOOP + M12: detached NOOP returns deterministic not_submitted, preserves draft, and isolates post-dispatch unconfirmed errors', async () => {
    const sid = 'sess-m12-noop';
    const ask1 = makeAskApproval('ask-1', sid, 1000);
    const ask1Reused = makeAskApproval('ask-1', sid, 2000);
    const { result: ctxResult } = renderHook(() => useAgentRuntime());

    // Detached context without AgentRuntimeProvider must return deterministic pre-dispatch not_submitted.
    const noopOutcome = await ctxResult.current.handleResolveApproval('ask-1', 'answer', 'Draft text');
    expect(noopOutcome).toEqual({ status: 'not_submitted' });

    const { result, rerender, unmount } = renderHook(
      ({ approvals, handler }) =>
        useAskUserUiState(sid, approvals, new Set(), 3, 'en', handler, {
          lastSeq: 2,
          snapshotEventCount: 3,
          lastTurnEndReason: 'awaiting_human',
          pendingHitlCalls: ['ask-1'],
        }),
      {
        initialProps: {
          approvals: [ask1] as readonly PendingApprovalDto[],
          handler: ctxResult.current.handleResolveApproval,
        },
      },
    );

    act(() => {
      result.current.setDraftFor(ask1, 'Unsent draft');
    });
    await act(async () => {
      await result.current.resolveApproval(ask1, 'answer', 'Unsent draft');
    });
    expect(result.current.draftFor(ask1)).toBe('Unsent draft');
    expect(result.current.feedbackFor(ask1)).toEqual({
      tone: 'error',
      text: askUserCopy('en').notSubmittedBlocked,
    });
    expect(result.current.receiptNotice).toBeNull();

    // Post-dispatch unknown transport error must remain unconfirmed (never downgraded to not_submitted).
    const failingHandler = vi.fn(async () => {
      throw new Error('network timeout');
    });
    rerender({ approvals: [ask1], handler: failingHandler });
    const unconfirmedOutcome = await act(async () =>
      result.current.resolveApproval(ask1, 'answer', 'Unsent draft'),
    );
    expect(unconfirmedOutcome).toEqual({
      status: 'unconfirmed',
      message: askUserCopy('en').unconfirmed,
    });
    expect(result.current.draftFor(ask1)).toBe('Unsent draft');
    expect(result.current.feedbackFor(ask1)).toEqual({
      tone: 'error',
      text: askUserCopy('en').unconfirmed,
    });

    // Reused call_id with a newer created_at_ms gets an isolated fresh draft/feedback slot.
    rerender({ approvals: [ask1Reused], handler: failingHandler });
    expect(result.current.draftFor(ask1Reused)).toBe('');
    expect(result.current.feedbackFor(ask1Reused)).toBeNull();

    // Ordinary tool_approval delegates directly without entering ask_user draft/retained state.
    const toolHandler = vi.fn(async () => ({ status: 'submitted' as const }));
    rerender({ approvals: [], handler: toolHandler });
    await act(async () => {
      await result.current.resolveApproval(
        {
          call_id: 'bash-1',
          session_id: sid,
          tool_name: 'bash',
          kind: 'tool_approval',
          reason: 'Approve command',
          raw_arguments: '{}',
          options: [],
          created_at_ms: 3000,
        },
        'deny',
        'Do not run',
      );
    });
    expect(toolHandler).toHaveBeenCalledWith('bash-1', 'deny', 'Do not run');
    expect(result.current.receiptNotices).toEqual([]);

    // Unmount/remount cleanly drops workbench-local draft state (bounded lifecycle).
    unmount();
    const { result: remounted } = renderHook(() =>
      useAskUserUiState(sid, [ask1], new Set(), 3, 'en', ctxResult.current.handleResolveApproval),
    );
    expect(remounted.current.draftFor(ask1)).toBe('');
  });

  it('M13: reconciles stale awaiting_human turn only on trusted forward terminal snapshot without forging tool success or touching UNKNOWN', () => {
    const awaitingEvents: SessionEventDto[] = [
      pausedTurnEvents[0],
      pausedTurnEvents[1],
      {
        seq: 2,
        timestamp_ms: 115,
        event_type: 'tool_result',
        text: null,
        payload: {
          type: 'tool_result',
          data: {
            turn: 1,
            step: 1,
            call_id: 'ask-1',
            is_error: true,
            content: [{ kind: 'text', text: 'Awaiting human reply' }],
            error: { name: 'ask_user', code: 'AWAITING_HUMAN', reason: 'Awaiting human reply' },
          },
        },
      },
      { ...pausedTurnEvents[2], seq: 3 },
    ];
    const baseTurns = assembleTimeline(awaitingEvents);
    expect(baseTurns[0].status).toBe('awaiting_human');

    const trustedCompletedSnap = makeSnapshot({
      event_count: 6,
      current_turn: 1,
      pending_hitl_calls: [],
      last_turn_end_reason: 'completed',
    });

    // 1. Trusted forward terminal snapshot reconciles turn status without forging tool 'succeeded'.
    expect(isTrustedTerminalSnapshotForTurn(trustedCompletedSnap, 1, awaitingEvents, false)).toBe(true);
    const reconciled = reconcileDisplayTimelineTurns(baseTurns, trustedCompletedSnap, awaitingEvents, false, false);
    expect(reconciled[0].status).toBe('completed');
    const pg = reconciled[0].items.find((it) => it.kind === 'process_group');
    expect(pg && pg.kind === 'process_group' ? pg.tools[0].status : '').toBe('awaiting_human');

    // 2. Explicit snapshot tool_card proof updates tool status legitimately.
    const snapWithCard = makeSnapshot({
      event_count: 6,
      current_turn: 1,
      pending_hitl_calls: [],
      last_turn_end_reason: 'completed',
      tool_cards: [
        {
          call_id: 'ask-1',
          name: 'ask_user',
          turn: 1,
          step: 1,
          status: 'succeeded',
          is_error: false,
          view: { card: 'generic', title: 'ask_user', summary: 'Answered' },
        },
      ],
    });
    const reconciledWithCard = reconcileDisplayTimelineTurns(baseTurns, snapWithCard, awaitingEvents, false, false);
    const pgWithCard = reconciledWithCard[0].items.find((it) => it.kind === 'process_group');
    expect(pgWithCard && pgWithCard.kind === 'process_group' ? pgWithCard.tools[0].status : '').toBe('succeeded');

    // 3. Stopped snapshot sets isAborted: true on awaiting_human tools cleanly.
    const stoppedSnap = makeSnapshot({
      event_count: 6,
      current_turn: 1,
      pending_hitl_calls: [],
      last_turn_end_reason: 'aborted',
    });
    const reconciledStopped = reconcileDisplayTimelineTurns(baseTurns, stoppedSnap, awaitingEvents, false, false);
    expect(reconciledStopped[0].status).toBe('stopped');
    const pgStopped = reconciledStopped[0].items.find((it) => it.kind === 'process_group');
    expect(pgStopped && pgStopped.kind === 'process_group' ? pgStopped.tools[0].isAborted : false).toBe(true);

    // 4. Non-progression guards: active overlay, pagination, duplicate, cold empty, gapped cache, uncertainTool MUST NOT reconcile.
    expect(reconcileDisplayTimelineTurns(baseTurns, trustedCompletedSnap, awaitingEvents, false, true)).toBe(baseTurns);
    expect(isTrustedTerminalSnapshotForTurn(trustedCompletedSnap, 1, [], false)).toBe(false);
    const gapped: SessionEventDto[] = [
      pausedTurnEvents[0],
      pausedTurnEvents[1],
      { ...pausedTurnEvents[2], seq: 4 },
    ];
    expect(isTrustedTerminalSnapshotForTurn(makeSnapshot({ event_count: 8, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'completed' }), 1, gapped, false)).toBe(false);
    const paginatedTail: SessionEventDto[] = [
      { ...pausedTurnEvents[0], seq: 10 },
      { ...pausedTurnEvents[1], seq: 11 },
      { ...pausedTurnEvents[2], seq: 12 },
    ];
    const snapAtTail = makeSnapshot({ event_count: 13, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'completed' });
    expect(isTrustedTerminalSnapshotForTurn(snapAtTail, 1, paginatedTail, true)).toBe(false);
    const prepended: SessionEventDto[] = [
      { seq: 8, timestamp_ms: 80, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 0 } } },
      { seq: 9, timestamp_ms: 90, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 0, reason: 'completed' } } },
      ...paginatedTail,
    ];
    expect(isTrustedTerminalSnapshotForTurn(snapAtTail, 1, prepended, true)).toBe(false);

    // 5. TOOL_OUTCOME_UNKNOWN turn MUST NEVER be reconciled even with a strictly ahead completed snapshot.
    const unknownTurns = assembleTimeline([
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'wf-1', name: 'web_fetch', raw_arguments: '{}' } } },
      {
        seq: 2,
        timestamp_ms: 12,
        event_type: 'tool_result',
        text: null,
        payload: {
          type: 'tool_result',
          data: {
            turn: 1,
            step: 1,
            call_id: 'wf-1',
            is_error: true,
            content: [{ kind: 'text', text: 'Outcome unconfirmed' }],
            error: { name: 'web_fetch', code: 'EXECUTION_FAILED', effect: 'unknown' },
          },
        },
      },
      { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
    ]);
    expect(unknownTurns[0].uncertainTool).toBe(true);
    expect(reconcileDisplayTimelineTurns(unknownTurns, makeSnapshot({ event_count: 6, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'completed' }), pausedTurnEvents, false, false)).toBe(unknownTurns);
  });

  it('M15 + M4: trusted forward turn_start(N+1) settles obsolete Turn-N pending_hitl_calls while middle gaps retain pending state', () => {
    const turn1Snap = makeSnapshot({
      event_count: 3,
      current_turn: 1,
      pending_hitl_calls: ['ask-1'],
      last_turn_end_reason: 'awaiting_human',
    });
    const eventsWithTurn2Start: SessionEventDto[] = [
      ...pausedTurnEvents,
      { seq: 3, timestamp_ms: 200, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
    ];
    expect(isApprovalSettledAgainstSnapshot(turn1Snap, eventsWithTurn2Start, 'ask-1', false)).toBe(true);

    // M4 middle gap: Turn-1 settled call_0 at seq 0..3 + seq 6 Turn-2 awaiting_human, missing seq 4..5, snapshot event_count=7 lists call_0.
    const turn2Snap = makeSnapshot({
      event_count: 7,
      current_turn: 2,
      pending_hitl_calls: ['call_0'],
      last_turn_end_reason: 'awaiting_human',
    });
    const gappedEvents: SessionEventDto[] = [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{}' } } },
      { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
      { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
      { seq: 6, timestamp_ms: 26, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'awaiting_human' } } },
    ];
    expect(isApprovalSettledAgainstSnapshot(turn2Snap, gappedEvents, 'call_0', false)).toBe(false);

    // Real post-snapshot Turn-2 completion settles call_0 cleanly.
    const withPostCompletion: SessionEventDto[] = [
      ...gappedEvents,
      { seq: 7, timestamp_ms: 30, event_type: 'tool_result', text: 'done', payload: { type: 'tool_result', data: { turn: 2, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'done' }] } } },
    ];
    expect(isApprovalSettledAgainstSnapshot(turn2Snap, withPostCompletion, 'call_0', false)).toBe(true);
  });

  it('M16: sibling receipts stay independent, prependOlderEvents never clears receipts, reused call_id drops old receipt, and switch-back reconciles owning session', async () => {
    const sidA = 'sess-receipt-a';
    const sidB = 'sess-receipt-b';
    const askA1 = makeAskApproval('ask-a1', sidA, 1000);
    const askA2 = makeAskApproval('ask-a2', sidA, 1001);
    const askA1Reused = makeAskApproval('ask-a1', sidA, 2000);

    const onResolve = vi.fn(async (): Promise<ResolveApprovalOutcome> => ({
      status: 'submitted',
      message: askUserCopy('en').received,
    }));

    const { result, rerender } = renderHook(
      ({ activeSid, approvals, eventCount, lastSeq, snapCount }) =>
        useAskUserUiState(activeSid, approvals, new Set(), eventCount, 'en', onResolve, {
          lastSeq,
          snapshotEventCount: snapCount,
          lastTurnEndReason: 'awaiting_human',
          pendingHitlCalls: [],
        }),
      {
        initialProps: {
          activeSid: sidA as string | null,
          approvals: [askA1, askA2] as readonly PendingApprovalDto[],
          eventCount: 2,
          lastSeq: 11,
          snapCount: 12,
        },
      },
    );

    await act(async () => {
      await result.current.resolveApproval(askA1, 'answer', 'Choice 1');
      await result.current.resolveApproval(askA2, 'answer', 'Choice 2');
    });

    // Both cards unmount after consumption -> BOTH sibling receipts stay visible.
    rerender({ activeSid: sidA, approvals: [], eventCount: 2, lastSeq: 11, snapCount: 12 });
    expect(result.current.receiptNotices.map((r) => `${r.callId}@${r.createdAtMs}`)).toEqual([
      'ask-a1@1000',
      'ask-a2@1001',
    ]);

    // History pagination (`prependOlderEvents`) increases eventCount from 2 -> 12 without advancing lastSeq or snapCount.
    rerender({ activeSid: sidA, approvals: [], eventCount: 12, lastSeq: 11, snapCount: 12 });
    expect(result.current.receiptNotices).toHaveLength(2);

    // Dismissing only ask-a2 leaves ask-a1 intact.
    act(() => {
      result.current.dismissReceiptNotice({ callId: 'ask-a2', createdAtMs: 1001 });
    });
    expect(result.current.receiptNotices.map((r) => r.callId)).toEqual(['ask-a1']);

    // Switching to sidB hides sidA's receipt; switching back to sidA with advanced progress reconciles and clears it.
    rerender({ activeSid: sidB, approvals: [], eventCount: 1, lastSeq: 0, snapCount: 1 });
    expect(result.current.receiptNotices).toEqual([]);
    rerender({ activeSid: sidA, approvals: [], eventCount: 13, lastSeq: 12, snapCount: 13 });
    expect(result.current.receiptNotices).toEqual([]);

    // Reusing call_id `ask-a1` at created_at_ms=2000 suppresses and drops older `ask-a1@1000` receipt permanently.
    rerender({ activeSid: sidA, approvals: [askA1], eventCount: 13, lastSeq: 12, snapCount: 13 });
    await act(async () => {
      await result.current.resolveApproval(askA1, 'answer', 'Old answer');
    });
    rerender({ activeSid: sidA, approvals: [], eventCount: 13, lastSeq: 12, snapCount: 13 });
    expect(result.current.receiptNotices.map((r) => `${r.callId}@${r.createdAtMs}`)).toEqual(['ask-a1@1000']);
    rerender({ activeSid: sidA, approvals: [askA1Reused], eventCount: 13, lastSeq: 12, snapCount: 13 });
    expect(result.current.receiptNotices).toEqual([]);
    rerender({ activeSid: sidA, approvals: [], eventCount: 13, lastSeq: 12, snapCount: 13 });
    expect(result.current.receiptNotices).toEqual([]);
  });

  it('Review regressions (P1-1, P2-1, P3-1, P3-2): call_0 cross-turn/multi-step safety, snapCard precedence, cold WS tail watermark, null dismiss, and cold-start hydration', async () => {
    // P1-1a: Cross-turn reused call_0 in Turn 2 MUST NOT forge 'succeeded' or attach Turn-2 card onto Turn 1;
    // Turn-2 'error' MUST NOT stamp failed/isError onto Turn 1.
    const turn1PausedEvents: SessionEventDto[] = [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{"command":"ls"}' } } },
      {
        seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: null,
        payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: true, content: [], error: { name: 'bash', code: 'APPROVAL_REQUIRED', reason: 'Approve' } } },
      },
      { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
    ];
    const turn1Turns = assembleTimeline(turn1PausedEvents);
    const turn2CompletedWithReusedCard = makeSnapshot({
      event_count: 8,
      current_turn: 2,
      pending_hitl_calls: [],
      last_turn_end_reason: 'error',
      tool_cards: [
        {
          call_id: 'call_0',
          name: 'read_file',
          turn: 2,
          step: 1,
          status: 'succeeded',
          is_error: false,
          view: { card: 'generic', title: 'read_file', summary: 'Turn 2 read' },
        },
      ],
    });
    const crossTurn = reconcileDisplayTimelineTurns(turn1Turns, turn2CompletedWithReusedCard, turn1PausedEvents, false, false);
    expect(crossTurn[0].status).toBe('stopped');
    expect(crossTurn[0].endReason).toBe('awaiting_human');
    const crossPg = crossTurn[0].items.find((it) => it.kind === 'process_group');
    expect(crossPg && crossPg.kind === 'process_group' ? crossPg.tools[0].status : '').toBe('stopped');
    expect(crossPg && crossPg.kind === 'process_group' ? crossPg.tools[0].isError : true).toBe(false);
    expect(crossPg && crossPg.kind === 'process_group' ? crossPg.tools[0].card : 'x').toBeUndefined();

    // P1-1b: Same-turn multi-step call_0 reuse MUST NOT clobber Step-1 entry when Step 2 updates,
    // AND proven Step-1 snapCard takes precedence over turn-level 'aborted'/'error'.
    const multiStepEvents: SessionEventDto[] = [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'read_file', raw_arguments: '{}' } } },
      { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
      { seq: 3, timestamp_ms: 13, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 2, call_id: 'call_0', name: 'bash', raw_arguments: '{}' } } },
      {
        seq: 4, timestamp_ms: 14, event_type: 'tool_result', text: null,
        payload: { type: 'tool_result', data: { turn: 1, step: 2, call_id: 'call_0', is_error: true, content: [], error: { name: 'bash', code: 'APPROVAL_REQUIRED', reason: 'Approve' } } },
      },
      { seq: 5, timestamp_ms: 15, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
    ];
    const multiTurns = assembleTimeline(multiStepEvents);
    const abortedSnap = makeSnapshot({ event_count: 8, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'aborted' });
    const reconciledMulti = reconcileDisplayTimelineTurns(multiTurns, abortedSnap, multiStepEvents, false, false);
    const multiPg = reconciledMulti[0].items.find((it) => it.kind === 'process_group');
    expect(multiPg && multiPg.kind === 'process_group' ? multiPg.tools.map((t) => `${t.step}:${t.name}:${t.status}`) : []).toEqual([
      '1:read_file:succeeded',
      '2:bash:stopped',
    ]);
    const toolEntries = multiPg && multiPg.kind === 'process_group'
      ? multiPg.entries.filter((e) => e.kind === 'tool').map((e) => `${e.item.step}:${e.item.name}:${e.item.status}`)
      : [];
    expect(toolEntries).toEqual(['1:read_file:succeeded', '2:bash:stopped']);

    // P1-1c: Proven snapCard for Step 1 ('succeeded') beats turn-level 'error' fallback on same turn.
    const erroredWithCardSnap = makeSnapshot({
      event_count: 6,
      current_turn: 1,
      pending_hitl_calls: [],
      last_turn_end_reason: 'error',
      tool_cards: [
        {
          call_id: 'call_0',
          name: 'bash',
          turn: 1,
          step: 1,
          status: 'succeeded',
          is_error: false,
          view: { card: 'generic', title: 'bash', summary: 'Ran ok' },
        },
      ],
    });
    const precedenceReconciled = reconcileDisplayTimelineTurns(turn1Turns, erroredWithCardSnap, turn1PausedEvents, false, false);
    const precPg = precedenceReconciled[0].items.find((it) => it.kind === 'process_group');
    expect(precPg && precPg.kind === 'process_group' ? precPg.tools[0].status : '').toBe('succeeded');

    // P2-1: Unhydrated cold WS-only tail [seq 10, 11, 12] (hasMoreEvents=false) at snapshot event_count=13
    // is AT watermark, NOT ahead of events.
    const coldTail: SessionEventDto[] = [
      { seq: 10, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 3 } } },
      { seq: 11, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 3, step: 1, call_id: 'ask-3', name: 'ask_user', raw_arguments: '{}' } } },
      { seq: 12, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 3, reason: 'awaiting_human' } } },
    ];
    const atWatermarkSnap = makeSnapshot({ event_count: 13, current_turn: 3, pending_hitl_calls: [], last_turn_end_reason: 'completed' });
    expect(isTrustedTerminalSnapshotForTurn(atWatermarkSnap, 3, coldTail, false)).toBe(false);

    // P3-1 + P3-2: Cold-start initial paused hydration (snapshotEventCount undefined -> 12, awaiting_human)
    // preserves active receipt, and dismissReceiptNotice(null as unknown as undefined) does not throw.
    const sidCold = 'sess-cold-p3';
    const askCold = makeAskApproval('ask-cold', sidCold, 1000);
    const resolveOk = vi.fn(async (): Promise<ResolveApprovalOutcome> => ({
      status: 'submitted',
      message: askUserCopy('en').received,
    }));
    const { result, rerender } = renderHook(
      ({ approvals, snapCount, endReason, lastSeq }) =>
        useAskUserUiState(sidCold, approvals, new Set(), 2, 'en', resolveOk, {
          lastSeq,
          snapshotEventCount: snapCount,
          lastTurnEndReason: endReason,
          pendingHitlCalls: endReason === 'awaiting_human' ? ['ask-cold'] : [],
        }),
      {
        initialProps: {
          approvals: [askCold] as readonly PendingApprovalDto[],
          snapCount: undefined as number | undefined,
          endReason: null as string | null,
          lastSeq: 11,
        },
      },
    );
    await act(async () => {
      await result.current.resolveApproval(askCold, 'answer', 'Cold answer');
    });
    rerender({ approvals: [], snapCount: 12, endReason: 'awaiting_human', lastSeq: 11 });
    expect(result.current.receiptNotices).toHaveLength(1);
    act(() => {
      result.current.dismissReceiptNotice(null as unknown as undefined);
    });
    expect(result.current.receiptNotices).toEqual([]);

    // Codex P2 5070563623: builtin.rs projects AWAITING_HUMAN/APPROVAL_REQUIRED pause tool_result
    // into snapshot.tool_cards as { status: 'failed', is_error: true } and retains it across turns.
    // Receiving a completed Turn-2 snapshot (or aborted/completed Turn-1 snapshot) before continuation
    // events MUST NOT mis-display the answered/paused Turn-1 question as failed.
    const askPauseEvents: SessionEventDto[] = [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'ask-pause-1', name: 'ask_user', raw_arguments: '{}' } } },
      {
        seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: null,
        payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'ask-pause-1', is_error: true, content: [], error: { name: 'ask_user', code: 'AWAITING_HUMAN', reason: 'Awaiting human' } } },
      },
      { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
    ];
    const retainedPauseCard = {
      call_id: 'ask-pause-1',
      name: 'ask_user',
      turn: 1,
      step: 1,
      status: 'failed',
      is_error: true,
      view: null,
    };
    const askPauseTurns = assembleTimeline(askPauseEvents);

    // 1. Turn-2 completed snapshot arrives before Turn-2 events: Turn-1 ask_user settles neutrally to 'stopped', NOT 'failed'.
    const turn2CompletedWithPauseCard = makeSnapshot({
      event_count: 8,
      current_turn: 2,
      pending_hitl_calls: [],
      last_turn_end_reason: 'completed',
      tool_cards: [retainedPauseCard],
    });
    const turn2Reconciled = reconcileDisplayTimelineTurns(askPauseTurns, turn2CompletedWithPauseCard, askPauseEvents, false, false);
    expect(turn2Reconciled[0].status).toBe('stopped');
    const turn2Pg = turn2Reconciled[0].items.find((it) => it.kind === 'process_group');
    expect(turn2Pg && turn2Pg.kind === 'process_group' ? turn2Pg.tools[0].status : '').toBe('stopped');
    expect(turn2Pg && turn2Pg.kind === 'process_group' ? turn2Pg.tools[0].isError : true).toBe(false);

    // 2. Same-turn completed snapshot with retained pause card MUST NOT display failed or forge succeeded.
    const sameTurnCompletedWithPauseCard = makeSnapshot({
      event_count: 6,
      current_turn: 1,
      pending_hitl_calls: [],
      last_turn_end_reason: 'completed',
      tool_cards: [retainedPauseCard],
    });
    const sameTurnReconciled = reconcileDisplayTimelineTurns(askPauseTurns, sameTurnCompletedWithPauseCard, askPauseEvents, false, false);
    const sameTurnPg = sameTurnReconciled[0].items.find((it) => it.kind === 'process_group');
    expect(sameTurnPg && sameTurnPg.kind === 'process_group' ? sameTurnPg.tools[0].status : '').toBe('awaiting_human');
    expect(sameTurnPg && sameTurnPg.kind === 'process_group' ? sameTurnPg.tools[0].isError : true).toBe(false);
  });
});
