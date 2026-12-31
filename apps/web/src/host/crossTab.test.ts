import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  broadcastHostSignal,
  subscribeHostSignals,
  type CrossTabSignal,
} from './crossTab';
import { LeaseCoordinator } from './leaseCoordinator';
import { signOut } from './rightbar/panelLeases';
import { setHostAuthToken } from '@/services/httpBase';

class MockBroadcastChannel {
  static channels = new Map<string, Set<MockBroadcastChannel>>();
  readonly name: string;
  onmessage: ((event: MessageEvent) => void) | null = null;
  private readonly listeners = new Set<(event: MessageEvent) => void>();
  closed = false;

  constructor(name: string) {
    this.name = name;
    let set = MockBroadcastChannel.channels.get(name);
    if (!set) {
      set = new Set();
      MockBroadcastChannel.channels.set(name, set);
    }
    set.add(this);
  }

  addEventListener(type: string, cb: (event: MessageEvent) => void): void {
    if (type === 'message') this.listeners.add(cb);
  }

  removeEventListener(type: string, cb: (event: MessageEvent) => void): void {
    if (type === 'message') this.listeners.delete(cb);
  }

  postMessage(data: unknown): void {
    if (this.closed) return;
    const peers = MockBroadcastChannel.channels.get(this.name);
    if (!peers) return;
    const cloned = structuredClone(data);
    for (const peer of peers) {
      if (peer === this || peer.closed) continue;
      const evt = new MessageEvent('message', { data: cloned });
      peer.onmessage?.(evt);
      for (const listener of peer.listeners) listener(evt);
    }
  }

  close(): void {
    this.closed = true;
    MockBroadcastChannel.channels.get(this.name)?.delete(this);
  }
}

describe('crossTab BroadcastChannel wrapper', () => {
  beforeEach(() => {
    MockBroadcastChannel.channels.clear();
    vi.stubGlobal('BroadcastChannel', MockBroadcastChannel);
    setHostAuthToken(null);
  });

  afterEach(() => {
    setHostAuthToken(null);
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('delivers valid host signals across sibling tabs and ignores malformed payloads', () => {
    const received: CrossTabSignal[] = [];
    const unsubscribe = subscribeHostSignals((signal) => received.push(signal));

    const peer = new MockBroadcastChannel('agistack:host');
    peer.postMessage({ type: 'auth:logout', at: 100 });
    peer.postMessage({ type: 'leases:reclaimed', pluginId: 'agistack.demo', at: 200 });
    peer.postMessage({ type: 'plugins:mutated', pluginId: 'agistack.demo', at: 300 });
    peer.postMessage({ type: 'plugins:updates', checkedAt: 400, updates: [] });
    peer.postMessage({ type: 'unknown:event', secret: 'nope' });
    peer.postMessage(null);
    peer.postMessage('raw-string');

    expect(received).toEqual([
      { type: 'auth:logout', at: 100 },
      { type: 'leases:reclaimed', pluginId: 'agistack.demo', at: 200 },
      { type: 'plugins:mutated', pluginId: 'agistack.demo', at: 300 },
      { type: 'plugins:updates', checkedAt: 400, updates: [] },
    ]);

    unsubscribe();
    peer.postMessage({ type: 'auth:logout', at: 500 });
    expect(received).toHaveLength(4);
    peer.close();
  });

  it('degrades safely to a no-op when BroadcastChannel is unsupported', () => {
    vi.stubGlobal('BroadcastChannel', undefined);
    const received: CrossTabSignal[] = [];
    const unsubscribe = subscribeHostSignals((signal) => received.push(signal));
    expect(() => broadcastHostSignal({ type: 'auth:logout', at: 1 })).not.toThrow();
    expect(received).toEqual([]);
    unsubscribe();
  });

  it('broadcasts auth:logout on signOut and triggers wake recovery on leases:reclaimed', async () => {
    const received: CrossTabSignal[] = [];
    const peer = new MockBroadcastChannel('agistack:host');
    peer.addEventListener('message', (evt) => received.push(evt.data as CrossTabSignal));
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(new Response(JSON.stringify({ ok: true }), { status: 200 })),
    );
    setHostAuthToken('test-token-signout');

    await signOut();
    expect(received.some((s) => s.type === 'auth:logout')).toBe(true);
    peer.close();

    const coordinator = new LeaseCoordinator();
    const wakeSpy = vi.spyOn(coordinator, 'triggerWakeRecovery').mockImplementation(() => {});
    const unregister = coordinator.register({
      leaseId: 'lease-1',
      onRenewed: () => {},
      onTransientError: () => {},
    });
    const sender = new MockBroadcastChannel('agistack:host');
    sender.postMessage({ type: 'leases:reclaimed', pluginId: 'agistack.demo', at: Date.now() });
    expect(wakeSpy).toHaveBeenCalledTimes(1);
    sender.close();
    unregister();
    coordinator.reset();
  });
});
