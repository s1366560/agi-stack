import { render } from '@/integration/render';
import { act, fireEvent, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { ChatWorkbench } from '@/integration/views';
import { useSessionStore } from '@agistack/agent-runtime-ui/testing';
import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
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
});
