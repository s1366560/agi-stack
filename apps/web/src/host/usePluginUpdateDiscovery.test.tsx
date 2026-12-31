import { act, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import type { PluginUpdateCandidateDto } from '@/generated/PluginUpdateCandidateDto';
import { hostApiClient } from '@/services/hostApiClient';
import { getHostAuthToken, setHostAuthToken } from '@/services/httpBase';
import {
  resetDiscoveredPluginUpdatesForTests,
  UPDATE_DISCOVERY_INTERVAL_MS,
  UPDATE_DISCOVERY_STARTUP_MS,
  usePluginUpdateDiscovery,
} from './usePluginUpdateDiscovery';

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

const actionableCandidate: PluginUpdateCandidateDto = {
  plugin_id: 'agistack.demo',
  name: 'Demo',
  current_version: '1.0.0',
  latest_version: '1.1.0',
  index_id: 'official',
  source: 'market',
  is_major_update: false,
  signer_matches_installed: true,
  compatibility: {
    state: 'compatible',
    host_api_version: '2.0',
    required_engine: null,
    current_platform: 'linux-x64',
    reason: null,
  },
  available_versions: ['1.1.0'],
};

const blockedCandidate: PluginUpdateCandidateDto = {
  ...actionableCandidate,
  plugin_id: 'agistack.blocked',
  requires_client_upgrade: true,
};

function Harness({ enabled, generationKey }: { enabled: boolean; generationKey: string }) {
  const { actionableCount, updates } = usePluginUpdateDiscovery({ enabled, generationKey });
  return (
    <div>
      <span data-testid="count">{actionableCount}</span>
      <span data-testid="total">{updates.length}</span>
    </div>
  );
}

describe('usePluginUpdateDiscovery', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    MockBroadcastChannel.channels.clear();
    vi.stubGlobal('BroadcastChannel', MockBroadcastChannel);
    resetDiscoveredPluginUpdatesForTests();
    Object.defineProperty(document, 'hidden', { configurable: true, value: false });
    Object.defineProperty(navigator, 'onLine', { configurable: true, value: true });
    setHostAuthToken('token-superadmin');
  });

  afterEach(() => {
    resetDiscoveredPluginUpdatesForTests();
    setHostAuthToken(null);
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('makes zero requests when disabled (non-superadmin) while still honoring auth:logout broadcast', () => {
    const checkSpy = vi.spyOn(hostApiClient, 'checkPluginUpdates').mockResolvedValue([actionableCandidate]);
    const loginRequired = vi.fn();
    window.addEventListener('agistack:login-required', loginRequired);

    render(<Harness enabled={false} generationKey="g1" />);
    vi.advanceTimersByTime(UPDATE_DISCOVERY_INTERVAL_MS * 2);
    expect(checkSpy).not.toHaveBeenCalled();

    const peer = new MockBroadcastChannel('agistack:host');
    act(() => {
      peer.postMessage({ type: 'auth:logout', at: Date.now() });
    });
    expect(getHostAuthToken()).toBeNull();
    expect(loginRequired).toHaveBeenCalledTimes(1);

    peer.close();
    window.removeEventListener('agistack:login-required', loginRequired);
  });

  it('checks after 15s startup delay with refresh=false, counts only actionable updates, and polls every 60m', async () => {
    const checkSpy = vi
      .spyOn(hostApiClient, 'checkPluginUpdates')
      .mockResolvedValue([actionableCandidate, blockedCandidate]);

    render(<Harness enabled={true} generationKey="g1" />);
    expect(checkSpy).not.toHaveBeenCalled();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(UPDATE_DISCOVERY_STARTUP_MS);
    });

    expect(checkSpy).toHaveBeenCalledTimes(1);
    expect(checkSpy).toHaveBeenCalledWith(false);
    expect(screen.getByTestId('count')).toHaveTextContent('1');
    expect(screen.getByTestId('total')).toHaveTextContent('2');

    await act(async () => {
      await vi.advanceTimersByTimeAsync(UPDATE_DISCOVERY_INTERVAL_MS);
    });
    expect(checkSpy).toHaveBeenCalledTimes(2);
  });

  it('pauses when hidden or offline and silently swallows network failures', async () => {
    const checkSpy = vi
      .spyOn(hostApiClient, 'checkPluginUpdates')
      .mockRejectedValueOnce(new Error('network down'))
      .mockResolvedValue([actionableCandidate]);

    Object.defineProperty(document, 'hidden', { configurable: true, value: true });
    render(<Harness enabled={true} generationKey="g1" />);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(UPDATE_DISCOVERY_STARTUP_MS);
    });
    expect(checkSpy).not.toHaveBeenCalled();

    Object.defineProperty(document, 'hidden', { configurable: true, value: false });
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'));
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(checkSpy).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId('count')).toHaveTextContent('0');
  });

  it('deduplicates fetches via cross-tab plugins:updates broadcast and invalidates on generation change or plugins:mutated', async () => {
    const checkSpy = vi.spyOn(hostApiClient, 'checkPluginUpdates').mockResolvedValue([]);
    const ui = render(<Harness enabled={true} generationKey="g1" />);

    const peer = new MockBroadcastChannel('agistack:host');
    act(() => {
      peer.postMessage({
        type: 'plugins:updates',
        checkedAt: Date.now(),
        updates: [actionableCandidate],
      });
    });
    expect(screen.getByTestId('count')).toHaveTextContent('1');

    // Sibling tab already checked recently -> startup timer skips redundant fetch
    await act(async () => {
      await vi.advanceTimersByTimeAsync(UPDATE_DISCOVERY_STARTUP_MS);
    });
    expect(checkSpy).not.toHaveBeenCalled();

    // Assembly generation change invalidates discovered updates
    ui.rerender(<Harness enabled={true} generationKey="g2" />);
    expect(screen.getByTestId('count')).toHaveTextContent('0');

    // Re-populate via peer, then invalidate via plugins:mutated
    act(() => {
      peer.postMessage({
        type: 'plugins:updates',
        checkedAt: Date.now(),
        updates: [actionableCandidate],
      });
    });
    expect(screen.getByTestId('count')).toHaveTextContent('1');

    act(() => {
      peer.postMessage({ type: 'plugins:mutated', pluginId: 'agistack.demo', at: Date.now() });
    });
    expect(screen.getByTestId('count')).toHaveTextContent('0');
    peer.close();
  });
});
