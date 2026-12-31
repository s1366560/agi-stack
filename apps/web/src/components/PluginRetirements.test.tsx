import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';

import { PluginRetirements } from './PluginRetirements';
import { hostApiClient } from '@/services/hostApiClient';
import { setHostAuthToken } from '@/services/httpBase';

const row = {
  plugin_id: 'demo.metrics', version: '1.0.0', state: 'retained', generation: 'first',
  data_scope: 'plugin_kv_all_local_tenants', tenants: 2, keys: 4,
};

afterEach(() => vi.restoreAllMocks());

it('previews retained data on demand and binds explicit confirmation to the exact installation', async () => {
  const preview = vi.spyOn(hostApiClient, 'pluginRetirements')
    .mockResolvedValueOnce([row]).mockResolvedValue([]);
  const remove = vi.spyOn(hostApiClient, 'deletePluginData').mockResolvedValue(true);
  render(<PluginRetirements />);
  expect(preview).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText('Review retained data and cleanup'));
  const action = await screen.findByText('Delete retained data');
  fireEvent.click(action);
  const dialog = screen.getByRole('dialog', { name: /demo.metrics/ });
  expect(dialog).toHaveTextContent('all 4 stored keys for demo.metrics across 2 tenants');
  fireEvent.click(within(dialog).getByText('Cancel'));
  expect(remove).not.toHaveBeenCalled();
  fireEvent.click(action);
  fireEvent.click(within(screen.getByRole('dialog')).getByText('Delete retained data'));
  expect(await screen.findByText('No retained data or pending cleanup.')).toBeVisible();
  expect(remove).toHaveBeenCalledWith('demo.metrics', {
    confirm_plugin_id: 'demo.metrics', generation: 'first', expected_tenants: 2, expected_keys: 4,
  });
});

it('offers retry for pending cleanup and no delete for inaccessible or quarantined data', async () => {
  vi.spyOn(hostApiClient, 'pluginRetirements').mockResolvedValue([
    { ...row, state: 'cleanup_pending', keys: null, tenants: null },
    { ...row, plugin_id: 'demo.missing', state: 'quarantined', generation: null },
    { ...row, plugin_id: 'demo.unknown', data_scope: 'unknown' },
  ]);
  const retry = vi.spyOn(hostApiClient, 'retryPluginRetirement').mockRejectedValue(new Error('busy'));
  render(<PluginRetirements />);
  fireEvent.click(screen.getByText('Review retained data and cleanup'));
  fireEvent.click(await screen.findByText('Retry cleanup'));
  expect(screen.queryByText('Delete retained data')).toBeNull();
  expect(await screen.findByRole('alert')).toBeVisible();
  expect(retry).toHaveBeenCalledWith('demo.metrics', 'first');
});

it('discards a destructive confirmation after a change of administrator', async () => {
  vi.spyOn(hostApiClient, 'pluginRetirements').mockResolvedValue([row]);
  const remove = vi.spyOn(hostApiClient, 'deletePluginData').mockResolvedValue(true);
  render(<PluginRetirements />);
  fireEvent.click(screen.getByText('Review retained data and cleanup'));
  fireEvent.click(await screen.findByText('Delete retained data'));
  const action = within(screen.getByRole('dialog')).getByText('Delete retained data');
  try {
    act(() => setHostAuthToken('another-synthetic-account'));
    expect(screen.queryByRole('dialog')).toBeNull();
    fireEvent.click(action);
    expect(remove).not.toHaveBeenCalled();
  } finally {
    act(() => setHostAuthToken(null));
  }
});

it('names the cluster-wide scope before deleting, including every tenant in the shared database', async () => {
  vi.spyOn(hostApiClient, 'pluginRetirements')
    .mockResolvedValueOnce([{ ...row, data_scope: 'plugin_kv_all_cluster_tenants' }])
    .mockResolvedValue([]);
  const remove = vi.spyOn(hostApiClient, 'deletePluginData').mockResolvedValue(true);
  render(<PluginRetirements />);
  fireEvent.click(screen.getByText('Review retained data and cleanup'));
  expect(await screen.findByText('4 keys across 2 tenants in the cluster database')).toBeVisible();
  fireEvent.click(screen.getByText('Delete retained data'));
  const dialog = screen.getByRole('dialog');
  expect(dialog).toHaveTextContent('shared database for the entire cluster');
  expect(dialog).toHaveTextContent('all 4 stored keys for demo.metrics across 2 tenants');
  expect(remove).not.toHaveBeenCalled();
  fireEvent.click(within(dialog).getByText('Delete retained data'));
  expect(await screen.findByText('No retained data or pending cleanup.')).toBeVisible();
  expect(remove).toHaveBeenCalledWith('demo.metrics', {
    confirm_plugin_id: 'demo.metrics', generation: 'first', expected_tenants: 2, expected_keys: 4,
  });
});
