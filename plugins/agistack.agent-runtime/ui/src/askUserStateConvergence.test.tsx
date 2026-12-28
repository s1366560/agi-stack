import '@testing-library/jest-dom/vitest';
import { act, cleanup, renderHook } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { ServerWireFrame } from '@agistack/plugin-contracts/generated/ServerWireFrame';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';

import { askUserCopy, type ResolveApprovalOutcome } from './askUserFeedback';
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

function makeAskApproval(callId = 'ask-1', sessionId = 'sess-sync'): PendingApprovalDto {
  return {
    call_id: callId,
    session_id: sessionId,
    tool_name: 'ask_user',
    kind: 'ask_user',
    reason: 'Select deterministic local read-only mode',
    raw_arguments: '{"question":"Select deterministic local read-only mode"}',
    options: ['Proceed read-only'],
    created_at_ms: 1700000001000,
  };
}

const pausedTurnEvents: SessionEventDto[] = [
  { seq: 1, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
  {
    seq: 2,
    timestamp_ms: 110,
    event_type: 'tool_call',
    text: null,
    payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'ask-1', name: 'ask_user', raw_arguments: '{}' } },
  },
  { seq: 3, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
];

const completionFrames = (sessionId: string): ServerWireFrame[] => [
  {
    wire: 'session_event',
    session_id: sessionId,
    event: { seq: 4, timestamp_ms: 200, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
  },
  {
    wire: 'session_event',
    session_id: sessionId,
    event: {
      seq: 5,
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
      seq: 6,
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
    event: { seq: 7, timestamp_ms: 230, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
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
  const snapshot = s.snapshotsBySession[sid];
  const streaming = s.streamingBySession[sid];
  const resolving = s.resolvingApprovalsBySession[sid] ?? {};
  const approvals = s.approvalsBySession[sid] ?? [];
  const resolvingIds = new Set(Object.keys(resolving));
  const unresolvedHitl = (snapshot?.pending_hitl_calls ?? []).filter((cid) => !resolvingIds.has(cid));
  const turns = assembleTimeline(events, streaming, snapshot, [], resolving);
  const lastTurn = turns[turns.length - 1];
  const awaitingHuman =
    approvals.length > 0 ||
    unresolvedHitl.length > 0 ||
    (resolvingIds.size === 0 &&
      (lastTurn?.status === 'awaiting_human' || snapshot?.last_turn_end_reason === 'awaiting_human'));
  return !awaitingHuman && (Boolean(streaming?.active) || resolvingIds.size > 0 || lastTurn?.status === 'running');
}

describe('ask_user pure UI display-state convergence across dual orderings and two clients', () => {
  afterEach(() => {
    cleanup();
  });

  it('U1 + U4a (HTTP -> WS): both submitting Client A and observing Client B converge to non-running idle state', async () => {
    const sid = 'sess-http-ws';
    const clientA = createSessionStore();
    const clientB = createSessionStore();
    const ask = makeAskApproval('ask-1', sid);
    const initialSnap = makeSnapshot({ session_id: sid });

    for (const c of [clientA, clientB]) {
      c.getState().setActiveSession(sid);
      c.getState().hydrateSession(sid, pausedTurnEvents, initialSnap);
      c.getState().setApprovals(sid, [ask]);
    }

    const broadcast = (frames: readonly ServerWireFrame[]) => {
      for (const frame of frames) {
        clientA.getState().ingestWireFrame(frame);
        clientB.getState().ingestWireFrame(frame);
      }
    };

    const onResolve = vi.fn(async (): Promise<ResolveApprovalOutcome> => {
      clientA.getState().markApprovalResolving(sid, 'ask-1', 'ask_user', 'answer', 'Proceed read-only');
      return { status: 'submitted', message: askUserCopy('en').received };
    });

    const { result, rerender } = renderHook(
      () => {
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
      },
    );

    // Step 1: HTTP receipt returns BEFORE WS completion frames.
    await act(async () => {
      await result.current.resolveApproval(ask, 'answer', 'Proceed read-only');
    });
    rerender();
    expect(result.current.receiptNotice?.text).toContain('receipt alone does not mean the task is complete');
    expect(isClientShowingRunning(clientA, sid)).toBe(true);

    // Step 2: WS completion frames arrive on BOTH clients (Client B receives NO GET /approvals).
    act(() => {
      broadcast(completionFrames(sid));
    });
    rerender();

    expect(result.current.receiptNotice).toBeNull();
    expect(clientA.getState().resolvingApprovalsBySession[sid]).toBeUndefined();
    expect(clientB.getState().resolvingApprovalsBySession[sid]).toBeUndefined();
    expect(clientA.getState().approvalsBySession[sid]).toEqual([]);
    expect(clientB.getState().approvalsBySession[sid]).toEqual([]);
    expect(clientA.getState().sessionStatusById[sid]).toBe('idle');
    expect(clientB.getState().sessionStatusById[sid]).toBe('idle');
    expect(isClientShowingRunning(clientA, sid)).toBe(false);
    expect(isClientShowingRunning(clientB, sid)).toBe(false);
  });

  it('U2 + U4a (WS -> HTTP): completion arriving before HTTP receipt never leaves either client stuck running or showing stale receipt', async () => {
    const sid = 'sess-ws-http';
    const clientA = createSessionStore();
    const clientB = createSessionStore();
    const ask = makeAskApproval('ask-1', sid);
    const initialSnap = makeSnapshot({ session_id: sid });

    for (const c of [clientA, clientB]) {
      c.getState().setActiveSession(sid);
      c.getState().hydrateSession(sid, pausedTurnEvents, initialSnap);
      c.getState().setApprovals(sid, [ask]);
    }

    let resolveHttp!: (v: ResolveApprovalOutcome) => void;
    const onResolve = vi.fn(() => {
      clientA.getState().markApprovalResolving(sid, 'ask-1', 'ask_user', 'answer', 'Proceed read-only');
      return new Promise<ResolveApprovalOutcome>((resolve) => {
        resolveHttp = resolve;
      });
    });

    const { result, rerender } = renderHook(() => {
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

    let pendingSubmit!: Promise<ResolveApprovalOutcome | void>;
    act(() => {
      pendingSubmit = result.current.resolveApproval(ask, 'answer', 'Proceed read-only');
    });

    // WS completion frames arrive on BOTH clients BEFORE HTTP resolves.
    act(() => {
      for (const frame of completionFrames(sid)) {
        clientA.getState().ingestWireFrame(frame);
        clientB.getState().ingestWireFrame(frame);
      }
    });
    rerender();

    // Now HTTP resolves late with submitted receipt, followed by refreshApprovals([]).
    await act(async () => {
      resolveHttp({ status: 'submitted', message: askUserCopy('en').received });
      await pendingSubmit;
      clientA.getState().setApprovals(sid, []);
    });
    rerender();

    expect(result.current.receiptNotice).toBeNull();
    expect(clientA.getState().resolvingApprovalsBySession[sid]).toBeUndefined();
    expect(clientB.getState().resolvingApprovalsBySession[sid]).toBeUndefined();
    expect(clientA.getState().approvalsBySession[sid]).toEqual([]);
    expect(clientB.getState().approvalsBySession[sid]).toEqual([]);
    expect(isClientShowingRunning(clientA, sid)).toBe(false);
    expect(isClientShowingRunning(clientB, sid)).toBe(false);
  });

  it('U3: stale Turn-1 terminal snapshot never clears an active Turn-2 approval, while authoritative Turn-2 hydration clears resolving state', () => {
    const sid = 'sess-turn-guard';
    const client = createSessionStore();
    client.getState().hydrateSession(
      sid,
      [
        { seq: 1, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        { seq: 2, timestamp_ms: 20, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
      ],
      makeSnapshot({ session_id: sid, event_count: 2, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'completed' }),
    );
    // Live Turn 2 starts and asks user before snapshot refreshes.
    client.getState().ingestWireFrame({
      wire: 'session_event',
      session_id: sid,
      event: { seq: 3, timestamp_ms: 30, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
    });
    client.getState().ingestWireFrame({
      wire: 'session_event',
      session_id: sid,
      event: {
        seq: 4, timestamp_ms: 40, event_type: 'tool_call', text: null,
        payload: { type: 'tool_call', data: { turn: 2, step: 1, call_id: 'ask-t2', name: 'ask_user', raw_arguments: '{}' } },
      },
    });
    const askT2 = makeAskApproval('ask-t2', sid);
    client.getState().setApprovals(sid, [askT2]);
    client.getState().markApprovalResolving(sid, 'ask-t2', 'ask_user', 'answer', 'Go');
    // Stale Turn-1 snapshot must NOT clear active Turn-2 resolving state on setApprovals([]).
    client.getState().setApprovals(sid, []);
    expect(client.getState().resolvingApprovalsBySession[sid]?.['ask-t2']).toBeDefined();

    // Authoritative Turn-2 terminal hydration DOES clear it cleanly.
    client.getState().hydrateSession(
      sid,
      [{ seq: 5, timestamp_ms: 50, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } }],
      makeSnapshot({ session_id: sid, event_count: 5, current_turn: 2, pending_hitl_calls: [], last_turn_end_reason: 'completed' }),
    );
    expect(client.getState().resolvingApprovalsBySession[sid]).toBeUndefined();
    expect(isClientShowingRunning(client, sid)).toBe(false);
  });

  it('U4b: concurrent stale 409 submission on Client B preserves draft without showing running or auto-retrying', async () => {
    const sid = 'sess-concurrent';
    const clientB = createSessionStore();
    const ask = makeAskApproval('ask-1', sid);
    clientB.getState().setActiveSession(sid);
    clientB.getState().hydrateSession(sid, pausedTurnEvents, makeSnapshot({ session_id: sid }));
    clientB.getState().setApprovals(sid, [ask]);

    const onResolveB = vi.fn(async (): Promise<ResolveApprovalOutcome> => {
      clientB.getState().markApprovalResolving(sid, 'ask-1', 'ask_user', 'answer', 'Client B draft');
      clientB.getState().clearApprovalResolving(sid, 'ask-1');
      return { status: 'not_submitted', message: askUserCopy('en').notSubmittedStale };
    });

    const { result, rerender } = renderHook(() => {
      const s = clientB.getState();
      const evs = s.eventsBySession[sid] ?? [];
      const snap = s.snapshotsBySession[sid];
      return useAskUserUiState(
        sid,
        s.approvalsBySession[sid] ?? [],
        new Set(Object.keys(s.resolvingApprovalsBySession[sid] ?? {})),
        evs.length,
        'en',
        onResolveB,
        {
          lastSeq: evs.length > 0 ? evs[evs.length - 1].seq : -1,
          snapshotEventCount: snap?.event_count,
          lastTurnEndReason: snap?.last_turn_end_reason,
          pendingHitlCalls: snap?.pending_hitl_calls,
        },
      );
    });

    act(() => {
      result.current.setDraftFor('ask-1', 'Client B draft');
    });
    await act(async () => {
      await result.current.resolveApproval(ask, 'answer', 'Client B draft');
      for (const frame of completionFrames(sid)) {
        clientB.getState().ingestWireFrame(frame);
      }
    });
    rerender();

    expect(onResolveB).toHaveBeenCalledTimes(1);
    expect(result.current.draftFor('ask-1')).toBe('Client B draft');
    expect(result.current.feedbackFor('ask-1')?.tone).toBe('error');
    expect(result.current.canDismiss('ask-1')).toBe(true);
    expect(isClientShowingRunning(clientB, sid)).toBe(false);

    act(() => {
      result.current.dismiss('ask-1');
    });
    rerender();
    expect(result.current.visibleApprovals).toEqual([]);
    expect(isClientShowingRunning(clientB, sid)).toBe(false);
  });

  it('U5: inline ask_user non-HITL tool_result and sequential ask_user #2 clear ask-1 without hiding sibling tool_approval', () => {
    const sid = 'sess-inline-seq';
    const client = createSessionStore();
    const ask1 = makeAskApproval('ask-1', sid);
    const ask2 = makeAskApproval('ask-2', sid);
    const bashApproval: PendingApprovalDto = {
      call_id: 'bash-sec',
      session_id: sid,
      tool_name: 'bash',
      kind: 'tool_approval',
      reason: 'Execute command',
      raw_arguments: '{"command":"ls"}',
      options: [],
      created_at_ms: 1700000002000,
    };
    client.getState().setApprovals(sid, [ask1, bashApproval]);
    client.getState().markApprovalResolving(sid, 'ask-1', 'ask_user', 'answer', 'Step 1 ok');

    // Non-HITL tool_result for ask-1 clears only ask-1 from resolving state.
    client.getState().ingestWireFrame({
      wire: 'session_event',
      session_id: sid,
      event: {
        seq: 4,
        timestamp_ms: 150,
        event_type: 'tool_result',
        text: 'Step 1 ok',
        payload: {
          type: 'tool_result',
          data: { turn: 1, step: 1, call_id: 'ask-1', is_error: false, content: [{ kind: 'text', text: 'Step 1 ok' }] },
        },
      },
    });
    expect(client.getState().resolvingApprovalsBySession[sid]).toBeUndefined();
    expect(client.getState().approvalsBySession[sid]?.map((a) => a.call_id)).toEqual(['bash-sec']);

    // Sequential ask-2 arrives alongside sibling bash-sec.
    client.getState().setApprovals(sid, [ask2, bashApproval]);
    client.getState().ingestWireFrame({
      wire: 'projection',
      session_id: sid,
      snapshot: makeSnapshot({
        session_id: sid,
        event_count: 5,
        current_turn: 1,
        pending_hitl_calls: ['ask-2', 'bash-sec'],
        last_turn_end_reason: 'awaiting_human',
      }),
    });
    expect(client.getState().approvalsBySession[sid]?.map((a) => a.call_id)).toEqual(['ask-2', 'bash-sec']);
    expect(isClientShowingRunning(client, sid)).toBe(false);
  });

  it('P1-1 / Codex 5069420418: detects stale snapshots on paginated histories (seq > 0 and 201-event boundary) without hiding new ask-2', () => {
    const sid = 'sess-paginated';
    const client = createSessionStore();
    const ask1 = makeAskApproval('ask-1', sid);
    const ask2 = makeAskApproval('ask-2', sid);
    const staleSnap = makeSnapshot({
      session_id: sid,
      event_count: 1000,
      current_turn: 10,
      pending_hitl_calls: ['ask-1'],
      last_turn_end_reason: 'awaiting_human',
    });

    client.getState().hydrateSession(
      sid,
      [
        { seq: 998, timestamp_ms: 998, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 10 } } },
        {
          seq: 999,
          timestamp_ms: 999,
          event_type: 'tool_call',
          text: null,
          payload: { type: 'tool_call', data: { turn: 10, step: 1, call_id: 'ask-1', name: 'ask_user', raw_arguments: '{}' } },
        },
      ],
      staleSnap,
      { hasMore: true, oldestSeq: 998 },
    );
    client.getState().setApprovals(sid, [ask1]);

    // Same-turn live events advance past event_count=1000: ask-1 finishes at seq 1000, new ask-2 starts at seq 1001.
    client.getState().ingestWireFrame({
      wire: 'session_event',
      session_id: sid,
      event: {
        seq: 1000,
        timestamp_ms: 1000,
        event_type: 'tool_result',
        text: 'Proceed',
        payload: { type: 'tool_result', data: { turn: 10, step: 1, call_id: 'ask-1', is_error: false, content: [{ kind: 'text', text: 'Proceed' }] } },
      },
    });
    client.getState().ingestWireFrame({
      wire: 'session_event',
      session_id: sid,
      event: {
        seq: 1001,
        timestamp_ms: 1001,
        event_type: 'tool_call',
        text: null,
        payload: { type: 'tool_call', data: { turn: 10, step: 2, call_id: 'ask-2', name: 'ask_user', raw_arguments: '{}' } },
      },
    });
    client.getState().setApprovals(sid, [ask2]);

    // Stale projection (event_count: 1000, still listing ask-1) MUST NOT delete newer live ask-2.
    client.getState().ingestWireFrame({
      wire: 'projection',
      session_id: sid,
      snapshot: staleSnap,
    });
    expect(client.getState().approvalsBySession[sid]?.map((a) => a.call_id)).toEqual(['ask-2']);

    // Also verify the exact 201-event pagination boundary (firstSeq === 1, hasMore === true, lastSeq === 201 === event_count).
    const sid201 = 'sess-paginated-201';
    const snap201 = makeSnapshot({
      session_id: sid201,
      event_count: 201,
      current_turn: 3,
      pending_hitl_calls: ['ask-1'],
      last_turn_end_reason: 'awaiting_human',
    });
    const page200: SessionEventDto[] = Array.from({ length: 200 }, (_, i) => ({
      seq: i + 1,
      timestamp_ms: i + 1,
      event_type: 'step_start',
      text: null,
      payload: { type: 'step_start', data: { turn: 3, step: i + 1 } },
    }));
    client.getState().hydrateSession(sid201, page200, snap201, { hasMore: true, oldestSeq: 1 });
    client.getState().ingestWireFrame({
      wire: 'session_event',
      session_id: sid201,
      event: {
        seq: 201,
        timestamp_ms: 201,
        event_type: 'tool_call',
        text: null,
        payload: { type: 'tool_call', data: { turn: 3, step: 201, call_id: 'ask-2', name: 'ask_user', raw_arguments: '{}' } },
      },
    });
    client.getState().setApprovals(sid201, [makeAskApproval('ask-2', sid201)]);
    client.getState().ingestWireFrame({ wire: 'projection', session_id: sid201, snapshot: snap201 });
    expect(client.getState().approvalsBySession[sid201]?.map((a) => a.call_id)).toEqual(['ask-2']);
  });

  it('P1-2: preserves active Turn-2 tool_approval when provider reuses a historical call_id (call_0)', () => {
    const sid = 'sess-reused-call-id';
    const client = createSessionStore();
    const turn2Approval: PendingApprovalDto = {
      call_id: 'call_0',
      session_id: sid,
      tool_name: 'bash',
      kind: 'tool_approval',
      reason: 'Confirm Turn-2 command',
      raw_arguments: '{"command":"ls"}',
      options: [],
      created_at_ms: 1700000009000,
    };
    const snap = makeSnapshot({
      session_id: sid,
      event_count: 6,
      current_turn: 2,
      pending_hitl_calls: ['call_0'],
      last_turn_end_reason: 'awaiting_human',
    });

    client.getState().setApprovals(sid, [turn2Approval]);
    client.getState().hydrateSession(
      sid,
      [
        { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'read', raw_arguments: '{}' } } },
        { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
        { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
        { seq: 4, timestamp_ms: 20, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
        { seq: 5, timestamp_ms: 21, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 2, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{"command":"ls"}' } } },
      ],
      snap,
    );
    client.getState().ingestWireFrame({ wire: 'projection', session_id: sid, snapshot: snap });

    expect(client.getState().approvalsBySession[sid]?.map((a) => a.call_id)).toEqual(['call_0']);
    expect(client.getState().sessionStatusById[sid]).toBe('awaiting_approval');

    // Codex P2 5069475764: an older, previously uncached Turn-1 tool_result reusing call_0
    // arriving via out-of-order WS replay MUST NOT prune Turn-2's live approval or resolving state.
    const sidReplay = 'sess-replayed-call-0';
    const replayApproval: PendingApprovalDto = { ...turn2Approval, session_id: sidReplay };
    client.getState().hydrateSession(
      sidReplay,
      [
        { seq: 4, timestamp_ms: 20, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
        { seq: 5, timestamp_ms: 21, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 2, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{"command":"ls"}' } } },
      ],
      { ...snap, session_id: sidReplay },
    );
    client.getState().setApprovals(sidReplay, [replayApproval]);
    client.getState().ingestWireFrame({
      wire: 'session_event',
      session_id: sidReplay,
      event: {
        seq: 2,
        timestamp_ms: 12,
        event_type: 'tool_result',
        text: 'old Turn-1 ok',
        payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'old Turn-1 ok' }] } },
      },
    });
    expect(client.getState().approvalsBySession[sidReplay]?.map((a) => a.call_id)).toEqual(['call_0']);

    // Same replay must not prematurely clear active Turn-2 resolving state either.
    client.getState().markApprovalResolving(sidReplay, 'call_0', 'bash', 'approve_once');
    client.getState().ingestWireFrame({
      wire: 'session_event',
      session_id: sidReplay,
      event: {
        seq: 3,
        timestamp_ms: 13,
        event_type: 'turn_end',
        text: null,
        payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } },
      },
    });
    expect(client.getState().resolvingApprovalsBySession[sidReplay]?.['call_0']).toBeDefined();

    // Lagging projection behind completed live events must not revert sessionStatusById.
    const sidLag = 'sess-lagging-projection';
    client.getState().ingestWireFrame({
      wire: 'session_event',
      session_id: sidLag,
      event: { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
    });
    client.getState().ingestWireFrame({
      wire: 'session_event',
      session_id: sidLag,
      event: { seq: 1, timestamp_ms: 11, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
    });
    client.getState().ingestWireFrame({
      wire: 'projection',
      session_id: sidLag,
      snapshot: makeSnapshot({
        session_id: sidLag,
        event_count: 1,
        current_turn: 1,
        pending_hitl_calls: ['ask-stale'],
        last_turn_end_reason: 'awaiting_human',
      }),
    });
    expect(client.getState().sessionStatusById[sidLag]).toBe('idle');

    // Codex P2 5069508560: independent history/snapshot reads where cached history only
    // contains settled Turn-1 events (seq 0..3) while a strictly newer Turn-2 snapshot
    // (event_count: 7, current_turn: 2) explicitly lists reused pending call_0 MUST NOT
    // prune Turn-2's live approval or resolving state on projection/hydration or Turn-1 replay.
    const sidSnapAhead = 'sess-snapshot-ahead-reused-call';
    const snapAheadApproval: PendingApprovalDto = { ...turn2Approval, session_id: sidSnapAhead };
    const turn2SnapAhead = makeSnapshot({
      session_id: sidSnapAhead,
      event_count: 7,
      current_turn: 2,
      pending_hitl_calls: ['call_0'],
      last_turn_end_reason: 'awaiting_human',
    });
    const turn1SettledEvents: SessionEventDto[] = [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'read', raw_arguments: '{}' } } },
      { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
      { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
    ];
    client.getState().setApprovals(sidSnapAhead, [snapAheadApproval]);
    client.getState().hydrateSession(sidSnapAhead, turn1SettledEvents, turn2SnapAhead);
    client.getState().ingestWireFrame({
      wire: 'projection',
      session_id: sidSnapAhead,
      snapshot: turn2SnapAhead,
    });
    expect(client.getState().approvalsBySession[sidSnapAhead]?.map((a) => a.call_id)).toEqual(['call_0']);
    expect(client.getState().sessionStatusById[sidSnapAhead]).toBe('awaiting_approval');

    // Resolving Turn-2's call_0 while cached history still ends at Turn 1 must also stay intact.
    client.getState().markApprovalResolving(sidSnapAhead, 'call_0', 'bash', 'approve_once');
    client.getState().ingestWireFrame({
      wire: 'projection',
      session_id: sidSnapAhead,
      snapshot: turn2SnapAhead,
    });
    expect(client.getState().resolvingApprovalsBySession[sidSnapAhead]?.['call_0']).toBeDefined();

    // And WS replay of Turn-1 tool_result/turn_end before Turn-2 tool_call arrives must not prune.
    const sidReplayBeforeTurn2 = 'sess-replay-before-turn2-call';
    client.getState().setApprovals(sidReplayBeforeTurn2, [{ ...turn2Approval, session_id: sidReplayBeforeTurn2 }]);
    client.getState().ingestWireFrame({
      wire: 'projection',
      session_id: sidReplayBeforeTurn2,
      snapshot: { ...turn2SnapAhead, session_id: sidReplayBeforeTurn2 },
    });
    for (const ev of turn1SettledEvents) {
      client.getState().ingestWireFrame({ wire: 'session_event', session_id: sidReplayBeforeTurn2, event: ev });
    }
    expect(client.getState().approvalsBySession[sidReplayBeforeTurn2]?.map((a) => a.call_id)).toEqual(['call_0']);
  });

  it('P2-1 / P2-2 / stale replay: discontinuous gaps, reused resolving instances, late setApprovals, and old awaiting_human', () => {
    const client = createSessionStore();
    const mkBash = (sid: string, createdAtMs: number, cmd: string): PendingApprovalDto => ({
      call_id: 'call_0', session_id: sid, tool_name: 'bash', kind: 'tool_approval',
      reason: `Confirm ${cmd}`, raw_arguments: JSON.stringify({ command: cmd }),
      options: ['approve_once', 'deny'], created_at_ms: createdAtMs,
    });
    const turn1Settled: SessionEventDto[] = [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{"command":"ls"}' } } },
      { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
      { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
    ];

    // P2-1: discontinuous cache [seq 0..3, seq 6] missing Turn-2 tool_call at seq 5 while snapshot event_count=7 lists call_0
    const sidGap = 'sess-p2-1-gap';
    const turn2Snap = makeSnapshot({
      session_id: sidGap, event_count: 7, current_turn: 2,
      pending_hitl_calls: ['call_0'], last_turn_end_reason: 'awaiting_human',
    });
    const gappedEvents: SessionEventDto[] = [
      ...turn1Settled,
      { seq: 6, timestamp_ms: 26, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'awaiting_human' } } },
    ];
    client.getState().setApprovals(sidGap, [mkBash(sidGap, 2000, 'pwd')]);
    client.getState().hydrateSession(sidGap, gappedEvents, turn2Snap);
    client.getState().ingestWireFrame({ wire: 'projection', session_id: sidGap, snapshot: turn2Snap });
    expect(client.getState().approvalsBySession[sidGap]?.map((a) => a.call_id)).toEqual(['call_0']);
    client.getState().markApprovalResolving(sidGap, 'call_0', 'bash', 'approve_once');
    client.getState().ingestWireFrame({ wire: 'projection', session_id: sidGap, snapshot: turn2Snap });
    expect(client.getState().resolvingApprovalsBySession[sidGap]?.['call_0']).toBeDefined();
    // Real Turn-2 completion strictly after snapshot (seq 7..8) DOES clear resolving & approvals
    client.getState().ingestWireFrame({
      wire: 'session_event', session_id: sidGap,
      event: { seq: 7, timestamp_ms: 30, event_type: 'tool_result', text: 'done', payload: { type: 'tool_result', data: { turn: 2, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'done' }] } } },
    });
    client.getState().ingestWireFrame({
      wire: 'session_event', session_id: sidGap,
      event: { seq: 8, timestamp_ms: 31, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
    });
    expect(client.getState().resolvingApprovalsBySession[sidGap]).toBeUndefined();
    expect(client.getState().approvalsBySession[sidGap] ?? []).toHaveLength(0);
    expect(client.getState().sessionStatusById[sidGap]).toBe('idle');

    // Late stale HTTP setApprovals returning settled Turn-2 call_0@2000 must be dropped; brand-new Turn-3 call_0@3000 is preserved
    client.getState().setApprovals(sidGap, [mkBash(sidGap, 2000, 'pwd')]);
    expect(client.getState().approvalsBySession[sidGap] ?? []).toHaveLength(0);
    expect(client.getState().sessionStatusById[sidGap]).toBe('idle');
    // Old replayed Turn-1 awaiting_human event (seq 2.5 -> use fresh completed session) must not overwrite idle status
    const sidReplayAwait = 'sess-old-awaiting';
    client.getState().hydrateSession(sidReplayAwait, [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 5, timestamp_ms: 25, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
    ], makeSnapshot({ session_id: sidReplayAwait, event_count: 6, current_turn: 2, pending_hitl_calls: [], last_turn_end_reason: 'completed' }));
    client.getState().ingestWireFrame({
      wire: 'session_event', session_id: sidReplayAwait,
      event: { seq: 3, timestamp_ms: 15, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
    });
    expect(client.getState().sessionStatusById[sidReplayAwait]).toBe('idle');

    // P2-2: old Turn-1 resolving for call_0@1000 must clear when Turn-2 reuses call_0@2000
    const sidReuse = 'sess-p2-2-resolving-reuse';
    client.getState().hydrateSession(
      sidReuse,
      turn1Settled.slice(0, 2),
      makeSnapshot({ session_id: sidReuse, event_count: 2, current_turn: 1, pending_hitl_calls: ['call_0'], last_turn_end_reason: 'awaiting_human' }),
    );
    client.getState().setApprovals(sidReuse, [mkBash(sidReuse, 1000, 'ls')]);
    client.getState().markApprovalResolving(sidReuse, 'call_0', 'bash', 'approve_once');
    expect(client.getState().resolvingApprovalsBySession[sidReuse]?.['call_0']).toBeDefined();
    client.getState().setApprovals(sidReuse, [mkBash(sidReuse, 2000, 'pwd')]);
    expect(client.getState().resolvingApprovalsBySession[sidReuse]).toBeUndefined();
    expect(client.getState().approvalsBySession[sidReuse]?.[0]?.created_at_ms).toBe(2000);
    expect(client.getState().sessionStatusById[sidReuse]).toBe('awaiting_approval');
  });
});
