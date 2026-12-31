import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';

// Only the runtime's final receipt belongs to this turn. A raw tool call,
// message, or earlier attempt is not a delivery verdict.
export function turnDelivery(event: SessionEventDto | undefined, turn: number) {
  const payload = event?.payload;
  if (!event || payload?.type !== 'plugin_custom' ||
      payload.data.plugin_id !== 'agistack.agent-runtime' ||
      payload.data.event_type !== 'delivery.v1') return;
  const receipt = payload.data.payload;
  if (!receipt || typeof receipt !== 'object' || !('turn' in receipt) ||
      receipt.turn !== turn || !('delivery' in receipt)) return;
  const report = receipt.delivery;
  if (!report || typeof report !== 'object' || !('outcome' in report) ||
      !('remaining' in report) || !('evidence' in report)) return;
  const {outcome, remaining, evidence} = report;
  if (outcome !== 'delivered' && outcome !== 'blocked' &&
      outcome !== 'partial' && outcome !== 'unverified') return;
  if (typeof remaining !== 'string' || remaining.length > 1000 ||
      Array.from(remaining).length > 500 || (outcome === 'delivered') !== !remaining.trim()) return;
  if (!Array.isArray(evidence) || !evidence.length || evidence.length > 8 ||
      new Set(evidence).size !== evidence.length ||
      !evidence.every((seq): seq is number => Number.isSafeInteger(seq) && seq > 0 && seq < event.seq)) return;
  return { outcome, remaining, evidence } as const;
}
