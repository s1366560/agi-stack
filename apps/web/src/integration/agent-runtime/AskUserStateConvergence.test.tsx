import { render } from '@/integration/render';
import { act, fireEvent, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { ChatWorkbench } from '@/integration/views';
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

const makeAsk = (sid: string, callId = 'ask-dom-1'): PendingApprovalDto => ({
  call_id: callId,
  session_id: sid,
  tool_name: 'ask_user',
  kind: 'ask_user',
  reason: 'Confirm read-only synthetic report',
  raw_arguments: '{}',
  options: ['Proceed read-only'],
  created_at_ms: 1700000001000,
});

function emitCompletedTurn(sid: string): void {
  const store = useSessionStore.getState();
  store.ingestWireFrame({
    wire: 'session_event',
    session_id: sid,
    event: { seq: 4, timestamp_ms: 200, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
  });
  store.ingestWireFrame({
    wire: 'session_event',
    session_id: sid,
    event: {
      seq: 5, timestamp_ms: 210, event_type: 'user_message', text: 'Proceed read-only',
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
      seq: 6, timestamp_ms: 220, event_type: 'assistant_message', text: 'Read-only report complete.',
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
    event: { seq: 7, timestamp_ms: 230, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
  });
  store.ingestWireFrame({
    wire: 'projection',
    session_id: sid,
    snapshot: makeSnapshot(sid, { event_count: 7, current_turn: 2, pending_hitl_calls: [], last_turn_end_reason: 'completed' }),
  });
}

describe('ChatWorkbench ask_user display-state convergence (U1, U2, U3, U6)', () => {
  afterEach(() => {
    act(() => {
      useSessionStore.getState().reset();
    });
  });

  it('U1 DOM (HTTP -> WS): displays honest receipt then clears RunningStatus and receipt on completion', async () => {
    const sid = 'sess-dom-http-ws';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        { seq: 1, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        { seq: 2, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'ask-dom-1', name: 'ask_user', raw_arguments: '{}' } } },
        { seq: 3, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
      ],
      makeSnapshot(sid),
    );
    store.setApprovals(sid, [makeAsk(sid)]);

    const onResolveApproval = vi.fn(async () => {
      useSessionStore.getState().markApprovalResolving(sid, 'ask-dom-1', 'ask_user', 'answer', 'Proceed read-only');
      return {
        status: 'submitted' as const,
        message: 'Reply received. Waiting for the session to continue; receipt alone does not mean the task is complete.',
      };
    });

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} onResolveApproval={onResolveApproval} />);
    fireEvent.click(screen.getByRole('button', { name: 'Proceed read-only' }));

    await waitFor(() => {
      expect(screen.getByTestId('hitl-question-receipt')).toBeInTheDocument();
    });
    expect(screen.getByTestId('running-status')).toBeInTheDocument();

    act(() => {
      emitCompletedTurn(sid);
    });

    await waitFor(() => {
      expect(screen.queryByTestId('running-status')).not.toBeInTheDocument();
    });
    expect(screen.queryByTestId('hitl-question-receipt')).not.toBeInTheDocument();
    expect(screen.queryByTestId('approval-card-ask-dom-1')).not.toBeInTheDocument();
    expect(screen.getByRole('textbox', { name: 'Message' })).toBeInTheDocument();
  });

  it('U2 DOM (WS -> HTTP): never shows stuck RunningStatus or stuck receipt when WS completes before HTTP resolves', async () => {
    const sid = 'sess-dom-ws-http';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        { seq: 1, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        { seq: 2, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'ask-dom-1', name: 'ask_user', raw_arguments: '{}' } } },
        { seq: 3, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
      ],
      makeSnapshot(sid),
    );
    store.setApprovals(sid, [makeAsk(sid)]);

    let settleHttp!: (v: { status: 'submitted'; message: string }) => void;
    const onResolveApproval = vi.fn(() => {
      useSessionStore.getState().markApprovalResolving(sid, 'ask-dom-1', 'ask_user', 'answer', 'Proceed read-only');
      return new Promise<{ status: 'submitted'; message: string }>((resolve) => {
        settleHttp = resolve;
      });
    });

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} onResolveApproval={onResolveApproval} />);
    fireEvent.click(screen.getByRole('button', { name: 'Proceed read-only' }));

    act(() => {
      emitCompletedTurn(sid);
    });

    await act(async () => {
      settleHttp({
        status: 'submitted',
        message: 'Reply received. Waiting for the session to continue; receipt alone does not mean the task is complete.',
      });
    });

    await waitFor(() => {
      expect(screen.queryByTestId('running-status')).not.toBeInTheDocument();
    });
    expect(screen.queryByTestId('hitl-question-receipt')).not.toBeInTheDocument();
    expect(screen.queryByTestId('approval-card-ask-dom-1')).not.toBeInTheDocument();
    expect(screen.getByRole('textbox', { name: 'Message' })).toBeInTheDocument();
  });

  it('U3 DOM: HTTP hydrateSession after missed WS turn_end clears RunningStatus cleanly', async () => {
    const sid = 'sess-dom-hydrate';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        { seq: 1, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        { seq: 2, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'ask-dom-1', name: 'ask_user', raw_arguments: '{}' } } },
        { seq: 3, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
      ],
      makeSnapshot(sid),
    );
    store.setApprovals(sid, [makeAsk(sid)]);

    const onResolveApproval = vi.fn(async () => {
      useSessionStore.getState().markApprovalResolving(sid, 'ask-dom-1', 'ask_user', 'answer', 'Proceed read-only');
      return {
        status: 'submitted' as const,
        message: 'Reply received. Waiting for the session to continue; receipt alone does not mean the task is complete.',
      };
    });

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} onResolveApproval={onResolveApproval} />);
    fireEvent.click(screen.getByRole('button', { name: 'Proceed read-only' }));

    await waitFor(() => {
      expect(screen.getByTestId('running-status')).toBeInTheDocument();
    });

    // WS missed turn_end; HTTP hydration recovers completed state.
    act(() => {
      useSessionStore.getState().hydrateSession(
        sid,
        [
          { seq: 4, timestamp_ms: 200, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
          { seq: 5, timestamp_ms: 220, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
        ],
        makeSnapshot(sid, { event_count: 5, current_turn: 2, pending_hitl_calls: [], last_turn_end_reason: 'completed' }),
      );
    });

    await waitFor(() => {
      expect(screen.queryByTestId('running-status')).not.toBeInTheDocument();
    });
    expect(screen.queryByTestId('hitl-question-receipt')).not.toBeInTheDocument();
    expect(screen.getByRole('textbox', { name: 'Message' })).toBeInTheDocument();
  });

  it('U6 DOM: preserves security tool_approval alert card and unknown-outcome safety pause without weakening controls', () => {
    const sid = 'sess-dom-sec';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        { seq: 1, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        { seq: 2, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call-unk', name: 'web_fetch', raw_arguments: '{"url":"https://example.invalid"}' } } },
        {
          seq: 3, timestamp_ms: 120, event_type: 'tool_result', text: null,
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
                code: 'TOOL_OUTCOME_UNKNOWN',
                reason: 'Outcome unconfirmed after timeout',
              },
            },
          },
        },
        { seq: 4, timestamp_ms: 130, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
      ],
      makeSnapshot(sid, { event_count: 4, current_turn: 1, pending_hitl_calls: ['bash-sec-1'], last_turn_end_reason: 'awaiting_human' }),
    );
    store.setApprovals(sid, [{
      call_id: 'bash-sec-1',
      session_id: sid,
      tool_name: 'bash',
      kind: 'tool_approval',
      reason: 'Confirm shell execution',
      raw_arguments: '{"command":"ls"}',
      options: [],
      created_at_ms: 1700000003000,
    }]);

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);

    const card = screen.getByTestId('approval-card-bash-sec-1');
    expect(card).toHaveAttribute('role', 'alert');
    expect(screen.getByRole('button', { name: /Approve Once/i })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Deny/i })).toBeInTheDocument();
    expect(screen.queryByTestId('running-status')).not.toBeInTheDocument();
  });

  it('U4 DOM (Client B observer): converges without running status or stale fallback banner even when session_event completes before projection', async () => {
    const sid = 'sess-dom-observer';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        { seq: 1, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        { seq: 2, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'ask-dom-1', name: 'ask_user', raw_arguments: '{}' } } },
        { seq: 3, timestamp_ms: 120, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'awaiting_human' } } },
      ],
      makeSnapshot(sid),
    );
    store.setApprovals(sid, [makeAsk(sid)]);

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);
    expect(screen.getByTestId('approval-card-ask-dom-1')).toBeInTheDocument();

    // Client A resolves externally; Client B receives only session_event frames BEFORE any projection or GET /approvals.
    act(() => {
      const s = useSessionStore.getState();
      s.ingestWireFrame({
        wire: 'session_event',
        session_id: sid,
        event: { seq: 4, timestamp_ms: 200, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 2 } } },
      });
      s.ingestWireFrame({
        wire: 'session_event',
        session_id: sid,
        event: {
          seq: 5, timestamp_ms: 210, event_type: 'user_message', text: 'Proceed read-only',
          payload: {
            type: 'user_message',
            data: {
              message_id: 'op-dom-obs',
              source: { kind: 'injected', producer: 'hitl_resolution|answer|ask-dom-1|ask_user' },
              content: [{ kind: 'text', text: 'Proceed read-only' }],
            },
          },
        },
      });
      s.ingestWireFrame({
        wire: 'session_event',
        session_id: sid,
        event: {
          seq: 6, timestamp_ms: 220, event_type: 'assistant_message', text: 'Observer saw completion.',
          payload: {
            type: 'assistant_message',
            data: {
              turn: 2, step: 1, content: [{ kind: 'text', text: 'Observer saw completion.' }],
              tool_calls: [], stream: [], interrupted: false,
            },
          },
        },
      });
      s.ingestWireFrame({
        wire: 'session_event',
        session_id: sid,
        event: { seq: 7, timestamp_ms: 230, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
      });
    });

    await waitFor(() => {
      expect(screen.queryByTestId('approval-card-ask-dom-1')).not.toBeInTheDocument();
    });
    expect(screen.queryByTestId('hitl-fallback-banner')).not.toBeInTheDocument();
    expect(screen.queryByTestId('running-status')).not.toBeInTheDocument();
    expect(useSessionStore.getState().sessionStatusById[sid]).toBe('idle');
    expect(screen.getByRole('textbox', { name: 'Message' })).toBeInTheDocument();
    expect(screen.getByTestId('agent-timeline')).toHaveTextContent('Observer saw completion.');
  });

  it('P1-1 DOM: paginated session same-turn completion unlocks composer without stale awaiting_human gate', async () => {
    const sid = 'sess-dom-paginated';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        { seq: 298, timestamp_ms: 100, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 10 } } },
        { seq: 299, timestamp_ms: 110, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 10, step: 1, call_id: 'ask-dom-1', name: 'ask_user', raw_arguments: '{}' } } },
      ],
      makeSnapshot(sid, { event_count: 300, current_turn: 10, pending_hitl_calls: ['ask-dom-1'], last_turn_end_reason: 'awaiting_human' }),
      { hasMore: true, oldestSeq: 298 },
    );
    store.setApprovals(sid, [makeAsk(sid)]);

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);
    expect(screen.getByTestId('approval-card-ask-dom-1')).toBeInTheDocument();

    act(() => {
      const s = useSessionStore.getState();
      s.ingestWireFrame({
        wire: 'session_event',
        session_id: sid,
        event: {
          seq: 300, timestamp_ms: 200, event_type: 'tool_result', text: 'Proceed read-only',
          payload: { type: 'tool_result', data: { turn: 10, step: 1, call_id: 'ask-dom-1', is_error: false, content: [{ kind: 'text', text: 'Proceed read-only' }] } },
        },
      });
      s.ingestWireFrame({
        wire: 'session_event',
        session_id: sid,
        event: {
          seq: 301, timestamp_ms: 210, event_type: 'assistant_message', text: 'Paginated same-turn done.',
          payload: { type: 'assistant_message', data: { turn: 10, step: 2, content: [{ kind: 'text', text: 'Paginated same-turn done.' }], tool_calls: [], stream: [], interrupted: false } },
        },
      });
      s.ingestWireFrame({
        wire: 'session_event',
        session_id: sid,
        event: { seq: 302, timestamp_ms: 220, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 10, reason: 'completed' } } },
      });
    });

    await waitFor(() => {
      expect(screen.queryByTestId('approval-card-ask-dom-1')).not.toBeInTheDocument();
    });
    expect(screen.queryByTestId('hitl-fallback-banner')).not.toBeInTheDocument();
    expect(screen.queryByTestId('running-status')).not.toBeInTheDocument();
    expect(useSessionStore.getState().sessionStatusById[sid]).toBe('idle');
    expect(screen.getByRole('textbox', { name: 'Message' })).toBeInTheDocument();
  });

  it('P2-1 DOM: discontinuous cached history (seq 0..3 + seq 6) preserves Turn-2 pending approval until real Turn-2 completion', async () => {
    const sid = 'sess-dom-p2-1-gap';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    const turn2Snap = makeSnapshot(sid, {
      event_count: 7,
      current_turn: 2,
      pending_hitl_calls: ['call_0'],
      last_turn_end_reason: 'awaiting_human',
    });
    const gappedEvents: SessionEventDto[] = [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{"command":"ls"}' } } },
      { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
      { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
      { seq: 6, timestamp_ms: 26, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'awaiting_human' } } },
    ];
    // Even before approvals HTTP loads, unresolvedHitlCalls must keep the pending fallback banner visible
    store.hydrateSession(sid, gappedEvents, turn2Snap);
    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);
    expect(screen.getByTestId('hitl-fallback-banner')).toBeInTheDocument();

    // Once Turn-2 approval arrives and projection repeats, card stays visible and does not drop
    act(() => {
      const s = useSessionStore.getState();
      s.setApprovals(sid, [{
        call_id: 'call_0', session_id: sid, tool_name: 'bash', kind: 'tool_approval',
        reason: 'Confirm Turn-2 command', raw_arguments: '{"command":"pwd"}',
        options: ['approve_once', 'deny'], created_at_ms: 2000,
      }]);
      s.ingestWireFrame({ wire: 'projection', session_id: sid, snapshot: turn2Snap });
    });
    expect(screen.getByTestId('approval-card-call_0')).toBeInTheDocument();

    // Real Turn-2 completion strictly after snapshot clears card and unlocks composer
    act(() => {
      const s = useSessionStore.getState();
      s.ingestWireFrame({
        wire: 'session_event', session_id: sid,
        event: { seq: 7, timestamp_ms: 30, event_type: 'tool_result', text: 'done', payload: { type: 'tool_result', data: { turn: 2, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'done' }] } } },
      });
      s.ingestWireFrame({
        wire: 'session_event', session_id: sid,
        event: { seq: 8, timestamp_ms: 31, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 2, reason: 'completed' } } },
      });
    });
    await waitFor(() => {
      expect(screen.queryByTestId('approval-card-call_0')).not.toBeInTheDocument();
    });
    expect(screen.queryByTestId('hitl-fallback-banner')).not.toBeInTheDocument();
    expect(screen.queryByTestId('running-status')).not.toBeInTheDocument();
    expect(screen.getByRole('textbox', { name: 'Message' })).toBeInTheDocument();
  });

  it('P2-2 DOM: old Turn-1 resolving for call_0 does not mask Turn-2 approval card or leak Turn-1 ask_user receipt', async () => {
    const sid = 'sess-dom-p2-2-reuse';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{"command":"ls"}' } } },
      ],
      makeSnapshot(sid, { event_count: 2, current_turn: 1, pending_hitl_calls: ['call_0'], last_turn_end_reason: 'awaiting_human' }),
    );
    store.setApprovals(sid, [{
      call_id: 'call_0', session_id: sid, tool_name: 'bash', kind: 'tool_approval',
      reason: 'Confirm Turn-1 ls', raw_arguments: '{"command":"ls"}',
      options: ['approve_once', 'deny'], created_at_ms: 1000,
    }]);
    store.markApprovalResolving(sid, 'call_0', 'bash', 'approve_once');

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);
    expect(screen.queryByTestId('approval-card-call_0')).not.toBeInTheDocument();

    // Turn 2 reuses call_0 with a new instance (created_at_ms=2000) while Turn-1 resolving was still present
    act(() => {
      useSessionStore.getState().setApprovals(sid, [{
        call_id: 'call_0', session_id: sid, tool_name: 'bash', kind: 'tool_approval',
        reason: 'Confirm Turn-2 pwd', raw_arguments: '{"command":"pwd"}',
        options: ['approve_once', 'deny'], created_at_ms: 2000,
      }]);
    });

    await waitFor(() => {
      expect(screen.getByTestId('approval-card-call_0')).toBeInTheDocument();
    });
    expect(screen.getByTestId('approval-card-call_0')).toHaveTextContent('Confirm Turn-2 pwd');
    expect(useSessionStore.getState().resolvingApprovalsBySession[sid]).toBeUndefined();
    expect(useSessionStore.getState().sessionStatusById[sid]).toBe('awaiting_approval');
    await waitFor(() => {
      expect(screen.queryByTestId('running-status')).not.toBeInTheDocument();
    });
  });

  it('P2-2b DOM: reused ask_user call_0 mounts fresh without leaking Turn-1 receipt, and failed submit still restores', async () => {
    const sid = 'sess-dom-ask-reuse-and-restore';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    const askTurn1: PendingApprovalDto = {
      call_id: 'call_0', session_id: sid, tool_name: 'ask_user', kind: 'ask_user',
      reason: 'Turn 1 question?', raw_arguments: '{"question":"Turn 1 question?"}',
      options: ['Alpha'], created_at_ms: 1000,
    };
    store.hydrateSession(
      sid,
      [
        { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'ask_user', raw_arguments: '{}' } } },
      ],
      makeSnapshot(sid, { event_count: 2, current_turn: 1, pending_hitl_calls: ['call_0'], last_turn_end_reason: 'awaiting_human' }),
    );
    store.setApprovals(sid, [askTurn1]);

    let failFirst = true;
    const onResolveApproval = vi.fn(async (callId: string, decision: string, text?: string) => {
      const s = useSessionStore.getState();
      s.markApprovalResolving(sid, callId, 'ask_user', decision, text);
      if (failFirst) {
        failFirst = false;
        s.clearApprovalResolving(sid, callId);
        s.setApprovals(sid, [askTurn1]);
        return { status: 'unconfirmed' as const, message: 'Network unavailable; draft kept.' };
      }
      s.setApprovals(sid, []);
      return { status: 'submitted' as const, message: 'Reply received. Waiting for the session to continue.' };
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

    // Failed submit via clearApprovalResolving must NOT mark call_0@1000 settled; card restores cleanly
    fireEvent.click(screen.getByRole('button', { name: 'Alpha' }));
    await waitFor(() => {
      expect(screen.getByTestId('approval-card-call_0')).toHaveTextContent('Network unavailable; draft kept.');
    });
    expect(useSessionStore.getState().approvalsBySession[sid]?.[0]?.created_at_ms).toBe(1000);

    // Second submit succeeds -> Turn-1 settles -> Turn-2 reuses call_0@2000 -> fresh card without Turn-1 receipt
    fireEvent.click(screen.getByRole('button', { name: 'Alpha' }));
    await waitFor(() => {
      expect(screen.getByTestId('hitl-question-receipt')).toBeInTheDocument();
    });
    act(() => {
      const s = useSessionStore.getState();
      s.ingestWireFrame({
        wire: 'session_event', session_id: sid,
        event: { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'Alpha', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'Alpha' }] } } },
      });
      s.ingestWireFrame({
        wire: 'session_event', session_id: sid,
        event: { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
      });
      // Late stale Turn-1 HTTP approval list is dropped; brand-new Turn-2 call_0@2000 is preserved
      s.setApprovals(sid, [askTurn1]);
      expect(useSessionStore.getState().approvalsBySession[sid] ?? []).toHaveLength(0);
      s.setApprovals(sid, [{
        call_id: 'call_0', session_id: sid, tool_name: 'ask_user', kind: 'ask_user',
        reason: 'Turn 2 question?', raw_arguments: '{"question":"Turn 2 question?"}',
        options: ['Beta'], created_at_ms: 2000,
      }]);
    });

    await waitFor(() => {
      expect(screen.getByTestId('approval-card-call_0')).toHaveTextContent('Turn 2 question?');
    });
    expect(screen.getByTestId('approval-card-call_0')).not.toHaveTextContent('Reply received');
    expect(screen.queryByTestId('hitl-question-receipt')).not.toBeInTheDocument();
  });

  it('Adjacent DOM: Turn-2 projection/tool_call clears stale Turn-1 resolving and preserves sibling tool_approval', async () => {
    const sid = 'sess-dom-sibling-and-turn2-clear';
    const store = useSessionStore.getState();
    store.setActiveSession(sid);
    store.hydrateSession(
      sid,
      [
        { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
        { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'ask-1', name: 'ask_user', raw_arguments: '{}' } } },
        { seq: 2, timestamp_ms: 12, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'bash-2', name: 'bash', raw_arguments: '{"command":"ls"}' } } },
      ],
      makeSnapshot(sid, { event_count: 3, current_turn: 1, pending_hitl_calls: ['ask-1', 'bash-2'], last_turn_end_reason: 'awaiting_human' }),
    );
    store.setApprovals(sid, [
      { call_id: 'ask-1', session_id: sid, tool_name: 'ask_user', kind: 'ask_user', reason: 'Pick one', raw_arguments: '{}', options: ['Go'], created_at_ms: 1000 },
      { call_id: 'bash-2', session_id: sid, tool_name: 'bash', kind: 'tool_approval', reason: 'Approve sibling bash', raw_arguments: '{"command":"ls"}', options: ['approve_once', 'deny'], created_at_ms: 1001 },
    ]);
    store.markApprovalResolving(sid, 'ask-1', 'ask_user', 'answer', 'Go');

    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />);

    // Settling ask-1 clears ONLY ask-1 and keeps sibling bash-2 visible and awaiting_approval
    act(() => {
      useSessionStore.getState().ingestWireFrame({
        wire: 'session_event', session_id: sid,
        event: { seq: 3, timestamp_ms: 13, event_type: 'tool_result', text: 'Go', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'ask-1', is_error: false, content: [{ kind: 'text', text: 'Go' }] } } },
      });
    });
    expect(useSessionStore.getState().resolvingApprovalsBySession[sid]).toBeUndefined();
    expect(screen.getByTestId('approval-card-bash-2')).toBeInTheDocument();
    expect(useSessionStore.getState().sessionStatusById[sid]).toBe('awaiting_approval');

    // Marking bash-2 resolving in Turn 1, then Turn-2 projection (current_turn=2) clears stale Turn-1 resolving even before setApprovals
    act(() => {
      const s = useSessionStore.getState();
      s.markApprovalResolving(sid, 'bash-2', 'bash', 'approve_once');
      expect(useSessionStore.getState().resolvingApprovalsBySession[sid]?.['bash-2']).toBeDefined();
      s.ingestWireFrame({
        wire: 'projection', session_id: sid,
        snapshot: makeSnapshot(sid, { event_count: 6, current_turn: 2, pending_hitl_calls: ['bash-2'], last_turn_end_reason: 'awaiting_human' }),
      });
    });
    expect(useSessionStore.getState().resolvingApprovalsBySession[sid]).toBeUndefined();
    expect(screen.getByTestId('hitl-fallback-banner')).toBeInTheDocument();
  });

  it('Codex 5069733332 & Round 5 P1/P2: delayed bound tool_call replay, parallel/steering/Turn-2-start non-poisoning, cold WS tail, and stale retained eviction', async () => {
    const store = useSessionStore.getState();

    // 1. Codex 5069733332 & P1-2: delayed replay of bound call's own tool_call must NOT supersede active resolving
    const sidDelayed = 'sess-delayed-bound-call';
    const turn2Snap = makeSnapshot(sidDelayed, {
      event_count: 7, current_turn: 2, pending_hitl_calls: ['call_0'], last_turn_end_reason: 'awaiting_human',
    });
    store.hydrateSession(sidDelayed, [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{"command":"ls"}' } } },
      { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
      { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
    ], turn2Snap);
    store.setApprovals(sidDelayed, [{
      call_id: 'call_0', session_id: sidDelayed, tool_name: 'bash', kind: 'tool_approval',
      reason: 'Confirm Turn-2 pwd', raw_arguments: '{"command":"pwd"}', options: ['approve_once'], created_at_ms: 2000,
    }]);
    store.markApprovalResolving(sidDelayed, 'call_0', 'bash', 'approve_once');
    store.ingestWireFrame({
      wire: 'session_event', session_id: sidDelayed,
      event: { seq: 5, timestamp_ms: 25, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 2, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{"command":"pwd"}' } } },
    });
    expect(useSessionStore.getState().resolvingApprovalsBySession[sidDelayed]?.['call_0']).toBeDefined();

    // 2. P1-1 Path 1 (parallel tool calls) & Path 2 (steering user_message while POST fails) must NOT blacklist live approvals
    const sidPar = 'sess-parallel-no-poison';
    const c1: PendingApprovalDto = { call_id: 'call-1', session_id: sidPar, tool_name: 'bash', kind: 'tool_approval', reason: 'c1', raw_arguments: '{}', options: ['approve_once'], created_at_ms: 1000 };
    const c2: PendingApprovalDto = { call_id: 'call-2', session_id: sidPar, tool_name: 'bash', kind: 'tool_approval', reason: 'c2', raw_arguments: '{}', options: ['approve_once'], created_at_ms: 1001 };
    store.hydrateSession(sidPar, [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call-1', name: 'bash', raw_arguments: '{}' } } },
      { seq: 2, timestamp_ms: 12, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call-2', name: 'bash', raw_arguments: '{}' } } },
    ], makeSnapshot(sidPar, { event_count: 3, current_turn: 1, pending_hitl_calls: ['call-1'], last_turn_end_reason: 'awaiting_human' }));
    store.setApprovals(sidPar, [c1, c2]);
    // Intermediate projection with only call-1 drops call-2 temporarily, must NOT blacklist call-2@1001
    store.ingestWireFrame({ wire: 'projection', session_id: sidPar, snapshot: makeSnapshot(sidPar, { event_count: 3, current_turn: 1, pending_hitl_calls: ['call-1'], last_turn_end_reason: 'awaiting_human' }) });
    store.ingestWireFrame({ wire: 'projection', session_id: sidPar, snapshot: makeSnapshot(sidPar, { event_count: 4, current_turn: 1, pending_hitl_calls: ['call-1', 'call-2'], last_turn_end_reason: 'awaiting_human' }) });
    store.setApprovals(sidPar, [c1, c2]);
    expect(useSessionStore.getState().approvalsBySession[sidPar]?.map((a) => a.call_id)).toEqual(['call-1', 'call-2']);

    // Steering user_message clearing resolving mid-flight must NOT blacklist c1@1000 when POST fails and refreshes
    store.markApprovalResolving(sidPar, 'call-1', 'bash', 'approve_once');
    store.ingestWireFrame({
      wire: 'session_event', session_id: sidPar,
      event: { seq: 4, timestamp_ms: 14, event_type: 'user_message', text: 'steer', payload: { type: 'user_message', data: { message_id: 'm-steer', source: { kind: 'user' }, content: [{ kind: 'text', text: 'steer' }] } } },
    });
    store.setApprovals(sidPar, [c1, c2]);
    expect(useSessionStore.getState().approvalsBySession[sidPar]?.map((a) => a.call_id)).toEqual(['call-1', 'call-2']);

    // 3. P1-1 Path 3: Turn-2 start snapshot ahead of Turn-1 settled history must NOT poison Turn-2 live call_0@2000
    const sidT2Start = 'sess-turn2-start-no-poison';
    store.hydrateSession(sidT2Start, [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{}' } } },
      { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
      { seq: 3, timestamp_ms: 13, event_type: 'turn_end', text: null, payload: { type: 'turn_end', data: { turn: 1, reason: 'completed' } } },
    ], makeSnapshot(sidT2Start, { event_count: 4, current_turn: 1, pending_hitl_calls: [], last_turn_end_reason: 'completed' }));
    const t2Call0: PendingApprovalDto = { call_id: 'call_0', session_id: sidT2Start, tool_name: 'bash', kind: 'tool_approval', reason: 'Turn 2', raw_arguments: '{}', options: ['approve_once'], created_at_ms: 2000 };
    store.setApprovals(sidT2Start, [t2Call0]);
    store.ingestWireFrame({ wire: 'projection', session_id: sidT2Start, snapshot: makeSnapshot(sidT2Start, { event_count: 5, current_turn: 2, pending_hitl_calls: [], last_turn_end_reason: null }) });
    expect(useSessionStore.getState().approvalsBySession[sidT2Start]?.[0]?.created_at_ms).toBe(2000);

    // 4. P2-1: Cold WS-only tail [seq 50] with event_count: 50 before hydrateSession transitions to idle cleanly
    const sidColdWs = 'sess-cold-ws-tail';
    store.ingestWireFrame({
      wire: 'projection', session_id: sidColdWs,
      snapshot: makeSnapshot(sidColdWs, { event_count: 50, current_turn: 5, pending_hitl_calls: ['ask-50'], last_turn_end_reason: 'awaiting_human' }),
    });
    store.ingestWireFrame({
      wire: 'session_event', session_id: sidColdWs,
      event: { seq: 50, timestamp_ms: 500, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 5, step: 1, call_id: 'ask-50', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
    });
    expect(useSessionStore.getState().sessionStatusById[sidColdWs]).toBe('idle');

    // 5. P2-2: Stale retained Turn-1 ask_user (failed submit) must be evicted when Turn-2 live ask_user arrives, never resurrecting on unmount
    const sidRet = 'sess-retained-evict';
    store.setActiveSession(sidRet);
    const ask1: PendingApprovalDto = { call_id: 'call_0', session_id: sidRet, tool_name: 'ask_user', kind: 'ask_user', reason: 'Old T1 question', raw_arguments: '{}', options: ['T1'], created_at_ms: 1000 };
    const ask2: PendingApprovalDto = { call_id: 'call_0', session_id: sidRet, tool_name: 'ask_user', kind: 'ask_user', reason: 'New T2 question', raw_arguments: '{}', options: ['T2'], created_at_ms: 2000 };
    store.setApprovals(sidRet, [ask1]);
    let mode: 'fail' | 'ok' = 'fail';
    const onResolve = vi.fn(async () => {
      if (mode === 'fail') {
        mode = 'ok';
        useSessionStore.getState().setApprovals(sidRet, []);
        return { status: 'unconfirmed' as const, message: 'Offline T1' };
      }
      useSessionStore.getState().setApprovals(sidRet, []);
      return { status: 'submitted' as const, message: 'Reply received.' };
    });
    render(<ChatWorkbench onSend={vi.fn()} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} onResolveApproval={onResolve} />);
    fireEvent.click(screen.getByRole('button', { name: 'T1' }));
    await waitFor(() => expect(screen.getByTestId('approval-card-call_0')).toHaveTextContent('Offline T1'));
    act(() => useSessionStore.getState().setApprovals(sidRet, [ask2]));
    await waitFor(() => expect(screen.getByTestId('approval-card-call_0')).toHaveTextContent('New T2 question'));
    fireEvent.click(screen.getByRole('button', { name: 'T2' }));
    await waitFor(() => expect(screen.queryByTestId('approval-card-call_0')).not.toBeInTheDocument());

    // 6. Round 6 P1-1: same-turn multi-step call_0 reuse (Step 1 settled at seq 1..2, Step 2 pending before seq 3)
    const sidMultiStep = 'sess-same-turn-multistep';
    store.hydrateSession(sidMultiStep, [
      { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } },
      { seq: 1, timestamp_ms: 11, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 1, call_id: 'call_0', name: 'bash', raw_arguments: '{"command":"ls"}' } } },
      { seq: 2, timestamp_ms: 12, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } },
    ], makeSnapshot(sidMultiStep, { event_count: 4, current_turn: 1, pending_hitl_calls: ['call_0'], last_turn_end_reason: 'awaiting_human' }));
    store.setApprovals(sidMultiStep, [{
      call_id: 'call_0', session_id: sidMultiStep, tool_name: 'bash', kind: 'tool_approval',
      reason: 'Step 2 pwd', raw_arguments: '{"command":"pwd"}', options: ['approve_once'], created_at_ms: 2000,
    }]);
    store.markApprovalResolving(sidMultiStep, 'call_0', 'bash', 'approve_once');
    // Step 2's own delayed tool_call at seq 3 must NOT supersede Step 2's active resolving
    store.ingestWireFrame({
      wire: 'session_event', session_id: sidMultiStep,
      event: { seq: 3, timestamp_ms: 13, event_type: 'tool_call', text: null, payload: { type: 'tool_call', data: { turn: 1, step: 2, call_id: 'call_0', name: 'bash', raw_arguments: '{"command":"pwd"}' } } },
    });
    expect(useSessionStore.getState().resolvingApprovalsBySession[sidMultiStep]?.['call_0']).toBeDefined();

    // 7. Round 6 P1-2 & Codex 5069794436: late older HTTP setApprovals (call_0@1000) during Turn-2 resolving (call_0@2000) must be rejected
    const sidLateOld = 'sess-late-older-approval';
    const oldCall0: PendingApprovalDto = { call_id: 'call_0', session_id: sidLateOld, tool_name: 'bash', kind: 'tool_approval', reason: 'Old T1', raw_arguments: '{"command":"ls"}', options: ['approve_once'], created_at_ms: 1000 };
    const newCall0: PendingApprovalDto = { call_id: 'call_0', session_id: sidLateOld, tool_name: 'bash', kind: 'tool_approval', reason: 'New T2', raw_arguments: '{"command":"pwd"}', options: ['approve_once'], created_at_ms: 2000 };
    store.setApprovals(sidLateOld, [oldCall0]);
    store.ingestWireFrame({ wire: 'session_event', session_id: sidLateOld, event: { seq: 0, timestamp_ms: 10, event_type: 'turn_start', text: null, payload: { type: 'turn_start', data: { turn: 1 } } } });
    store.ingestWireFrame({ wire: 'session_event', session_id: sidLateOld, event: { seq: 1, timestamp_ms: 11, event_type: 'tool_result', text: 'ok', payload: { type: 'tool_result', data: { turn: 1, step: 1, call_id: 'call_0', is_error: false, content: [{ kind: 'text', text: 'ok' }] } } } });
    store.ingestWireFrame({ wire: 'projection', session_id: sidLateOld, snapshot: makeSnapshot(sidLateOld, { event_count: 6, current_turn: 2, pending_hitl_calls: ['call_0'], last_turn_end_reason: 'awaiting_human' }) });
    store.setApprovals(sidLateOld, [newCall0]);
    store.markApprovalResolving(sidLateOld, 'call_0', 'bash', 'approve_once');
    // Slow Turn-1 GET /approvals returns [oldCall0@1000]: must be dropped, keeping Turn-2 resolving@2000 intact
    store.setApprovals(sidLateOld, [oldCall0]);
    expect(useSessionStore.getState().resolvingApprovalsBySession[sidLateOld]?.['call_0']?.approvalCreatedAtMs).toBe(2000);
    expect(useSessionStore.getState().approvalsBySession[sidLateOld] ?? []).toHaveLength(0);
    // Subsequent refresh returning Turn-2 live newCall0@2000 must NOT have been poisoned into settledKeys
    store.clearApprovalResolving(sidLateOld, 'call_0');
    store.setApprovals(sidLateOld, [newCall0]);
    expect(useSessionStore.getState().approvalsBySession[sidLateOld]?.[0]?.created_at_ms).toBe(2000);
  });
});
