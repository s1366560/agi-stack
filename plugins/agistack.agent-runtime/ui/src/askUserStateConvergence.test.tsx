import '@testing-library/jest-dom/vitest';
import { act, cleanup, renderHook } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';

import { useAgentRuntime } from './AgentRuntimeContext';
import { askUserCopy, type ResolveApprovalOutcome } from './askUserFeedback';
import {
  isTrustedTerminalSnapshotForTurn,
  isZeroBasedHistory,
  projectDisplayTimelineTurns,
} from './sessionApprovalProjection';
import { assembleTimeline } from './timeline/timelineAssembler';
import { useAskUserUiState } from './useAskUserUiState';

function makeSnapshot(overrides: Partial<SessionSnapshotDto> = {}): SessionSnapshotDto {
  return {
    session_id: 'sess-sync',
    event_count: 4,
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

const pausedAskEvents: SessionEventDto[] = [
  { seq: 0, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
  {
    seq: 1,
    timestamp_ms: 110,
    event_type: 'tool_call',
    text: null,
    payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'ask-1', name: 'ask_user', raw_arguments: '{}' } },
  },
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
  { seq: 3, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
];

describe('ask_user strictly read-only display state & baseline control parity', () => {
  afterEach(() => {
    cleanup();
  });

  it('M12-NOOP + baseline re-entrancy parity: detached NOOP preserves draft, and in-flight submit guard stays keyed by session:call_id', async () => {
    const sid = 'sess-m12-parity';
    const ask1 = makeAskApproval('ask-1', sid, 1000);
    const ask1Reused = makeAskApproval('ask-1', sid, 2000);
    const { result: ctxResult } = renderHook(() => useAgentRuntime());

    // Detached context without AgentRuntimeProvider returns deterministic pre-dispatch not_submitted.
    const noopOutcome = await ctxResult.current.handleResolveApproval('ask-1', 'answer', 'Draft text');
    expect(noopOutcome).toEqual({ status: 'not_submitted' });

    const { result, rerender, unmount } = renderHook(
      ({ approvals, handler }) =>
        useAskUserUiState(sid, approvals, new Set(), 4, 'en', handler, {
          lastSeq: 3,
          snapshotEventCount: 4,
          lastTurnEndReason: 'awaiting_human',
          pendingHitlCalls: ['ask-1'],
          isZeroBased: true,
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
    expect(result.current.receiptNotices).toEqual([]);

    // Post-dispatch unknown transport error remains unconfirmed (never downgraded to not_submitted).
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

    // Reused call_id with a newer created_at_ms gets an isolated fresh display draft/feedback slot.
    rerender({ approvals: [ask1Reused], handler: failingHandler });
    expect(result.current.draftFor(ask1Reused)).toBe('');
    expect(result.current.feedbackFor(ask1Reused)).toBeNull();

    // Baseline submit re-entrancy parity: concurrent resolveApproval on same session:call_id
    // (even with different created_at_ms) MUST block identically to origin/main without double dispatch.
    let settleInflight!: (v: ResolveApprovalOutcome) => void;
    const slowHandler = vi.fn(
      () =>
        new Promise<ResolveApprovalOutcome>((resolve) => {
          settleInflight = resolve;
        }),
    );
    rerender({ approvals: [ask1], handler: slowHandler });
    let firstPromise!: Promise<ResolveApprovalOutcome | void>;
    act(() => {
      firstPromise = result.current.resolveApproval(ask1, 'answer', 'First');
    });
    const concurrentBlocked = await act(async () =>
      result.current.resolveApproval(ask1Reused, 'answer', 'Second while inflight'),
    );
    expect(concurrentBlocked).toEqual({ status: 'not_submitted' });
    expect(slowHandler).toHaveBeenCalledTimes(1);
    expect(result.current.isBusy(ask1)).toBe(true);
    expect(result.current.isBusy(ask1Reused)).toBe(true);

    await act(async () => {
      settleInflight({ status: 'submitted', message: askUserCopy('en').received });
      await firstPromise;
    });
    expect(result.current.isBusy(ask1)).toBe(false);

    // Ordinary tool_approval delegates directly without entering ask_user state.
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
    unmount();
  });

  it('Late historical seq growth below submit-time snapshot watermark MUST NOT clear receipt; post-watermark seq DOES clear', async () => {
    const sid = 'sess-late-seq-watermark';
    const askZero = makeAskApproval('ask-zero', sid, 1000);
    const onResolve = vi.fn(async (): Promise<ResolveApprovalOutcome> => ({
      status: 'submitted',
      message: askUserCopy('en').received,
    }));

    // 1. 0-based history: cached seq 0..50 while submit-time snapshot already has event_count=100 (seq 0..99).
    const { result, rerender, unmount } = renderHook(
      ({ approvals, eventCount, lastSeq, snapCount, endReason, isZeroBased }) =>
        useAskUserUiState(sid, approvals, new Set(), eventCount, 'en', onResolve, {
          lastSeq,
          snapshotEventCount: snapCount,
          lastTurnEndReason: endReason,
          pendingHitlCalls: endReason === 'awaiting_human' ? ['ask-zero'] : [],
          isZeroBased,
        }),
      {
        initialProps: {
          approvals: [askZero] as readonly PendingApprovalDto[],
          eventCount: 51,
          lastSeq: 50,
          snapCount: 100 as number | undefined,
          endReason: 'awaiting_human' as string | null,
          isZeroBased: true,
        },
      },
    );

    await act(async () => {
      await result.current.resolveApproval(askZero, 'answer', 'Proceed');
    });
    rerender({ approvals: [], eventCount: 51, lastSeq: 50, snapCount: 100, endReason: 'awaiting_human', isZeroBased: true });
    expect(result.current.receiptNotices).toHaveLength(1);

    // Late historical events seq 51, 75, 99 increase lastSeq monotonically, yet stay < submit-time watermark 100.
    for (const seq of [51, 75, 99]) {
      rerender({
        approvals: [],
        eventCount: seq + 1,
        lastSeq: seq,
        snapCount: 100,
        endReason: 'awaiting_human',
        isZeroBased: true,
      });
      expect(result.current.receiptNotices).toHaveLength(1);
    }

    // Real post-submit event seq 100 crosses the 0-based watermark (100 >= 100) -> receipt clears cleanly.
    rerender({ approvals: [], eventCount: 101, lastSeq: 100, snapCount: 100, endReason: 'awaiting_human', isZeroBased: true });
    expect(result.current.receiptNotices).toEqual([]);
    unmount();

    // 2. 1-based history: cached seq 1..50 while snapshot event_count=100 (seq 1..100).
    const askOne = makeAskApproval('ask-one', sid, 2000);
    const { result: r1, rerender: rerender1, unmount: unmount1 } = renderHook(
      ({ approvals, eventCount, lastSeq, snapCount }) =>
        useAskUserUiState(sid, approvals, new Set(), eventCount, 'en', onResolve, {
          lastSeq,
          snapshotEventCount: snapCount,
          lastTurnEndReason: 'awaiting_human',
          pendingHitlCalls: ['ask-one'],
          isZeroBased: false,
        }),
      {
        initialProps: {
          approvals: [askOne] as readonly PendingApprovalDto[],
          eventCount: 50,
          lastSeq: 50,
          snapCount: 100 as number | undefined,
        },
      },
    );
    await act(async () => {
      await r1.current.resolveApproval(askOne, 'answer', 'Proceed 1-based');
    });
    rerender1({ approvals: [], eventCount: 50, lastSeq: 50, snapCount: 100 });
    expect(r1.current.receiptNotices).toHaveLength(1);
    // Late seq 51..100 stay <= 100 -> preserved.
    rerender1({ approvals: [], eventCount: 100, lastSeq: 100, snapCount: 100 });
    expect(r1.current.receiptNotices).toHaveLength(1);
    // Real post-submit seq 101 >= 101 -> clears.
    rerender1({ approvals: [], eventCount: 101, lastSeq: 101, snapCount: 100 });
    expect(r1.current.receiptNotices).toEqual([]);
    unmount1();

    // 3. Cold-start (snapshot undefined at submit) receiving paused snapshot event_count=100 + late seq 51..99
    //    preserves receipt and freezes watermark ONCE, so a subsequent awaiting_human pause with a different
    //    call ID (event_count=110, lastSeq=109) DOES supersede the prior question's receipt (Codex P3 5070832169).
    const askCold = makeAskApproval('ask-cold', sid, 3000);
    const askColdNext = makeAskApproval('ask-cold-next', sid, 3500);
    const { result: rCold, rerender: rerenderCold, unmount: unmountCold } = renderHook(
      ({ approvals, lastSeq, snapCount, endReason, pendingCalls }) =>
        useAskUserUiState(sid, approvals, new Set(), 51, 'en', onResolve, {
          lastSeq,
          snapshotEventCount: snapCount,
          lastTurnEndReason: endReason,
          pendingHitlCalls: pendingCalls,
          isZeroBased: true,
        }),
      {
        initialProps: {
          approvals: [askCold] as readonly PendingApprovalDto[],
          lastSeq: 50,
          snapCount: undefined as number | undefined,
          endReason: null as string | null,
          pendingCalls: [] as readonly string[],
        },
      },
    );
    await act(async () => {
      await rCold.current.resolveApproval(askCold, 'answer', 'Cold');
    });
    // Initial hydration at event_count=100 with incomplete seq=51 freezes watermark at 100 and keeps receipt.
    rerenderCold({
      approvals: [],
      lastSeq: 51,
      snapCount: 100,
      endReason: 'awaiting_human',
      pendingCalls: ['ask-cold'],
    });
    expect(rCold.current.receiptNotices).toHaveLength(1);
    // Late historical backfill up to seq=99 (still inside initial watermark 100) keeps receipt.
    rerenderCold({
      approvals: [],
      lastSeq: 99,
      snapCount: 100,
      endReason: 'awaiting_human',
      pendingCalls: ['ask-cold'],
    });
    expect(rCold.current.receiptNotices).toHaveLength(1);
    // Subsequent awaiting_human pause with a different call ID (event_count=110, seq=109) crosses frozen watermark -> clears.
    rerenderCold({
      approvals: [askColdNext],
      lastSeq: 109,
      snapCount: 110,
      endReason: 'awaiting_human',
      pendingCalls: ['ask-cold-next'],
    });
    expect(rCold.current.receiptNotices).toEqual([]);
    unmountCold();

    // 4. Cold-start submit with empty events (lastSeq=-1) where initial paused hydration (100/99) arrives
    //    DURING inflight submit freezes once on resolve, then clears on next paused question (110/109) and
    //    supports null-safe dismissReceiptNotice.
    const askColdInflight = makeAskApproval('ask-cold-inflight', sid, 4000);
    let resolveInflight!: (outcome: ResolveApprovalOutcome) => void;
    const inflightHandler = vi.fn(
      () => new Promise<ResolveApprovalOutcome>((resolve) => { resolveInflight = resolve; }),
    );
    const { result: rCold2, rerender: rerenderCold2, unmount: unmountCold2 } = renderHook(
      ({ approvals, lastSeq, snapCount, endReason, isZeroBased }) =>
        useAskUserUiState(sid, approvals, new Set(), 0, 'en', inflightHandler, {
          lastSeq,
          snapshotEventCount: snapCount,
          lastTurnEndReason: endReason,
          pendingHitlCalls: endReason === 'awaiting_human' ? ['ask-cold-inflight'] : [],
          isZeroBased,
        }),
      {
        initialProps: {
          approvals: [askColdInflight] as readonly PendingApprovalDto[],
          lastSeq: -1,
          snapCount: undefined as number | undefined,
          endReason: null as string | null,
          isZeroBased: false,
        },
      },
    );
    let inflightPromise!: Promise<ResolveApprovalOutcome | void>;
    act(() => {
      inflightPromise = rCold2.current.resolveApproval(askColdInflight, 'answer', 'Cold inflight');
    });
    // Intermediate snapshot-less historical replay (seq 50) must NOT prematurely latch supersession (Codex P3 5071388458).
    rerenderCold2({
      approvals: [askColdInflight],
      lastSeq: 50,
      snapCount: undefined,
      endReason: null,
      isZeroBased: true,
    });
    // Initial hydration catches up to event_count=100, lastSeq=99 while submit is still in flight.
    rerenderCold2({
      approvals: [askColdInflight],
      lastSeq: 99,
      snapCount: 100,
      endReason: 'awaiting_human',
      isZeroBased: true,
    });
    await act(async () => {
      resolveInflight({ status: 'submitted', message: askUserCopy('en').received });
      await inflightPromise;
    });
    rerenderCold2({
      approvals: [],
      lastSeq: 99,
      snapCount: 100,
      endReason: 'awaiting_human',
      isZeroBased: true,
    });
    expect(rCold2.current.receiptNotices).toHaveLength(1);
    // Moving directly to another awaiting_human pause (110/109, different call ID) clears old receipt.
    rerenderCold2({
      approvals: [askColdNext],
      lastSeq: 109,
      snapCount: 110,
      endReason: 'awaiting_human',
      isZeroBased: true,
    });
    expect(rCold2.current.receiptNotices).toEqual([]);
    // Submitting the subsequent question creates its own receipt, and null-safe dismiss clears it.
    let nextPromise!: Promise<ResolveApprovalOutcome | void>;
    act(() => {
      nextPromise = rCold2.current.resolveApproval(askColdNext, 'answer', 'Second answer');
    });
    await act(async () => {
      resolveInflight({ status: 'submitted', message: askUserCopy('en').received });
      await nextPromise;
    });
    rerenderCold2({
      approvals: [],
      lastSeq: 109,
      snapCount: 110,
      endReason: 'awaiting_human',
      isZeroBased: true,
    });
    expect(rCold2.current.receiptNotices).toHaveLength(1);
    act(() => {
      rCold2.current.dismissReceiptNotice(null as unknown as undefined);
    });
    expect(rCold2.current.receiptNotices).toEqual([]);
    unmountCold2();

    // 5. Bidirectional watermark (reverse direction): submit at zero-based lastSeq=12 with lagging
    //    snapshot event_count=8 -> lagging snapshot catching up 8->9->13 (including a stale completed
    //    snapshot below watermark 13) MUST NOT clear receipt; genuine forward progress (count=14 or
    //    seq=13) DOES clear cleanly.
    const askLagSnap = makeAskApproval('ask-lag-snap', sid, 5000);
    const { result: rLag, rerender: rerenderLag, unmount: unmountLag } = renderHook(
      ({ approvals, lastSeq, snapCount, endReason, isZeroBased }) =>
        useAskUserUiState(sid, approvals, new Set(), 13, 'en', onResolve, {
          lastSeq,
          snapshotEventCount: snapCount,
          lastTurnEndReason: endReason,
          pendingHitlCalls: endReason === 'awaiting_human' ? ['ask-lag-snap'] : [],
          isZeroBased,
        }),
      {
        initialProps: {
          approvals: [askLagSnap] as readonly PendingApprovalDto[],
          lastSeq: 12,
          snapCount: 8 as number | undefined,
          endReason: 'awaiting_human' as string | null,
          isZeroBased: true,
        },
      },
    );
    await act(async () => {
      await rLag.current.resolveApproval(askLagSnap, 'answer', 'Lagging snapshot');
    });
    rerenderLag({ approvals: [], lastSeq: 12, snapCount: 8, endReason: 'awaiting_human', isZeroBased: true });
    expect(rLag.current.receiptNotices).toHaveLength(1);
    // Lagging snapshot catches up 8 -> 9 -> 12 -> 13 while lastSeq stays 12 -> preserved.
    for (const count of [9, 12, 13]) {
      rerenderLag({ approvals: [], lastSeq: 12, snapCount: count, endReason: 'awaiting_human', isZeroBased: true });
      expect(rLag.current.receiptNotices).toHaveLength(1);
    }
    // Even a stale lagging snapshot from an earlier completed turn (count=9 < 13) MUST NOT clear.
    rerenderLag({ approvals: [], lastSeq: 12, snapCount: 9, endReason: 'completed', isZeroBased: true });
    expect(rLag.current.receiptNotices).toHaveLength(1);
    // Genuine post-submit snapshot crossing event boundary (14 > 13) clears even before WS event arrives.
    rerenderLag({ approvals: [], lastSeq: 12, snapCount: 14, endReason: 'awaiting_human', isZeroBased: true });
    expect(rLag.current.receiptNotices).toEqual([]);
    unmountLag();

    // 6. Reverse direction cleared by live post-submit event seq=13 while snapshot is still lagging at 9,
    //    plus conservative cold-tail (isZeroBased=false, seq=12, count=8->9->13 preserved; seq=13 clears).
    const askLagEv = makeAskApproval('ask-lag-ev', sid, 6000);
    const { result: rLag2, rerender: rerenderLag2, unmount: unmountLag2 } = renderHook(
      ({ approvals, lastSeq, snapCount }) =>
        useAskUserUiState(sid, approvals, new Set(), 3, 'en', onResolve, {
          lastSeq,
          snapshotEventCount: snapCount,
          lastTurnEndReason: 'awaiting_human',
          pendingHitlCalls: ['ask-lag-ev'],
          isZeroBased: false,
        }),
      {
        initialProps: {
          approvals: [askLagEv] as readonly PendingApprovalDto[],
          lastSeq: 12,
          snapCount: 8 as number | undefined,
        },
      },
    );
    await act(async () => {
      await rLag2.current.resolveApproval(askLagEv, 'answer', 'Cold tail lagging snap');
    });
    rerenderLag2({ approvals: [], lastSeq: 12, snapCount: 9 });
    expect(rLag2.current.receiptNotices).toHaveLength(1);
    rerenderLag2({ approvals: [], lastSeq: 12, snapCount: 13 });
    expect(rLag2.current.receiptNotices).toHaveLength(1);
    // Genuine post-submit event seq=13 crosses effectiveMinNextSeq=13 even while snapshot lags at 9 -> clears.
    rerenderLag2({ approvals: [], lastSeq: 13, snapCount: 9 });
    expect(rLag2.current.receiptNotices).toEqual([]);
    unmountLag2();

    // 7. Cold-start submit where BOTH initial hydration (100/99) AND subsequent paused question (110/109,
    //    different call_id) arrive BEFORE the async resolve callback settles: old receipt must NOT linger
    //    (covers both awaiting_human -> awaiting_human and completed -> awaiting_human before resolve).
    for (const firstEndReason of ['awaiting_human', 'completed'] as const) {
      const askPre = makeAskApproval(`ask-pre-${firstEndReason}`, sid, 7000);
      const askPreNext = makeAskApproval(`ask-pre-next-${firstEndReason}`, sid, 7500);
      let finishPre!: (outcome: ResolveApprovalOutcome) => void;
      const preHandler = vi.fn(
        () => new Promise<ResolveApprovalOutcome>((resolve) => { finishPre = resolve; }),
      );
      const { result: rPre, rerender: rerenderPre, unmount: unmountPre } = renderHook(
        ({ approvals, lastSeq, snapCount, endReason, isZeroBased }) =>
          useAskUserUiState(sid, approvals, new Set(), 0, 'en', preHandler, {
            lastSeq,
            snapshotEventCount: snapCount,
            lastTurnEndReason: endReason,
            pendingHitlCalls: endReason === 'awaiting_human' ? approvals.map((a) => a.call_id) : [],
            isZeroBased,
          }),
        {
          initialProps: {
            approvals: [askPre] as readonly PendingApprovalDto[],
            lastSeq: -1,
            snapCount: undefined as number | undefined,
            endReason: null as string | null,
            isZeroBased: false,
          },
        },
      );
      let prePromise!: Promise<ResolveApprovalOutcome | void>;
      act(() => {
        prePromise = rPre.current.resolveApproval(askPre, 'answer', 'Cold dual pre-resolve');
      });
      // First snapshot arrives while submit is still in flight -> anchors watermark at 100 (or supersedes on completed).
      rerenderPre({ approvals: [askPre], lastSeq: 99, snapCount: 100, endReason: firstEndReason, isZeroBased: true });
      // Second snapshot (subsequent paused question with different call_id) ALSO arrives before callback settles.
      rerenderPre({ approvals: [askPreNext], lastSeq: 109, snapCount: 110, endReason: 'awaiting_human', isZeroBased: true });
      await act(async () => {
        finishPre({ status: 'submitted', message: askUserCopy('en').received });
        await prePromise;
      });
      expect(rPre.current.receiptNotices).toEqual([]);
      unmountPre();
    }
  });

  it('M16: sibling receipts stay independent across prependOlderEvents, reused call_id drops old receipt, and switch-back reconciles owning session', async () => {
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
          isZeroBased: true,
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

    rerender({ activeSid: sidA, approvals: [], eventCount: 2, lastSeq: 11, snapCount: 12 });
    expect(result.current.receiptNotices.map((r) => `${r.callId}@${r.createdAtMs}`)).toEqual([
      'ask-a1@1000',
      'ask-a2@1001',
    ]);

    // prependOlderEvents grows eventCount 2 -> 12 without advancing lastSeq or snapCount -> receipts preserved.
    rerender({ activeSid: sidA, approvals: [], eventCount: 12, lastSeq: 11, snapCount: 12 });
    expect(result.current.receiptNotices).toHaveLength(2);

    // Dismissing only ask-a2 leaves ask-a1 intact.
    act(() => {
      result.current.dismissReceiptNotice({ callId: 'ask-a2', createdAtMs: 1001 });
    });
    expect(result.current.receiptNotices.map((r) => r.callId)).toEqual(['ask-a1']);

    // Switching to sidB hides sidA's receipt; switching back with real post-watermark progress clears it.
    rerender({ activeSid: sidB, approvals: [], eventCount: 1, lastSeq: 0, snapCount: 1 });
    expect(result.current.receiptNotices).toEqual([]);
    rerender({ activeSid: sidA, approvals: [], eventCount: 13, lastSeq: 12, snapCount: 13 });
    expect(result.current.receiptNotices).toEqual([]);

    // Reused call_id at created_at_ms=2000 drops older receipt permanently.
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

  it('Read-only display projection preserves viewTurns.status (baseline controls), clears P3 awaiting pill & navigator dot, preserves Codex 5070563623 pause cards, and blocks collisions/UNKNOWN/non-progression', () => {
    const baseTurns = assembleTimeline(pausedAskEvents);
    expect(baseTurns[0].status).toBe('awaiting_human');

    // 1. Same-turn completed snapshot without snapCard clears stale P3 awaiting pill neutrally (stopped, NOT forged succeeded, NOT failed),
    // while keeping viewTurns[0].status === 'awaiting_human' so TimelineTurnView Retry/Fork controls remain 100% unchanged.
    const sameTurnCompleted = makeSnapshot({
      event_count: 6,
      current_turn: 1,
      pending_hitl_calls: [],
      last_turn_end_reason: 'completed',
    });
    expect(isTrustedTerminalSnapshotForTurn(sameTurnCompleted, 1, pausedAskEvents, false)).toBe(true);
    const projNoCard = projectDisplayTimelineTurns(baseTurns, sameTurnCompleted, pausedAskEvents, false, false);
    expect(projNoCard.viewTurns[0].status).toBe('awaiting_human');
    expect(projNoCard.navigatorTurns[0].status).toBe('completed');
    const pgNoCard = projNoCard.viewTurns[0].items.find((it) => it.kind === 'process_group');
    expect(pgNoCard && pgNoCard.kind === 'process_group' ? pgNoCard.tools[0].status : '').toBe('stopped');
    expect(pgNoCard && pgNoCard.kind === 'process_group' ? pgNoCard.tools[0].isError : true).toBe(false);

    // 2. Codex P2 5070563623: retained HITL pause card { status: 'failed', is_error: true } on Turn-2 completed snapshot
    // or same-turn completed snapshot settles neutrally to 'stopped' (isError: false), NEVER 'failed'.
    const retainedPauseCard = {
      call_id: 'ask-1',
      name: 'ask_user',
      turn: 1,
      step: 1,
      status: 'failed',
      is_error: true,
      view: null,
    };
    const turn2WithPauseCard = makeSnapshot({
      event_count: 8,
      current_turn: 2,
      pending_hitl_calls: [],
      last_turn_end_reason: 'completed',
      tool_cards: [retainedPauseCard],
    });
    const projTurn2 = projectDisplayTimelineTurns(baseTurns, turn2WithPauseCard, pausedAskEvents, false, false);
    expect(projTurn2.viewTurns[0].status).toBe('awaiting_human');
    expect(projTurn2.navigatorTurns[0].status).toBe('stopped');
    const pgTurn2 = projTurn2.viewTurns[0].items.find((it) => it.kind === 'process_group');
    expect(pgTurn2 && pgTurn2.kind === 'process_group' ? pgTurn2.tools[0].status : '').toBe('stopped');
    expect(pgTurn2 && pgTurn2.kind === 'process_group' ? pgTurn2.tools[0].isError : true).toBe(false);

    // 3. Explicit non-error snapCard proof promotes to 'succeeded' and beats same-turn 'error' fallback.
    const erroredWithSuccessCard = makeSnapshot({
      event_count: 6,
      current_turn: 1,
      pending_hitl_calls: [],
      last_turn_end_reason: 'error',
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
    const projCard = projectDisplayTimelineTurns(baseTurns, erroredWithSuccessCard, pausedAskEvents, false, false);
    const pgCard = projCard.viewTurns[0].items.find((it) => it.kind === 'process_group');
    expect(pgCard && pgCard.kind === 'process_group' ? pgCard.tools[0].status : '').toBe('succeeded');

    // 4. Cross-turn reused call_0 collision MUST NOT attach Turn-2 card or stamp Turn-2 'error' onto Turn 1.
    const turn1Bash: SessionEventDto[] = [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{}' } } },
      { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: null, payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: true, content: [], error: { name: 'bash', code: 'APPROVAL_REQUIRED', reason: 'Approve' } } } },
      { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
    ];
    const turn1BashTurns = assembleTimeline(turn1Bash);
    const turn2ReusedSnap = makeSnapshot({
      event_count: 8,
      current_turn: 2,
      pending_hitl_calls: [],
      last_turn_end_reason: 'error',
      tool_cards: [{ call_id: 'call_0', name: 'read_file', turn: 2, step: 1, status: 'succeeded', is_error: false, view: null }],
    });
    const crossTurn = projectDisplayTimelineTurns(turn1BashTurns, turn2ReusedSnap, turn1Bash, false, false);
    const crossPg = crossTurn.viewTurns[0].items.find((it) => it.kind === 'process_group');
    expect(crossPg && crossPg.kind === 'process_group' ? crossPg.tools[0].status : '').toBe('stopped');
    expect(crossPg && crossPg.kind === 'process_group' ? crossPg.tools[0].isError : true).toBe(false);
    expect(crossPg && crossPg.kind === 'process_group' ? crossPg.tools[0].card : 'x').toBeUndefined();

    // 5. Same-turn multi-step call_0 reuse remaps entries by reference without clobbering Step 1.
    const multiStepEvents: SessionEventDto[] = [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'read_file', raw_arguments: '{}' } } },
      { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
      { seq: 3, timestamp_ms: 13, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 2, call_id: 'call_0', name: 'bash', raw_arguments: '{}' } } },
      { seq: 4, timestamp_ms: 14, event_type: 'tool_result', text: null, payload: { type: 'tool_result', data: { turn: 1, step: 2, call_id: 'call_0', is_error: true, content: [], error: { name: 'bash', code: 'APPROVAL_REQUIRED', reason: 'Approve' } } } },
      { seq: 5, timestamp_ms: 15, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
    ];
    const multiTurns = assembleTimeline(multiStepEvents);
    const multiProj = projectDisplayTimelineTurns(
      multiTurns,
      makeSnapshot({ event_count: 8, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'aborted' }),
      multiStepEvents,
      false,
      false,
    );
    const multiPg = multiProj.viewTurns[0].items.find((it) => it.kind === 'process_group');
    const entries = multiPg && multiPg.kind === 'process_group'
      ? multiPg.entries.filter((e) => e.kind === 'tool').map((e) => `${e.item.step}:${e.item.name}:${e.item.status}`)
      : [];
    expect(entries).toEqual(['1:read_file:succeeded', '2:bash:stopped']);

    // 6. Non-progression, cold tail at watermark, active overlay and gapped cache must not reconcile.
    expect(projectDisplayTimelineTurns(baseTurns, sameTurnCompleted, pausedAskEvents, false, true).viewTurns).toBe(baseTurns);
    expect(isTrustedTerminalSnapshotForTurn(sameTurnCompleted, 1, [], false)).toBe(false);
    const gapped = [pausedAskEvents[0], pausedAskEvents[1], { ...pausedAskEvents[3], seq: 5 }];
    expect(isTrustedTerminalSnapshotForTurn(makeSnapshot({ event_count: 10, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'completed' }), 1, gapped, false)).toBe(false);
    const coldTail: SessionEventDto[] = [
      { ...pausedAskEvents[0], seq: 10 },
      { ...pausedAskEvents[1], seq: 11 },
      { ...pausedAskEvents[3], seq: 12 },
    ];
    expect(isZeroBasedHistory(coldTail, false)).toBe(true);
    expect(isTrustedTerminalSnapshotForTurn(makeSnapshot({ event_count: 13, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'completed' }), 1, coldTail, false)).toBe(false);

    const unknownTurns = assembleTimeline([
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'wf-1', name: 'web_fetch', raw_arguments: '{}' } } },
      {
        seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: null,
        payload: {
          type: 'tool_result',
          data: {
            turn: 1, step: 1, call_id: 'wf-1', is_error: true, content: [],
            error: { name: 'web_fetch', code: 'EXECUTION_FAILED', effect: 'unknown' },
          },
        },
      },
      { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
    ]);
    const unkProj = projectDisplayTimelineTurns(unknownTurns, sameTurnCompleted, pausedAskEvents, false, false);
    expect(unkProj.viewTurns).toBe(unknownTurns);
    expect(unkProj.navigatorTurns[0].status).toBe('completed');
    const group = unkProj.viewTurns[0].items.find(item => item.kind === 'process_group');
    expect(group?.tools[0]).toMatchObject({ status: 'failed', isError: true });
  });

  it('cold-start answer completing after snapshot-less replay preserves receipt through initial hydration until genuine progress', async () => {
    const sid = 'sess-cold-complete-before-snap';
    const ap = makeAskApproval('ask-cold-done', sid, 1000);
    let resolveCb!: (v: { status: 'submitted'; message: string }) => void;
    const handler = vi.fn(() => new Promise<{ status: 'submitted'; message: string }>((r) => { resolveCb = r; }));
    const { result, rerender } = renderHook(
      ({ approvals, lastSeq, snapCount, endReason, isZeroBased }: { approvals: PendingApprovalDto[]; lastSeq: number; snapCount?: number; endReason?: string | null; isZeroBased?: boolean }) =>
        useAskUserUiState(sid, approvals, new Set(), Math.max(0, lastSeq + 1), 'en', handler, {
          lastSeq, snapshotEventCount: snapCount, lastTurnEndReason: endReason, isZeroBased,
        }),
      { initialProps: { approvals: [ap], lastSeq: -1, snapCount: undefined as number | undefined, endReason: null as string | null, isZeroBased: false } },
    );
    let pending!: Promise<unknown>;
    act(() => { pending = result.current.resolveApproval(ap, 'answer', 'yes'); });
    rerender({ approvals: [ap], lastSeq: 50, snapCount: undefined, endReason: null, isZeroBased: false });
    await act(async () => { resolveCb({ status: 'submitted', message: 'Reply received.' }); await pending; });
    rerender({ approvals: [], lastSeq: 50, snapCount: undefined, endReason: null, isZeroBased: false });
    expect(result.current.receiptNotices).toHaveLength(1);
    rerender({ approvals: [], lastSeq: 99, snapCount: 100, endReason: 'awaiting_human', isZeroBased: true });
    expect(result.current.receiptNotices).toHaveLength(1);
    rerender({ approvals: [], lastSeq: 100, snapCount: 101, endReason: 'completed', isZeroBased: true });
    expect(result.current.receiptNotices).toEqual([]);
  });
});
