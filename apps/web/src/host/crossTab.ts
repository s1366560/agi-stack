import type { PluginUpdateCandidateDto } from '@/generated/PluginUpdateCandidateDto';

const CHANNEL_NAME = 'agistack:host';

export type CrossTabSignal =
  | { type: 'auth:logout'; at: number }
  | { type: 'leases:reclaimed'; pluginId?: string; at: number }
  | { type: 'plugins:updates'; checkedAt: number; updates: PluginUpdateCandidateDto[] }
  | { type: 'plugins:mutated'; pluginId?: string; at: number };

type SignalListener = (signal: CrossTabSignal) => void;

const listeners = new Set<SignalListener>();
let sharedChannel: BroadcastChannel | null = null;

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value);
}

function isOptionalString(value: unknown): value is string | undefined {
  return value === undefined || typeof value === 'string';
}

function isUpdateCandidate(value: unknown): value is PluginUpdateCandidateDto {
  return (
    isRecord(value) &&
    typeof value.plugin_id === 'string' &&
    typeof value.current_version === 'string' &&
    typeof value.latest_version === 'string'
  );
}

function parseCrossTabSignal(raw: unknown): CrossTabSignal | null {
  if (!isRecord(raw) || typeof raw.type !== 'string') return null;
  switch (raw.type) {
    case 'auth:logout':
      return isFiniteNumber(raw.at) ? { type: 'auth:logout', at: raw.at } : null;
    case 'leases:reclaimed':
      return isFiniteNumber(raw.at) && isOptionalString(raw.pluginId)
        ? {
            type: 'leases:reclaimed',
            ...(raw.pluginId !== undefined ? { pluginId: raw.pluginId } : {}),
            at: raw.at,
          }
        : null;
    case 'plugins:mutated':
      return isFiniteNumber(raw.at) && isOptionalString(raw.pluginId)
        ? {
            type: 'plugins:mutated',
            ...(raw.pluginId !== undefined ? { pluginId: raw.pluginId } : {}),
            at: raw.at,
          }
        : null;
    case 'plugins:updates':
      if (!isFiniteNumber(raw.checkedAt) || !Array.isArray(raw.updates)) return null;
      if (!raw.updates.every(isUpdateCandidate)) return null;
      return {
        type: 'plugins:updates',
        checkedAt: raw.checkedAt,
        updates: raw.updates,
      };
    default:
      return null;
  }
}

function createChannel(): BroadcastChannel | null {
  if (typeof BroadcastChannel !== 'function') return null;
  try {
    return new BroadcastChannel(CHANNEL_NAME);
  } catch {
    return null;
  }
}

function handleMessage(event: MessageEvent): void {
  const signal = parseCrossTabSignal(event.data);
  if (!signal) return;
  for (const listener of listeners) {
    try {
      listener(signal);
    } catch {
      // Isolate subscriber errors
    }
  }
}

function ensureChannel(): BroadcastChannel | null {
  if (sharedChannel) return sharedChannel;
  const channel = createChannel();
  if (!channel) return null;
  channel.addEventListener('message', handleMessage);
  sharedChannel = channel;
  return channel;
}

function releaseChannelIfIdle(): void {
  if (listeners.size > 0 || !sharedChannel) return;
  try {
    sharedChannel.removeEventListener('message', handleMessage);
    sharedChannel.close();
  } catch {
    // Ignore close errors
  }
  sharedChannel = null;
}

export function broadcastHostSignal(signal: CrossTabSignal): void {
  if (sharedChannel) {
    try {
      sharedChannel.postMessage(signal);
    } catch {
      // Ignore cross-tab delivery errors
    }
    return;
  }
  const ephemeral = createChannel();
  if (!ephemeral) return;
  try {
    ephemeral.postMessage(signal);
  } catch {
    // Ignore cross-tab delivery errors
  } finally {
    try {
      ephemeral.close();
    } catch {
      // Ignore close errors
    }
  }
}

export function subscribeHostSignals(listener: SignalListener): () => void {
  listeners.add(listener);
  ensureChannel();
  let active = true;
  return () => {
    if (!active) return;
    active = false;
    listeners.delete(listener);
    releaseChannelIfIdle();
  };
}
