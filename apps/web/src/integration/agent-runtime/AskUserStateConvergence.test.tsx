import { render } from '@/integration/render';
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { ChatWorkbench } from '@/integration/views';
import { useAgentRuntime } from '@agistack/agent-runtime-ui';
import { useSessionStore } from '@agistack/agent-runtime-ui/testing';
import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { SessionSnapshotDto } from '@agistack/plugin-contracts/generated/SessionSnapshotDto';

const makeSnapshot = (sid: string, overrides: Partial<SessionSnapshotDto> = {}): SessionSnapshotDto => ({
  session_id: sid,
  event_count: 4,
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
    timestamp_ms: 105,
    event_type: 'user_message',
    text: 'Run read-only summary',
    payload: {
      type: 'user_message',
      data: { message_id: 'op-t1', source: { kind: 'user' }, content: [{ kind: 'text', text: 'Run read-only summary' }] },
    },
  },
  {
    seq: 2,
    timestamp_ms: 110,
    event_type: 'tool_call',
    text: null,
    payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: callId, name: 'ask_user', raw_arguments: '{}' } },
  },
  {
    seq: 3,
    timestamp_ms: 115,
    event_type: 'tool_result',
    text: null,
    payload: {
      type: 'tool_result',
      data: {
        turn: 1,
        step: 1,
        call_id: callId,
        is_error: true,
        content: [{ kind: 'text', text: 'Awaiting human reply' }],
        error: { name: 'ask_user', code: 'AWAITING_HUMAN', reason: 'Awaiting human reply' },
      },
    },
  },
  { seq: 4, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
];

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

