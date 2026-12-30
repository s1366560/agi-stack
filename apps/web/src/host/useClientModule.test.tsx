import { act, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';

import * as graph from './clientBootGraph';
import { useClientModule } from './useClientModule';

const id = 'demo.tick';
const rev = 'a'.repeat(64);
const moduleUrl = `/api/v1/plugins/${id}/modules/${rev}/ui/client.mjs`;

function Harness({ url, allowPinned = false }: { url: string; allowPinned?: boolean }) {
  const loaded = useClientModule(id, url, undefined, undefined, undefined, undefined, undefined, undefined, undefined, allowPinned);
  if (loaded?.error) return <div data-testid="mod-err">{loaded.error.message}</div>;
  if (loaded?.component) return <div data-testid="mod-ok">loaded</div>;
  return <div data-testid="mod-loading">loading</div>;
}

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

it('uses auth-only authorizedEntry on 90s tick without re-fetching chunks and surfaces revocation immediately', async () => {
  vi.useFakeTimers();
  const plan = {
    plugin: { plugin_id: id, rev, sandbox: true, config: {}, entries: [moduleUrl], external_imports: [], version: '1.0.0' },
    url: moduleUrl,
    scopes: {},
    ordered: [],
  };
  const planKey = graph.planCacheKey(plan);
  const loadSpy = vi.spyOn(graph, 'loadClientEntry').mockResolvedValue({
    moduleUrl,
    planKey,
    config: {},
    version: '1.0.0',
    exports: { default: () => <div>ok</div> },
  });
  const authSpy = vi.spyOn(graph, 'authorizedEntry').mockResolvedValue({
    plan,
    check: () => {},
    account: 1,
  });

  render(<Harness url={moduleUrl} />);
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
  expect(screen.getByTestId('mod-ok')).toBeVisible();
  expect(loadSpy).toHaveBeenCalledTimes(1);
  expect(authSpy).toHaveBeenCalledTimes(0);

  // Advance 90s -> runs auth-only tick (authorizedEntry called, loadClientEntry NOT called again!)
  await act(async () => {
    await vi.advanceTimersByTimeAsync(90_000);
  });
  expect(authSpy).toHaveBeenCalledTimes(1);
  expect(loadSpy).toHaveBeenCalledTimes(1);

  // Next 90s tick fails authorization (revoked) -> error surfaces immediately
  authSpy.mockRejectedValueOnce(new Error('Plugin entry is stale or unauthorized'));
  await act(async () => {
    await vi.advanceTimersByTimeAsync(90_000);
  });
  expect(screen.getByTestId('mod-err')).toHaveTextContent('Plugin entry is stale or unauthorized');
});

it('preserves pinned dirty settings across 90s ticks during hot upgrade while failing closed on revocation', async () => {
  vi.useFakeTimers();
  const plan = {
    plugin: { plugin_id: id, rev, sandbox: true, config: {}, entries: [moduleUrl], external_imports: [], version: '1.0.0' },
    url: moduleUrl,
    scopes: {},
    ordered: [],
  };
  const planKey = graph.planCacheKey(plan);
  vi.spyOn(graph, 'loadClientEntry').mockResolvedValue({
    moduleUrl,
    planKey,
    config: {},
    version: '1.0.0',
    exports: { default: () => <div>ok</div> },
  });
  const authSpy = vi.spyOn(graph, 'authorizedEntry').mockRejectedValue(
    new Error('Plugin entry is stale or unauthorized'),
  );
  const verifySpy = vi.spyOn(graph, 'verifyPluginAuthorized').mockResolvedValue(undefined);

  const { rerender } = render(<Harness url={moduleUrl} allowPinned={false} />);
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
  expect(screen.getByTestId('mod-ok')).toBeVisible();

  // Plugin hot-upgrades while dirty form is pinned: 90s tick checks live plugin auth without tearing down on rev mismatch.
  rerender(<Harness url={moduleUrl} allowPinned />);
  await act(async () => {
    await vi.advanceTimersByTimeAsync(90_000);
  });
  expect(verifySpy).toHaveBeenCalledTimes(1);
  expect(authSpy).toHaveBeenCalledTimes(0);
  expect(screen.getByTestId('mod-ok')).toBeVisible();

  // Revocation or disable still fails closed on the next tick.
  verifySpy.mockRejectedValueOnce(new Error('Plugin entry is stale or unauthorized'));
  await act(async () => {
    await vi.advanceTimersByTimeAsync(90_000);
  });
  expect(screen.getByTestId('mod-err')).toHaveTextContent('Plugin entry is stale or unauthorized');
});
