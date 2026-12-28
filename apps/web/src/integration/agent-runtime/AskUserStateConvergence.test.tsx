import { render } from '@/integration/render';
import { act, fireEvent, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { ChatWorkbench } from '@/integration/views';
import { useAgentRuntime } from '@agistack/agent-runtime-ui';
import { useSessionStore } from '@agistack/agent-runtime-ui/testing';
import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';

const makeSnapshot = (sid: string, overrides: Partial<SessionSnapshotDto> = {}): SessionSnapshotDto => ({
  session_id: sid,
  event_count: 3,
  plugin_projections: {},
  active_surface_count: 1,
  current_turn: 1,
  total_usage: { prompt_tokens: 0, completion_tokens: 0, cached_tokens: 0, cache_write_tokens: 0 },
  tool_cards: [],
  team_tasks: [],
  pending_inbox_next_turn: 0,
  pending_inbox_next_step: 0,
  pending_hitl_calls: ['ask-dom-1'],
  last_turn_end_reason: 'awaiting_human',
  ...overrides,
});

const makeAsk = (sid: string, callId = 'ask-dom-1', createdAtMs = 1700000001000): PendingApprovalDto => ({
  call_id: callId,
  session_id: sid,
  tool_name: 'ask_user',
  kind: 'ask_user',
  reason: 'Confirm read-only synthetic report',
  raw_arguments: '{}',
  options: ['Proceed read-only'],
  created_at_ms: createdAtMs,
});

const pausedTurnEvents = (callId = 'ask-dom-1'): SessionEventDto[] => [
  { seq: 0, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
  {
    seq: 1,
    timestamp_ms: 110,
    event_type: 'tool_call',
    text: null,
    payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: callId, name: 'ask_user', raw_arguments: '{}' } },
  },
  { seq: 2, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
];

function emitCompletedTurn(sid: string): void {
  const store = useSessionStore.getState();
  store.ingestWireFrame({
    wire: 'session_event',
    session_id: sid,
    event: { seq: 3, timestamp_ms: 200, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
  });
  store.ingestWireFrame({
    wire: 'session_event',
    session_id: sid,
    event: {
      seq: 4, timestamp_ms: 210, event_type: 'user_message', text: 'Proceed read-only',
      payload: {
        type: 'user_message',
        data: {
          message_id: 'op-dom-1',
          source: { kind: 'injected', producer: 'hitl_resolution|answer|ask-dom-1|ask_user' },
          content: [{ kind: 'text', text: 'Proceed read-only' }],
        },
      },
    },
  });
  store.ingestWireFrame({
    wire: 'session_event',
    session_id: sid,
    event: {
      seq: 5, timestamp_ms: 220, event_type: 'assistant_message', text: 'Read-only report complete.',
      payload: {
        type: 'assistant_message',
        data: {
          turn: 2, step: 1, content: [{ kind: 'text', text: 'Read-only report complete.' }],
          tool_calls: [], stream: [], interrupted: false,
        },
      },
    },
  });
  store.ingestWireFrame({
    wire: 'session_event',
    session_id: sid,
    event: { seq: 6, timestamp_ms: 230, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
  });
  store.ingestWireFrame({
    wire: 'projection',
    session_id: sid,
    snapshot: makeSnapshot(sid, { event_count: 7, current_turn: 2, pending_hitl_calls: [], last_turn_end_reason: 'completed' }),
  });
  store.setApprovals(sid, []);
}

function DetachedNoopWorkbench() {
  const runtime = useAgentRuntime();
  return (
    <ChatWorkbench
      onSend={vi.fn()}
      onSteer={vi.fn()}
      onCancel={vi.fn()}
      onFork={vi.fn()}
      onResolveApproval={runtime.handleResolveApproval}
    />
  );
}

describe('ChatWorkbench pure-display convergence and UNKNOWN/sibling DOM zero-regression (PR-A)', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    act(() => {
      useSessionStore.getState().reset();
    });
  });

  it('U1 + U2 DOM (HTTP -> WS and WS -> HTTP): displays honest receipt then clears RunningStatus cleanly', async () => {
    for (const order of ['http-ws', 'ws-http'] as const) {
      const sid = `sess-dom-${order}`;
      const store = useSessionStore.getState();
      store.setActiveSession(sid);
      store.hydrateSession(sid, pausedTurnEvents(), makeSnapshot(sid));
      store.setApprovals(sid, [makeAsk(sid)]);

      let settleHttp!: (v: { status: 'submitted'; message: string }) => void;
      const onResolveApproval = vi.fn(() => {
        useSessionStore.getState().markApprovalResolving(sid, 'ask-dom-1', 'ask_user', 'answer', 'Proceed read-only');
        return new Promise<{ status: 'submitted'; message: string }>((resolve) => {
          settleHttp = resolve;
        });
      });

      const { unmount } = render(
        <ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} onResolveApproval={onResolveApproval} />,
      );
      fireEvent.click(screen.getByRole('button', { name: 'Proceed read-only' }));

      if (order === 'http-ws') {
        await act(async () => {
          settleHttp({
            status: 'submitted',
            message: 'Reply received. Waiting for the session to continue; receipt alone does not mean the task is complete.',
          });
        });
        await waitFor(() => {
          expect(screen.getByTestId('hitl-question-receipt')).toBeInTheDocument();
        });
        expect(screen.getByTestId('running-status')).toBeInTheDocument();
      }

      act(() => {
        emitCompletedTurn(sid);
      });

      if (order === 'ws-http') {
        await act(async () => {
          settleHttp({
            status: 'submitted',
            message: 'Reply received. Waiting for the session to continue; receipt alone does not mean the task is complete.',
          });
        });
      }

      await waitFor(() => {
        expect(screen.queryByTestId('running-status')).not.toBeInTheDocument();
      });
      expect(screen.queryByTestId('hitl-question-receipt')).not.toBeInTheDocument();
      expect(screen.queryByTestId('approval-card-ask-dom-1')).not.toBeInTheDocument();
      expect(screen.getByRole('textbox', { name: 'Message' })).toBeInTheDocument();
      unmount();
    }
  });

  it('M12-NOOP DOM: detached ChatWorkbench wired to default NOOP context keeps draft and shows honest not-submitted alert', async () => {
    const sid = 'sess-dom-noop';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(sid, pausedTurnEvents(), makeSnapshot(sid));
    store.setApprovals(sid, [makeAsk(sid)]);

    render(<DetachedNoopWorkbench />);
    const input = screen.getByLabelText('Your reply');
    fireEvent.change(input, { target: { value: 'Preserved detached draft' } });
    fireEvent.click(screen.getByRole('button', { name: /Submit Answer/i }));

    await waitFor(() => {
      expect(screen.getByTestId('hitl-question-feedback')).toHaveAttribute('role', 'alert');
    });
    expect(screen.getByTestId('hitl-question-feedback')).toHaveTextContent('Your reply was not sent and your draft is kept');
    expect(screen.getByLabelText('Your reply')).toHaveValue('Preserved detached draft');
    expect(screen.queryByTestId('hitl-question-receipt')).not.toBeInTheDocument();
  });

  it('M13 + M14 DOM: trusted forward terminal snapshot unlocks stale timeline waiting cue, while gapped cache and live approvals preserve waiting gate', async () => {
    const sid = 'sess-dom-m13';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      pausedTurnEvents(),
      makeSnapshot(sid, { event_count: 5, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'completed' }),
    );
    store.setApprovals(sid, []);

    const { unmount } = render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);
    expect(screen.getByRole('textbox', { name: 'Message' })).toBeInTheDocument();
    expect(screen.queryByTestId('hitl-fallback-banner')).not.toBeInTheDocument();
    expect(screen.queryByTestId('running-status')).not.toBeInTheDocument();

    // If a live approval card is present alongside an older terminal snapshot, composer MUST remain gated (Codex 5069883229 guard).
    act(() => {
      useSessionStore.getState().setApprovals(sid, [makeAsk(sid, 'ask-live-2', 2000)]);
    });
    expect(screen.getByTestId('approval-card-ask-live-2')).toBeInTheDocument();
    expect(screen.queryByRole('textbox', { name: 'Message' })).not.toBeInTheDocument();
    unmount();

    // Discontinuous gapped history [seq 0, 1, 4] MUST NOT clear stale waiting cue.
    const sidGap = 'sess-dom-m13-gap';
    act(() => {
      const s = useSessionStore.getState();
      s.setActiveSession(sidGap);
      s.hydrateSession(
        sidGap,
        [pausedTurnEvents()[0], pausedTurnEvents()[1], { ...pausedTurnEvents()[2], seq: 4 }],
        makeSnapshot(sidGap, { event_count: 8, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'completed' }),
      );
      s.setApprovals(sidGap, []);
    });
    const { unmount: unmountGap } = render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);
    expect(screen.queryByRole('textbox', { name: 'Message' })).not.toBeInTheDocument();
    unmountGap();

    // Codex P2 5070563623: Turn-2 completed snapshot arriving before Turn-2 events while retaining Turn-1's
    // AWAITING_HUMAN pause tool_card (status='failed', is_error=true from builtin.rs) MUST settle neutrally
    // and unlock composer without displaying a failed error indicator.
    const sidPauseCard = 'sess-dom-m13-hitl-pause-card';
    act(() => {
      const s = useSessionStore.getState();
      s.setActiveSession(sidPauseCard);
      s.hydrateSession(
        sidPauseCard,
        [
          { seq: 0, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
          { seq: 1, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'ask-dom-p2', name: 'ask_user', raw_arguments: '{}' } } },
          {
            seq: 2, timestamp_ms: 115, event_type: 'tool_result', text: null,
            payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'ask-dom-p2', is_error: true, content: [], error: { name: 'ask_user', code: 'AWAITING_HUMAN', reason: 'Awaiting human' } } },
          },
          { seq: 3, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
        ],
        makeSnapshot(sidPauseCard, {
          event_count: 8,
          current_turn: 2,
          pending_hitl_calls: [],
          last_turn_end_reason: 'completed',
          tool_cards: [
            { call_id: 'ask-dom-p2', name: 'ask_user', turn: 1, step: 1, status: 'failed', is_error: true, view: null },
          ],
        }),
      );
      s.setApprovals(sidPauseCard, []);
    });
    const { unmount: unmountPause } = render(
      <ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />,
    );
    expect(screen.getByRole('textbox', { name: 'Message' })).toBeInTheDocument();
    const turnEl = screen.getByTestId('timeline-turn-1');
    const processToggle = turnEl.querySelector('.disclosure-header[role="button"]');
    expect(processToggle).not.toBeNull();
    fireEvent.click(processToggle!);
    const toolRow = screen.getByTestId('timeline-tool-ask-dom-p2');
    expect(toolRow).not.toHaveClass('failed');
    expect(toolRow).not.toHaveClass('awaiting');
    unmountPause();

    // M14: Active Turn-2 stream frame over stale Turn-1 awaiting_human snapshot displays running status cleanly.
    const sidStream = 'sess-dom-m14-stream';
    act(() => {
      const s = useSessionStore.getState();
      s.setActiveSession(sidStream);
      s.hydrateSession(sidStream, pausedTurnEvents(), makeSnapshot(sidStream, { pending_hitl_calls: [] }));
      s.setApprovals(sidStream, []);
      s.ingestWireFrame({
        wire: 'stream_frame',
        session_id: sidStream,
        frame: { frame: 'start', turn: 2, step: 1 },
      });
      s.flushStreamBuffer();
    });
    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);
    expect(useSessionStore.getState().sessionStatusById[sidStream]).toBe('running');
    expect(screen.getByTestId('running-status')).toBeInTheDocument();
  });

  it('M15 + M4 DOM: Turn-2 turn_start clears obsolete Turn-1 fallback banner while middle gaps keep Turn-2 fallback banner visible', async () => {
    const sid = 'sess-dom-m15';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(sid, pausedTurnEvents('ask-t1'), makeSnapshot(sid, { pending_hitl_calls: ['ask-t1'] }));
    store.setApprovals(sid, []);

    const { unmount } = render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);
    expect(screen.getByTestId('hitl-fallback-banner')).toBeInTheDocument();

    // Turn 2 starts -> clears obsolete Turn-1 pending_hitl_calls fallback banner cleanly.
    act(() => {
      const s = useSessionStore.getState();
      s.ingestWireFrame({
        wire: 'session_event',
        session_id: sid,
        event: { seq: 3, timestamp_ms: 200, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
      });
      s.ingestWireFrame({
        wire: 'session_event',
        session_id: sid,
        event: { seq: 4, timestamp_ms: 210, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
      });
    });
    expect(screen.queryByTestId('hitl-fallback-banner')).not.toBeInTheDocument();
    expect(screen.getByRole('textbox', { name: 'Message' })).toBeInTheDocument();
    expect(useSessionStore.getState().sessionStatusById[sid]).toBe('idle');
    unmount();

    // M4 middle gap: [seq 0..3, seq 6] keeps Turn-2 fallback banner visible until post-snapshot seq 7..8 completes.
    const sidGap = 'sess-dom-m4-gap';
    const turn2Snap = makeSnapshot(sidGap, {
      event_count: 7,
      current_turn: 2,
      pending_hitl_calls: ['call_0'],
      last_turn_end_reason: 'awaiting_human',
    });
    act(() => {
      const s = useSessionStore.getState();
      s.setActiveSession(sidGap);
      s.hydrateSession(
        sidGap,
        [
          { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
          { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{}' } } },
          { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
          { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
          { seq: 6, timestamp_ms: 26, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'awaiting_human' } } },
        ],
        turn2Snap,
      );
    });
    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);
    expect(screen.getByTestId('hitl-fallback-banner')).toBeInTheDocument();

    act(() => {
      const s = useSessionStore.getState();
      s.ingestWireFrame({
        wire: 'session_event',
        session_id: sidGap,
        event: { seq: 7, timestamp_ms: 30, event_type: 'tool_result', text: 'done', payload: { type: 'tool_result', data: { turn: 2, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'done' }] } } },
      });
      s.ingestWireFrame({
        wire: 'session_event',
        session_id: sidGap,
        event: { seq: 8, timestamp_ms: 31, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
      });
    });
    expect(screen.queryByTestId('hitl-fallback-banner')).not.toBeInTheDocument();
    expect(screen.getByRole('textbox', { name: 'Message' })).toBeInTheDocument();
  });

  it('M16 DOM: sibling ask_user receipts stay independent across prependOlderEvents and reused call_id mounts fresh', async () => {
    const sid = 'sess-dom-m16';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        { seq: 10, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 3 } } },
        { seq: 11, timestamp_ms: 110, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 3, reason: 'awaiting_human' } } },
      ],
      makeSnapshot(sid, { event_count: 12, current_turn: 3, pending_hitl_calls: ['ask-a', 'ask-b'], last_turn_end_reason: 'awaiting_human' }),
      { hasMore: true, oldestSeq: 10 },
    );
    const askA = { ...makeAsk(sid, 'ask-a', 1000), options: ['Opt A'] };
    const askB = { ...makeAsk(sid, 'ask-b', 1001), options: ['Opt B'] };
    store.setApprovals(sid, [askA, askB]);

    const onResolveApproval = vi.fn(async (callId: string) => {
      const s = useSessionStore.getState();
      const remaining = (s.approvalsBySession[sid] ?? []).filter((ap) => ap.call_id !== callId);
      s.setApprovals(sid, remaining);
      return {
        status: 'submitted' as const,
        message: `Receipt for ${callId}: waiting for session to continue.`,
      };
    });

    render(
      <ChatWorkbench
        onSend={vi.fn()}
        onSteer={vi.fn()}
        onCancel={vi.fn()}
        onFork={vi.fn()}
        onResolveApproval={onResolveApproval}
      />,
    );

    fireEvent.click(screen.getByRole('button', { name: 'Opt A' }));
    fireEvent.click(screen.getByRole('button', { name: 'Opt B' }));

    await waitFor(() => {
      expect(screen.getAllByTestId('hitl-question-receipt')).toHaveLength(2);
    });

    // Loading older history pages must NOT falsely dismiss either receipt.
    act(() => {
      useSessionStore.getState().prependOlderEvents(
        sid,
        [
          { seq: 8, timestamp_ms: 80, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
          { seq: 9, timestamp_ms: 90, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
        ],
        { hasMore: false, oldestSeq: 8 },
      );
    });
    expect(screen.getAllByTestId('hitl-question-receipt')).toHaveLength(2);

    // Dismissing only the first receipt preserves the second.
    fireEvent.click(screen.getAllByRole('button', { name: 'Dismiss' })[0]);
    expect(screen.getAllByTestId('hitl-question-receipt')).toHaveLength(1);
    expect(screen.getByTestId('hitl-question-receipt')).toHaveTextContent('Receipt for ask-b');

    // Reusing `ask-b` at created_at_ms=2000 mounts fresh without leaking old receipt.
    act(() => {
      useSessionStore.getState().setApprovals(sid, [
        { ...makeAsk(sid, 'ask-b', 2000), reason: 'Fresh Turn-4 prompt', options: ['Opt B2'] },
      ]);
    });
    await waitFor(() => {
      expect(screen.getByTestId('approval-card-ask-b')).toHaveTextContent('Fresh Turn-4 prompt');
    });
    expect(screen.queryByTestId('hitl-question-receipt')).not.toBeInTheDocument();
  });

  it('M17 DOM (display-only regression): keeps TOOL_OUTCOME_UNKNOWN stopped, renders visible read-only ToolReview diagnostics, suppresses SupervisionPanel, and disables Retry', async () => {
    const sid = 'sess-dom-m17-unknown';
    const receipt = {
      operation_id: 'unk-1',
      session_id: sid,
      revision: 4,
      status: 'unknown' as const,
      tool_reviews: [
        {
          call_id: 'call-unk',
          turn: 1,
          step: 1,
          seq: 4,
          tracking_stopped: false,
          evidence_chars: 0,
        },
      ],
    };
    const fetchSpy = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes('/operations/unk-1')) {
        return new Response(JSON.stringify(receipt), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({}), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        {
          seq: 0,
          timestamp_ms: 90,
          event_type: 'plugin_custom',
          text: null,
          payload: {
            type: 'plugin_custom',
            data: {
              plugin_id: 'agistack.agent-runtime',
              event_type: 'operation.bound.v1',
              payload: { message: 'op-unk-1', turn: 1 },
            },
          },
        },
        { seq: 1, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        {
          seq: 2,
          timestamp_ms: 105,
          event_type: 'user_message',
          text: 'Run read-only probe',
          payload: {
            type: 'user_message',
            data: { message_id: 'op-unk-1', source: { kind: 'user' }, content: [{ kind: 'text', text: 'Run read-only probe' }] },
          },
        },
        {
          seq: 3,
          timestamp_ms: 110,
          event_type: 'tool_call',
          text: null,
          payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call-unk', name: 'web_fetch', raw_arguments: '{"url":"https://example.invalid"}' } },
        },
        {
          seq: 4,
          timestamp_ms: 120,
          event_type: 'tool_result',
          text: null,
          payload: {
            type: 'tool_result',
            data: {
              turn: 1,
              step: 1,
              call_id: 'call-unk',
              is_error: true,
              content: [{ kind: 'text', text: 'Outcome unconfirmed after timeout' }],
              error: {
                effect: 'unknown',
                name: 'web_fetch',
                code: 'EXECUTION_FAILED',
                reason: 'Outcome unconfirmed after timeout',
              },
            },
          },
        },
        { seq: 5, timestamp_ms: 130, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
      ],
      makeSnapshot(sid, { event_count: 8, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'completed' }),
    );
    store.setApprovals(sid, []);

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);

    // Uncertain turn MUST stay paused/stopped with visible ToolReview, NOT promoted to completed or SupervisionPanel.
    const inspectBtn = screen.getByRole('button', { name: 'Inspect tool status' });
    expect(inspectBtn).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Retry/i })).not.toBeInTheDocument();
    expect(screen.queryByText(/Continue supervision/i)).not.toBeInTheDocument();

    fireEvent.click(inspectBtn);
    await screen.findByText(/Outcome unconfirmed/);
    expect(screen.getByText(/will not resume or rerun tools/)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Stop tracking' })).toBeInTheDocument();
    expect(screen.queryByRole('combobox')).toBeNull();
    expect(screen.queryByText('Save review')).toBeNull();
    expect(fetchSpy).toHaveBeenCalled();
  });

  it('M18 DOM (display-only regression): preserves sibling tool_approval alert card and historical saved ToolReview audit evidence', async () => {
    const sid = 'sess-dom-m18-sibling-history';
    const historicalReceipt = {
      operation_id: 'hist-1',
      session_id: sid,
      revision: 6,
      status: 'unknown' as const,
      tool_reviews: [
        {
          call_id: 'call-hist',
          step: 1,
          turn: 1,
          seq: 4,
          outcome: 'verified' as const,
          tracking_stopped: false,
          evidence_chars: 14,
        },
      ],
    };
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes('/operations/hist-1')) {
        return new Response(JSON.stringify(historicalReceipt), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({}), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        {
          seq: 0,
          timestamp_ms: 90,
          event_type: 'plugin_custom',
          text: null,
          payload: {
            type: 'plugin_custom',
            data: {
              plugin_id: 'agistack.agent-runtime',
              event_type: 'operation.bound.v1',
              payload: { message: 'op-hist-1', turn: 1 },
            },
          },
        },
        { seq: 1, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        {
          seq: 2,
          timestamp_ms: 105,
          event_type: 'user_message',
          text: 'Historical unknown check',
          payload: {
            type: 'user_message',
            data: { message_id: 'op-hist-1', source: { kind: 'user' }, content: [{ kind: 'text', text: 'Historical unknown check' }] },
          },
        },
        { seq: 3, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call-hist', name: 'web_fetch', raw_arguments: '{}' } } },
        {
          seq: 4,
          timestamp_ms: 120,
          event_type: 'tool_result',
          text: null,
          payload: {
            type: 'tool_result',
            data: {
              turn: 1,
              step: 1,
              call_id: 'call-hist',
              is_error: true,
              content: [{ kind: 'text', text: 'Historical timeout' }],
              error: { effect: 'unknown', name: 'web_fetch', code: 'TOOL_TIMEOUT', reason: 'Historical timeout' },
            },
          },
        },
        { seq: 5, timestamp_ms: 130, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'aborted' } } },
      ],
      makeSnapshot(sid, { event_count: 6, current_turn: 1, pending_hitl_calls: ['ask-sib', 'bash-sec-1'], last_turn_end_reason: 'awaiting_human' }),
    );
    store.setApprovals(sid, [
      makeAsk(sid, 'ask-sib', 1000),
      {
        call_id: 'bash-sec-1',
        session_id: sid,
        tool_name: 'bash',
        kind: 'tool_approval',
        reason: 'Confirm shell execution',
        raw_arguments: '{"command":"ls"}',
        options: [],
        created_at_ms: 1001,
      },
    ]);

    const onResolve = vi.fn(async (callId: string) => {
      const s = useSessionStore.getState();
      s.setApprovals(sid, (s.approvalsBySession[sid] ?? []).filter((ap) => ap.call_id !== callId));
      return { status: 'submitted' as const, message: 'Reply received.' };
    });

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} onResolveApproval={onResolve} />);

    // Answering sibling ask_user leaves tool_approval card and controls completely intact.
    fireEvent.click(screen.getByRole('button', { name: 'Proceed read-only' }));
    await waitFor(() => {
      expect(screen.queryByTestId('approval-card-ask-sib')).not.toBeInTheDocument();
    });
    const secCard = screen.getByTestId('approval-card-bash-sec-1');
    expect(secCard).toHaveAttribute('role', 'alert');
    expect(screen.getByRole('button', { name: /Approve Once/i })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Deny/i })).toBeInTheDocument();
    expect(screen.queryByTestId('running-status')).not.toBeInTheDocument();

    // Historical saved ToolReview outcome remains inspectable read-only.
    fireEvent.click(screen.getByRole('button', { name: 'Inspect tool status' }));
    await screen.findByText(/Evidence saved · Executed as expected/);
    expect(screen.queryByRole('combobox')).toBeNull();
    expect(screen.queryByText('Stop tracking')).toBeNull();
  });
});