describe('ChatWorkbench pure-display convergence & baseline control parity (PR-A)', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    act(() => {
      useSessionStore.getState().reset();
    });
  });

  it('Baseline control parity (Composer, Send vs Steer, Stop, per-row Retry/Fork): display projection never unlocks gated composer or alters per-row controls while fixing read-only tool pill & navigator dot', async () => {
    const sid = 'sess-dom-control-parity';
    const onSend = vi.fn();
    const onSteer = vi.fn();
    const onCancel = vi.fn();
    const onFork = vi.fn();

    // 1. Stale awaiting_human Turn 1 + Turn-2 completed snapshot carrying retained Turn-1 HITL pause card
    // (Codex 5070563623 + P3 awaiting pill):
    // - Baseline controls MUST stay identical: awaitingHuman remains true (lastTurn.status === 'awaiting_human'),
    //   so Composer textbox stays unmounted (NOT unlocked by display projection), and per-row Retry/Fork stay hidden.
    // - Pure display improves ONLY the read-only tool pill (neither .failed nor .awaiting nor tool-awaiting-pill)
    //   and TurnNavigator rail dot.
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      pausedTurnEvents('ask-parity-1'),
      makeSnapshot(sid, {
        event_count: 9,
        current_turn: 2,
        pending_hitl_calls: [],
        last_turn_end_reason: 'completed',
        tool_cards: [
          {
            call_id: 'ask-parity-1',
            name: 'ask_user',
            turn: 1,
            step: 1,
            status: 'failed',
            is_error: true,
            view: null,
          },
        ],
      }),
    );
    store.setApprovals(sid, []);

    const { unmount } = render(
      <ChatWorkbench onSend={onSend} onSteer={onSteer} onCancel={onCancel} onFork={onFork} />,
    );

    // Control parity with origin/main (#324): composer stays editable for drafting while awaiting_human,
    // yet display projection MUST NOT unlock submission or expose per-row Regenerate/Fork.
    const gatedInput = screen.getByRole('textbox', { name: 'Message' });
    fireEvent.change(gatedInput, { target: { value: 'Draft while awaiting' } });
    await act(async () => {
      fireEvent.keyDown(gatedInput, { key: 'Enter' });
    });
    expect(onSend).not.toHaveBeenCalled();
    expect(onSteer).not.toHaveBeenCalled();
    expect(screen.queryByRole('button', { name: /Regenerate|Retry/i })).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Fork/i })).not.toBeInTheDocument();

    // Read-only display improvement: expanding Turn-1 process group shows neither .failed (5070563623) nor .awaiting / tool-awaiting-pill (P3).
    const turnEl = screen.getByTestId('timeline-turn-1');
    const processToggle = turnEl.querySelector('.disclosure-header[role="button"]');
    expect(processToggle).not.toBeNull();
    fireEvent.click(processToggle!);
    const toolRow = screen.getByTestId('timeline-tool-ask-parity-1');
    expect(toolRow).not.toHaveClass('failed');
    expect(toolRow).not.toHaveClass('awaiting');
    expect(screen.queryByTestId('tool-awaiting-pill')).not.toBeInTheDocument();
    unmount();

    // 2. Active Turn 1 streaming -> composer selects Steer (not Send) and exposes Stop (onCancel), identical to baseline.
    const sidStream = 'sess-dom-steer-stop-parity';
    act(() => {
      const s = useSessionStore.getState();
      s.setActiveSession(sidStream);
      s.hydrateSession(
        sidStream,
        [
          { seq: 0, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
          {
            seq: 1, timestamp_ms: 105, event_type: 'user_message', text: 'Initial prompt',
            payload: { type: 'user_message', data: { message_id: 'op-s1', source: { kind: 'user' }, content: [{ kind: 'text', text: 'Initial prompt' }] } },
          },
        ],
        makeSnapshot(sidStream, { event_count: 2, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: null }),
      );
      s.ingestWireFrame({ wire: 'stream_frame', session_id: sidStream, frame: { frame: 'start', turn: 1, step: 1 } });
      s.flushStreamBuffer();
    });
    const { unmount: unmountStream } = render(
      <ChatWorkbench onSend={onSend} onSteer={onSteer} onCancel={onCancel} onFork={onFork} />,
    );
    const steerInput = screen.getByRole('textbox', { name: 'Message' });
    fireEvent.change(steerInput, { target: { value: 'Steer update' } });
    await act(async () => {
      fireEvent.keyDown(steerInput, { key: 'Enter' });
    });
    expect(onSteer).toHaveBeenCalledWith('Steer update');
    expect(onSend).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: /Stop/i }));
    expect(onCancel).toHaveBeenCalledTimes(1);
    unmountStream();

    // 3. Completed Turn 1 -> composer selects Send (not Steer), and per-row Regenerate (onRetry) works identically to baseline;
    // Failed Turn 2 with bound operationId suppresses per-row Retry identically to baseline (ChatWorkbench L691-715).
    const sidIdle = 'sess-dom-send-retry-parity';
    const fetchSpy = vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response(JSON.stringify({ session_id: sidIdle, operation_id: 'retry-op-1', status: 'accepted' }), {
        status: 202,
        headers: { 'Content-Type': 'application/json' },
      }),
    );
    act(() => {
      const s = useSessionStore.getState();
      s.setActiveSession(sidIdle);
      s.setSessionSummaries([
        {
          session_id: sidIdle,
          title: 'Idle parity',
          parent_session_id: null,
          agent_preset: null,
          workspace_root: null,
          pinned: false,
          archived: false,
          created_at_ms: 100,
          updated_at_ms: 220,
        },
      ]);
      s.hydrateSession(
        sidIdle,
        [
          { seq: 0, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
          {
            seq: 1, timestamp_ms: 105, event_type: 'user_message', text: 'Hello synthetic',
            payload: { type: 'user_message', data: { message_id: 'op-i1', source: { kind: 'user' }, content: [{ kind: 'text', text: 'Hello synthetic' }] } },
          },
          {
            seq: 2, timestamp_ms: 110, event_type: 'assistant_message', text: 'Synthetic reply',
            payload: { type: 'assistant_message', data: { turn: 1, step: 1, content: [{ kind: 'text', text: 'Synthetic reply' }], tool_calls: [], stream: [], interrupted: false } },
          },
          { seq: 3, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
          { seq: 4, timestamp_ms: 200, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
          {
            seq: 5, timestamp_ms: 205, event_type: 'user_message', text: 'Failed bound prompt',
            payload: { type: 'user_message', data: { message_id: 'op-f2', source: { kind: 'user' }, content: [{ kind: 'text', text: 'Failed bound prompt' }] } },
          },
          { seq: 6, timestamp_ms: 220, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'error' } } },
        ],
        makeSnapshot(sidIdle, { event_count: 7, current_turn: 2, pending_hitl_calls: [], last_turn_end_reason: 'error' }),
      );
    });
    render(<ChatWorkbench onSend={onSend} onSteer={onSteer} onCancel={onCancel} onFork={onFork} />);
    const sendInput = screen.getByRole('textbox', { name: 'Message' });
    fireEvent.change(sendInput, { target: { value: 'Next prompt' } });
    await act(async () => {
      fireEvent.keyDown(sendInput, { key: 'Enter' });
    });
    expect(onSend).toHaveBeenCalledWith('Next prompt');
    // Only Turn 1 (completed) exposes Regenerate; Turn 2 (failed with bound operationId) suppresses Retry.
    const regenButtons = screen.getAllByRole('button', { name: 'Regenerate' });
    expect(regenButtons).toHaveLength(1);
    fireEvent.click(regenButtons[0]);
    const runAgainBtn = screen.getByRole('button', { name: 'Run task again' });
    await act(async () => {
      fireEvent.click(runAgainBtn);
    });
    const retryCall = fetchSpy.mock.calls.find(([input]) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url;
      return url.includes('intent=retry');
    });
    expect(retryCall).toBeDefined();
    expect(JSON.parse(String(retryCall?.[1]?.body)).message).toBe('Hello synthetic');
  });

  it('TurnNavigator clears stale amber awaiting dot on trusted forward terminal snapshot without changing controls', () => {
    const sid = 'sess-dom-nav-dot';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        { seq: 1, timestamp_ms: 20, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
        { seq: 2, timestamp_ms: 30, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
        { seq: 3, timestamp_ms: 40, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 2, step: 1, call_id: 'ask-nav', name: 'ask_user', raw_arguments: '{}' } } },
        { seq: 4, timestamp_ms: 50, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'awaiting_human' } } },
      ],
      makeSnapshot(sid, { event_count: 8, current_turn: 2, pending_hitl_calls: [], last_turn_end_reason: 'completed' }),
    );
    store.setApprovals(sid, []);

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);
    const nav = screen.getByTestId('turn-navigator');
    expect(nav.querySelector('.turn-nav-tick.awaiting')).toBeNull();
  });

  it('M12-NOOP DOM: detached ChatWorkbench wired to default NOOP context keeps draft and shows honest not-submitted alert', async () => {
    const sid = 'sess-dom-noop';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(sid, pausedTurnEvents(), makeSnapshot(sid, { event_count: 5 }));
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

  it('M16 DOM: sibling ask_user receipts stay independent across prependOlderEvents and late historical seq growth below submit-time snapshot watermark', async () => {
    const sid = 'sess-dom-m16-watermark';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        { seq: 10, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 3 } } },
        { seq: 11, timestamp_ms: 110, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 3, reason: 'awaiting_human' } } },
      ],
      makeSnapshot(sid, { event_count: 20, current_turn: 3, pending_hitl_calls: ['ask-a', 'ask-b'], last_turn_end_reason: 'awaiting_human' }),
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
    fireEvent.click(await screen.findByRole('button', { name: 'Opt B' }));

    await waitFor(() => {
      expect(screen.getAllByTestId('hitl-question-receipt')).toHaveLength(2);
    });

    // 1. prependOlderEvents MUST NOT clear receipts.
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

    // 2. Late historical event seq 15 (< submit-time snapshot event_count 20) increases lastSeq 11 -> 15 yet MUST NOT clear receipts.
    act(() => {
      useSessionStore.getState().ingestWireFrame({
        wire: 'session_event',
        session_id: sid,
        event: { seq: 15, timestamp_ms: 150, event_type: 'step_start', text: null, payload: { type: 'step_start', data: { turn: 3, step: 2 } } },
      });
    });
    expect(screen.getAllByTestId('hitl-question-receipt')).toHaveLength(2);

    // 3. Dismissing only the first receipt leaves the second intact.
    fireEvent.click(screen.getAllByRole('button', { name: 'Dismiss' })[0]);
    expect(screen.getAllByTestId('hitl-question-receipt')).toHaveLength(1);
    expect(screen.getByTestId('hitl-question-receipt')).toHaveTextContent('Receipt for ask-b');

    // 4. Real post-watermark event seq 20 (>= 20) clears the remaining receipt cleanly.
    act(() => {
      useSessionStore.getState().ingestWireFrame({
        wire: 'session_event',
        session_id: sid,
        event: { seq: 20, timestamp_ms: 200, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 4 } } },
      });
    });
    expect(screen.queryByTestId('hitl-question-receipt')).not.toBeInTheDocument();
  });

  it('M17 + M18 DOM (display-only regression): preserves TOOL_OUTCOME_UNKNOWN ToolReview diagnostics, suppressed SupervisionPanel, disabled Retry, sibling tool_approval, and historical audit evidence', async () => {
    const sid = 'sess-dom-m17-m18';
    const receipt = {
      operation_id: 'unk-1',
      session_id: sid,
      revision: 4,
      status: 'unknown' as const,
      tool_reviews: [
        { call_id: 'call-unk', turn: 1, step: 1, seq: 4, tracking_stopped: false, evidence_chars: 0 },
      ],
    };
    const historicalReceipt = {
      operation_id: 'hist-1',
      session_id: 'sess-dom-m18-hist',
      revision: 6,
      status: 'unknown' as const,
      tool_reviews: [
        { call_id: 'call-hist', step: 1, turn: 1, seq: 4, outcome: 'verified' as const, tracking_stopped: false, evidence_chars: 14 },
      ],
    };
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes('/operations/unk-1')) {
        return new Response(JSON.stringify(receipt), { status: 200, headers: { 'Content-Type': 'application/json' } });
      }
      if (url.includes('/operations/hist-1')) {
        return new Response(JSON.stringify(historicalReceipt), { status: 200, headers: { 'Content-Type': 'application/json' } });
      }
      return new Response(JSON.stringify({}), { status: 200, headers: { 'Content-Type': 'application/json' } });
    });

    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        {
          seq: 0, timestamp_ms: 90, event_type: 'plugin_custom', text: null,
          payload: { type: 'plugin_custom', data: { plugin_id: 'agistack.agent-runtime', event_type: 'operation.bound.v1', payload: { message: 'op-unk-1', turn: 1 } } },
        },
        { seq: 1, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        {
          seq: 2, timestamp_ms: 105, event_type: 'user_message', text: 'Run read-only probe',
          payload: { type: 'user_message', data: { message_id: 'op-unk-1', source: { kind: 'user' }, content: [{ kind: 'text', text: 'Run read-only probe' }] } },
        },
        { seq: 3, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call-unk', name: 'web_fetch', raw_arguments: '{"url":"https://example.invalid"}' } } },
        {
          seq: 4, timestamp_ms: 120, event_type: 'tool_result', text: null,
          payload: {
            type: 'tool_result',
            data: {
              turn: 1, step: 1, call_id: 'call-unk', is_error: true,
              content: [{ kind: 'text', text: 'Outcome unconfirmed after timeout' }],
              error: { effect: 'unknown', name: 'web_fetch', code: 'EXECUTION_FAILED', reason: 'Outcome unconfirmed after timeout' },
            },
          },
        },
        { seq: 5, timestamp_ms: 130, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
      ],
      makeSnapshot(sid, { event_count: 8, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'completed' }),
    );
    store.setApprovals(sid, []);

    const { unmount } = render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);
    const inspectBtn = screen.getByRole('button', { name: 'Inspect tool status' });
    expect(inspectBtn).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Regenerate|Retry/i })).not.toBeInTheDocument();
    expect(screen.queryByText(/Continue supervision/i)).not.toBeInTheDocument();

    fireEvent.click(inspectBtn);
    await screen.findByText(/Outcome unconfirmed/);
    expect(screen.getByText(/will not resume or rerun tools/)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Stop tracking' })).toBeInTheDocument();
    expect(screen.queryByRole('combobox')).toBeNull();
    expect(screen.queryByText('Save review')).toBeNull();
    unmount();

    // M18: sibling tool_approval alert card + historical saved read-only ToolReview outcome.
    const sidHist = 'sess-dom-m18-hist';
    act(() => {
      const s = useSessionStore.getState();
      s.setActiveSession(sidHist);
      s.hydrateSession(
        sidHist,
        [
          {
            seq: 0, timestamp_ms: 90, event_type: 'plugin_custom', text: null,
            payload: { type: 'plugin_custom', data: { plugin_id: 'agistack.agent-runtime', event_type: 'operation.bound.v1', payload: { message: 'op-hist-1', turn: 1 } } },
          },
          { seq: 1, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
          {
            seq: 2, timestamp_ms: 105, event_type: 'user_message', text: 'Historical unknown check',
            payload: { type: 'user_message', data: { message_id: 'op-hist-1', source: { kind: 'user' }, content: [{ kind: 'text', text: 'Historical unknown check' }] } },
          },
          { seq: 3, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call-hist', name: 'web_fetch', raw_arguments: '{}' } } },
          {
            seq: 4, timestamp_ms: 120, event_type: 'tool_result', text: null,
            payload: {
              type: 'tool_result',
              data: {
                turn: 1, step: 1, call_id: 'call-hist', is_error: true,
                content: [{ kind: 'text', text: 'Historical timeout' }],
                error: { effect: 'unknown', name: 'web_fetch', code: 'TOOL_TIMEOUT', reason: 'Historical timeout' },
              },
            },
          },
          { seq: 5, timestamp_ms: 130, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'aborted' } } },
        ],
        makeSnapshot(sidHist, { event_count: 6, current_turn: 1, pending_hitl_calls: ['ask-sib', 'bash-sec-1'], last_turn_end_reason: 'awaiting_human' }),
      );
      s.setApprovals(sidHist, [
        makeAsk(sidHist, 'ask-sib', 1000),
        {
          call_id: 'bash-sec-1',
          session_id: sidHist,
          tool_name: 'bash',
          kind: 'tool_approval',
          reason: 'Confirm shell execution',
          raw_arguments: '{"command":"ls"}',
          options: [],
          created_at_ms: 1001,
        },
      ]);
    });

    const onResolve = vi.fn(async (callId: string) => {
      const s = useSessionStore.getState();
      s.setApprovals(sidHist, (s.approvalsBySession[sidHist] ?? []).filter((ap) => ap.call_id !== callId));
      return { status: 'submitted' as const, message: 'Reply received.' };
    });

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} onResolveApproval={onResolve} />);
    fireEvent.click(screen.getByRole('button', { name: 'Proceed read-only' }));
    await waitFor(() => {
      expect(screen.queryByTestId('approval-card-ask-sib')).not.toBeInTheDocument();
    });
    expect(screen.getByTestId('approval-card-bash-sec-1')).toHaveAttribute('role', 'alert');
    expect(screen.getByRole('button', { name: /Approve Once/i })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Deny/i })).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Inspect tool status' }));
    await screen.findByText(/Evidence saved · Executed as expected/);
    expect(screen.queryByRole('combobox')).toBeNull();
    expect(screen.queryByText('Stop tracking')).toBeNull();
  });

  it('Ordinary tool_approval preserves mount on same instance and isolates deny reason across new created_at_ms alongside sibling ask_user', () => {
    const sid = 'sess-ordinary-approval-key-parity';
    const onResolve = vi.fn();

    act(() => {
      const s = useSessionStore.getState();
      s.setActiveSession(sid);
      s.hydrateSession(
        sid,
        [
          { seq: 0, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
          { seq: 1, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'bash-key-1', name: 'bash', raw_arguments: '{"command":"ls"}' } } },
          { seq: 2, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
        ],
        makeSnapshot(sid, { event_count: 3, current_turn: 1, pending_hitl_calls: ['bash-key-1'], last_turn_end_reason: 'awaiting_human' }),
      );
      s.setApprovals(sid, [
        {
          call_id: 'bash-key-1',
          session_id: sid,
          tool_name: 'bash',
          kind: 'tool_approval',
          reason: 'Approve local command',
          raw_arguments: '{"command":"ls"}',
          options: [],
          created_at_ms: 1001,
        },
        makeAsk(sid, 'ask-key-1', 1002),
      ]);
    });

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} onResolveApproval={onResolve} />);
    const toolCardBefore = screen.getByTestId('approval-card-bash-key-1');
    const denyInput = within(toolCardBefore).getByRole('textbox');
    fireEvent.change(denyInput, { target: { value: 'Keep this local deny reason' } });
    expect(denyInput).toHaveValue('Keep this local deny reason');

    fireEvent.click(screen.getByRole('button',{name:'Next request'}));
    expect(toolCardBefore).not.toBeVisible();
    // Type a draft into the sibling ask_user card as well.
    const askCardBefore = screen.getByTestId('approval-card-ask-key-1');
    const askInput = within(askCardBefore).getByRole('textbox');
    fireEvent.change(askInput, { target: { value: 'Old ask_user draft' } });
    expect(askInput).toHaveValue('Old ask_user draft');

    // Refresh approvals: same created_at_ms keeps ordinary tool_approval mounted with its deny reason,
    // while ask_user reuses call_id with a newer instance created_at_ms and starts isolated.
    act(() => {
      useSessionStore.getState().setApprovals(sid, [
        {
          call_id: 'bash-key-1',
          session_id: sid,
          tool_name: 'bash',
          kind: 'tool_approval',
          reason: 'Approve local command',
          raw_arguments: '{"command":"ls"}',
          options: [],
          created_at_ms: 1001,
        },
        makeAsk(sid, 'ask-key-1', 2003),
      ]);
    });

    const toolCardSameInstance = screen.getByTestId('approval-card-bash-key-1');
    expect(toolCardSameInstance).toBe(toolCardBefore);
    expect(within(toolCardSameInstance).getByRole('textbox')).toHaveValue('Keep this local deny reason');
    const askCardAfter = screen.getByTestId('approval-card-ask-key-1');
    fireEvent.click(screen.getByRole('button',{name:'Next request'}));
    expect(within(askCardAfter).getByRole('textbox')).toHaveValue('');
    fireEvent.click(screen.getByRole('button',{name:'Previous request'}));

    // Clicking Deny passes the preserved local deny reason directly to the mocked callback.
    fireEvent.click(within(toolCardSameInstance).getByRole('button', { name: /Deny/i }));
    expect(onResolve).toHaveBeenCalledTimes(1);
    expect(onResolve).toHaveBeenCalledWith('bash-key-1', 'deny', 'Keep this local deny reason');

    // A newer tool_approval instance (reused call_id, newer created_at_ms) remounts cleanly per #324 instance binding.
    act(() => {
      useSessionStore.getState().setApprovals(sid, [
        {
          call_id: 'bash-key-1',
          session_id: sid,
          tool_name: 'bash',
          kind: 'tool_approval',
          reason: 'Approve second command',
          raw_arguments: '{"command":"pwd"}',
          options: [],
          created_at_ms: 2002,
        },
      ]);
    });
    const toolCardNewInstance = screen.getByTestId('approval-card-bash-key-1');
    expect(toolCardNewInstance).not.toBe(toolCardBefore);
    expect(within(toolCardNewInstance).getByRole('textbox')).toHaveValue('');
  });
});
