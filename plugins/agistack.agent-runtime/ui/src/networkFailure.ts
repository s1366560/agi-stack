import type { TimelineBodyItem } from './timeline/timelineExtractors';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';

/** Only a structured error from the last attempt of this failed turn is actionable. */
export function failedAttempt(
  events: readonly SessionEventDto[],
  endIndex: number,
) {
  const end = events[endIndex]?.payload;
  if (end?.type !== 'turn_end' || end.data.reason !== 'error') return;
  let interruptedStep: number | undefined;
  for (let index = endIndex - 1; index >= 0; index--) {
    const payload = events[index].payload;
    switch (payload?.type) {
      case 'turn_start':
      case 'turn_end':
      case 'tool_call':
      case 'tool_result':
        return;
      case 'assistant_message':
        // The driver retains visible partial text after a failed attempt.
        if (!payload.data.interrupted || payload.data.turn !== end.data.turn ||
            interruptedStep !== undefined) return;
        interruptedStep = payload.data.step;
        break;
      case 'assistant_attempt':
        if (payload.data.turn !== end.data.turn ||
            (interruptedStep !== undefined && payload.data.step !== interruptedStep)) return;
        return { ...payload.data, ...attemptDetails(events, index, payload.data.failure?.diagnostic_id) };
    }
  }
}

// New recordings put the transport facts directly before their attempt.
// Ignore stale details from a different retry, turn, guest or partial page.
function attemptDetails(events: readonly SessionEventDto[], index: number, diagnostic?: string):
  Pick<Extract<TimelineBodyItem, {kind: 'turn_error'}>, 'failedModel' | 'httpStatus' | 'requestBytes' | 'requestSent'> | undefined {
  const previous = events[index - 1]?.payload;
  const attempt = events[index]?.payload;
  if (!diagnostic || attempt?.type !== 'assistant_attempt') return;
  if (previous?.type === 'plugin_custom' && previous.data.plugin_id === 'agistack.agent-runtime'
    && previous.data.event_type === 'model.failure.v1') {
    const raw = previous.data.payload;
    if (!raw || typeof raw !== 'object') return;
    const values = raw as Record<string, unknown>;
    if (values.diagnostic_id !== diagnostic || values.turn !== attempt.data.turn || values.step !== attempt.data.step) return;
    const bytes = values.request_bytes;
    const status = values.http_status;
    return {
      failedModel: typeof values.model === 'string' ? values.model.slice(0, 160) : undefined,
      requestBytes: typeof bytes === 'number' && Number.isSafeInteger(bytes) && bytes >= 0 ? bytes : undefined,
      httpStatus: typeof status === 'number' && Number.isInteger(status) && status >= 100 && status < 600 ? status : undefined,
      requestSent: typeof values.request_sent === 'boolean' ? values.request_sent : undefined,
    };
  }
  // Historic attempts can identify a configured model but cannot prove delivery.
  for (let i = index - 1; i >= 0; i--) {
    const prior = events[i].payload;
    if (prior?.type === 'turn_end' || prior?.type === 'turn_start') break;
    if (prior?.type === 'request_header') return { failedModel: prior.data.header.model };
  }
  return;
}

export function failedNetworkAttempt(events: readonly SessionEventDto[], endIndex: number) {
  return failedAttempt(events, endIndex)?.network_error;
}

// Legacy WS errors carry no session id. Use their diagnostic id solely for
// de-duplication. Never infer the settings target from a message or a URL.
const terminalNetworkError =
  /^(?:runtime error: llm error: )?SSRF_DENIED: code=(?:synthetic|mixed|denied|dns_error|invalid|revoked); provider=[a-z0-9_-]{1,64}; diag=(NET-[0-9A-F]{16})$/;

export function isTerminalNetworkError(message: string): boolean {
  return terminalNetworkError.test(message);
}

export function coveredByNetworkNotice(
  message: string | null,
  events?: readonly SessionEventDto[],
): boolean {
  if (!message || !events) return false;
  const id = terminalNetworkError.exec(message)?.[1];
  return !!id && events.some((event, index) =>
    event.payload?.type === 'turn_end' && failedNetworkAttempt(events, index)?.diagnostic_id === id,
  );
}
