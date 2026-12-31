import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, expect, it, vi } from 'vitest';

import type { PluginUpdateReviewDto } from '@/generated/PluginUpdateReviewDto';
import { hostApiClient } from '@/services/hostApiClient';
import { HttpError, setHostAuthToken } from '@/services/httpBase';
import { PluginInstalledTab } from './PluginInstalledTab';
import { PluginsPanel } from './PluginsPanel';
import { admin, mockPluginPanel, sampleOverview } from './PluginsPanel.fixtures';

const plugin = sampleOverview.plugins[1];
const release = {
  revision: '9007199254740993', artifact: 'a'.repeat(64),
  previous_artifact: 'b'.repeat(64), unavailable_optional: [],
};
const review: PluginUpdateReviewDto = {
  plugin_id: plugin.id, current_version: plugin.version, target_version: plugin.version,
  expected_sha256: 'e'.repeat(64), review_token: 'd'.repeat(64),
  signer_key_id: 'target-key', previous_signer_key_id: 'previous-key',
  missing_permissions: ['event:handle:tools.invoke.load_skill', 'event:handle:tools.invoke.read_skill_resource'],
};

beforeEach(() => {
  mockPluginPanel();
  vi.mocked(hostApiClient.getPluginsOverview).mockResolvedValue({
    ...sampleOverview, plugins: [{ ...plugin, release }], patchRevision: 6,
  });
  vi.spyOn(hostApiClient, 'previewPluginRollback').mockResolvedValue(review);
  vi.spyOn(hostApiClient, 'rollbackPlugin').mockResolvedValue(sampleOverview.tasks[0]);
});

async function open(access = admin) {
  const panel = render(<PluginsPanel access={access} />);
  fireEvent.click(await screen.findByTestId('details-' + plugin.id));
  const button = screen.getByRole('button', { name: /Review rollback/ });
  await waitFor(() => expect(button).toBeEnabled());
  await act(async () => { fireEvent.click(button); });
  return { panel, button };
}

it('shows the signed build, revision and grants, then submits only a freshly approved review once', async () => {
  const { button } = await open();
  const box = within(await screen.findByTestId('plugin-rollback-review'));
  expect(box.getByText('v1.0.0 → v1.0.0')).toBeVisible();
  fireEvent.click(box.getByText('Build details'));
  expect(box.getByText(new RegExp(release.revision))).toBeVisible();
  expect(box.getByText(release.previous_artifact)).toBeVisible();
  expect(box.getByText(review.expected_sha256)).toBeVisible();
  for (const text of [...review.missing_permissions, 'previous-key', 'target-key']) {
    expect(box.getByText(text)).toBeVisible();
  }
  fireEvent.click(box.getByRole('button', { name: 'Cancel' }));
  expect(screen.queryByTestId('plugin-rollback-review')).toBeNull();
  expect(hostApiClient.rollbackPlugin).not.toHaveBeenCalled();
  const fresh = { ...review, review_token: 'c'.repeat(64) };
  vi.mocked(hostApiClient.previewPluginRollback).mockResolvedValueOnce(fresh);
  fireEvent.click(button);
  const approve = await screen.findByTestId('plugin-rollback-confirm');
  fireEvent.click(approve);
  fireEvent.click(approve);
  expect(hostApiClient.rollbackPlugin).toHaveBeenCalledExactlyOnceWith(plugin.id, release.revision, fresh);
  await screen.findByTestId('plugin-task-receipt');
  expect(screen.getByRole('tab',{name:/Installed/i, selected:true})).toBeVisible();
});

it('requires plugin grant management and discards the pending review when permission changes', async () => {
  const { panel } = await open({ ...admin, can_manage_grants: false });
  const approve = await screen.findByTestId('plugin-rollback-confirm');
  expect(approve).toBeDisabled();
  fireEvent.click(approve);
  expect(screen.getByRole('alert')).toHaveTextContent(/manage plugin grants/i);
  panel.rerender(<PluginsPanel access={admin} />);
  expect(screen.queryByTestId('plugin-rollback-review')).toBeNull();
  expect(hostApiClient.rollbackPlugin).not.toHaveBeenCalled();
});

it('aborts duplicate and late requests, even when no additional grant was needed', async () => {
  let finish!: (value: null) => void;
  vi.mocked(hostApiClient.previewPluginRollback).mockReturnValueOnce(new Promise(done => { finish = done; }));
  const { button } = await open();
  fireEvent.click(button);
  expect(hostApiClient.previewPluginRollback).toHaveBeenCalledTimes(1);
  const signal = vi.mocked(hostApiClient.previewPluginRollback).mock.calls[0][2];
  fireEvent.click(screen.getByRole('tab', { name: 'Market' }));
  expect(signal?.aborted).toBe(true);
  await act(async () => finish(null));
  expect(hostApiClient.rollbackPlugin).not.toHaveBeenCalled();
});

it.each([
  { plugin_id: 'other' }, { current_version: 'other' }, { expected_sha256: 'invalid' },
  { review_token: '' }, { target_version: '' },
])('never posts an invalid or superseded preview %o', async changed => {
  vi.mocked(hostApiClient.previewPluginRollback).mockResolvedValueOnce({ ...review, ...changed });
  await open();
  expect(await screen.findByRole('alert')).toBeVisible();
  expect(screen.queryByTestId('plugin-rollback-confirm')).toBeNull();
  expect(hostApiClient.rollbackPlugin).not.toHaveBeenCalled();
});

it('does not submit or expose the server response when a rollback preview expires', async () => {
  vi.mocked(hostApiClient.previewPluginRollback).mockRejectedValueOnce(new HttpError(409, 'internal text'));
  await open();
  expect(await screen.findByRole('alert')).not.toHaveTextContent('internal text');
  expect(hostApiClient.rollbackPlugin).not.toHaveBeenCalled();
});

it.each([
  { revision: '9007199254740994' },
  { previous_artifact: 'c'.repeat(64) },
  { artifact: 'd'.repeat(64) },
])('discards the old review when the build changes at the same version %o', async change => {
  const actions = {
    access: admin, onToggle: vi.fn(), onUpdatePermissions: vi.fn(), onUpdate: vi.fn(),
    onUninstall: vi.fn(), onRollback: vi.fn(),
  };
  const panel = render(<PluginInstalledTab {...actions} plugins={[{ ...plugin, release }]} />);
  fireEvent.click(screen.getByTestId('details-' + plugin.id));
  fireEvent.click(screen.getByRole('button', { name: /Review rollback/ }));
  const confirm = await screen.findByTestId('plugin-rollback-confirm');
  const updated = { ...plugin, release: { ...release, ...change } };
  panel.rerender(<PluginInstalledTab {...actions} plugins={[updated]} />);
  expect(screen.queryByTestId('plugin-rollback-review')).toBeNull();
  fireEvent.click(confirm);
  expect(actions.onRollback).not.toHaveBeenCalled();
});

it('cannot submit a review after changing the signed-in user', async () => {
  await open();
  const confirm = await screen.findByTestId('plugin-rollback-confirm');
  try {
    act(() => setHostAuthToken('another-synthetic-account'));
    expect(screen.queryByTestId('plugin-rollback-review')).toBeNull();
    fireEvent.click(confirm);
    expect(hostApiClient.rollbackPlugin).not.toHaveBeenCalled();
  } finally {
    act(() => setHostAuthToken(null));
  }
});

it('discards a server-rejected confirmation without retrying or posting an empty body', async () => {
  vi.mocked(hostApiClient.rollbackPlugin).mockRejectedValueOnce(new HttpError(409, 'private text'));
  await open();
  fireEvent.click(await screen.findByTestId('plugin-rollback-confirm'));
  expect(await screen.findByRole('alert')).toHaveTextContent(/rollback preview is out of date/i);
  expect(screen.queryByTestId('plugin-rollback-confirm')).toBeNull();
  expect(hostApiClient.rollbackPlugin).toHaveBeenCalledExactlyOnceWith(plugin.id, release.revision, review);
});

it.each(['can_manage_plugins', 'can_inspect_plugins'] as const)(
  'removes the action and invalidates outstanding previews when %s is lost', async permission => {
    let finish!: (value: null) => void;
    vi.mocked(hostApiClient.previewPluginRollback).mockReturnValueOnce(new Promise(done => { finish = done; }));
    const { panel } = await open();
    panel.rerender(<PluginsPanel access={{ ...admin, [permission]: false }} />);
    await act(async () => finish(null));
    expect(screen.queryByRole('button', { name: /Review rollback/ })).toBeNull();
    expect(hostApiClient.rollbackPlugin).not.toHaveBeenCalled();
  },
);

it('does not act on a legacy empty preview', async () => {
  vi.mocked(hostApiClient.previewPluginRollback).mockResolvedValueOnce(null);
  await open();
  expect(await screen.findByRole('alert')).toBeVisible();
  expect(screen.queryByTestId('plugin-rollback-confirm')).toBeNull();
  expect(hostApiClient.rollbackPlugin).not.toHaveBeenCalled();
});

it('makes cancellation the safe keyboard default and restores the reviewed plugin trigger on Escape', async () => {
  const {button} = await open();
  const box = await screen.findByTestId('plugin-rollback-review');
  const cancel = within(box).getByRole('button', {name:'Cancel'});
  expect(cancel).toHaveFocus();
  fireEvent.keyDown(cancel, {key:'Escape', isComposing:true});
  expect(cancel).toHaveFocus();
  fireEvent.keyDown(cancel, {key:'Escape'});
  expect(screen.queryByTestId('plugin-rollback-review')).toBeNull();
  expect(button).toHaveFocus();
  expect(hostApiClient.rollbackPlugin).not.toHaveBeenCalled();
});

it('shows direct rollback with previous_version on the collapsed installed row without expanding details', async () => {
  vi.mocked(hostApiClient.getPluginsOverview).mockResolvedValue({
    ...sampleOverview,
    plugins: [{ ...plugin, release: { ...release, previous_version: '0.9.0' } }],
    patchRevision: 6,
  });
  render(<PluginsPanel access={admin} />);
  const button = await screen.findByRole('button', { name: /Review rollback \(v0\.9\.0\)/i });
  expect(button).toBeVisible();
  expect(screen.queryByText('Active release')).toBeNull();
  await act(async () => { fireEvent.click(button); });
  expect(await screen.findByTestId('plugin-rollback-review')).toBeVisible();
});

it('surfaces a direct rollback action on completed update tasks on the Tasks tab', async () => {
  const doneUpdate = {
    ...sampleOverview.tasks[0],
    id: 'task-done-1',
    plugin_id: plugin.id,
    kind: 'update' as const,
    spec: `${plugin.id}@1.0.0`,
    status: 'done' as const,
    progress: 100,
    stage: 'done',
    error: null,
  };
  vi.mocked(hostApiClient.getPluginsOverview).mockResolvedValue({
    ...sampleOverview,
    plugins: [{ ...plugin, release: { ...release, previous_version: '0.9.0' } }],
    tasks: [doneUpdate],
    patchRevision: 6,
  });
  render(<PluginsPanel access={admin} />);
  fireEvent.click(await screen.findByRole('tab', { name: /Tasks/i }));
  const card = within(await screen.findByTestId('plugin-task-task-done-1'));
  const btn = card.getByRole('button', { name: /Review rollback \(v0\.9\.0\)/i });
  await act(async () => { fireEvent.click(btn); });
  expect(await card.findByTestId('plugin-rollback-review')).toBeVisible();
  await act(async () => { fireEvent.click(card.getByTestId('plugin-rollback-confirm')); });
  expect(hostApiClient.rollbackPlugin).toHaveBeenCalledExactlyOnceWith(plugin.id, release.revision, review);
  expect(await screen.findByTestId('plugin-task-ptask-1234')).toBeVisible();
});

it('retries a failed rollback task with a fresh preview when no grant changes are required', async () => {
  const cleanReview: PluginUpdateReviewDto = {
    ...review,
    previous_signer_key_id: review.signer_key_id,
    missing_permissions: [],
  };
  vi.mocked(hostApiClient.previewPluginRollback).mockResolvedValueOnce(cleanReview);
  const failedRollback = {
    ...sampleOverview.tasks[0],
    id: 'task-rb-busy',
    plugin_id: plugin.id,
    kind: 'update' as const,
    spec: `rollback:${release.previous_artifact}`,
    status: 'failed' as const,
    progress: 50,
    stage: 'mount',
    error: 'plugin_manager/parallel_slots_busy: previous build still in use',
  };
  vi.mocked(hostApiClient.getPluginsOverview).mockResolvedValue({
    ...sampleOverview,
    plugins: [{ ...plugin, release: { ...release, previous_version: '0.9.0' } }],
    tasks: [failedRollback],
    patchRevision: 6,
  });
  vi.spyOn(hostApiClient, 'getBlockingUiLeases').mockResolvedValue([]);
  vi.spyOn(hostApiClient, 'reclaimUiLeases').mockResolvedValue({
    reclaimed_expired: 0,
    reclaimed_idle: 1,
    remaining: 0,
  });
  render(<PluginsPanel access={admin} />);
  fireEvent.click(await screen.findByRole('tab', { name: /Tasks/i }));
  const reclaimBtn = await screen.findByTestId('plugin-task-reclaim-task-rb-busy');
  await act(async () => { fireEvent.click(reclaimBtn); });
  await waitFor(() => {
    expect(hostApiClient.previewPluginRollback).toHaveBeenCalledWith(plugin.id, release.revision);
    expect(hostApiClient.rollbackPlugin).toHaveBeenCalledWith(plugin.id, release.revision, cleanReview);
  });
});

it('blocks unreviewed rollback retry when grant or signer consent is required and exposes inline review', async () => {
  const failedRollback = {
    ...sampleOverview.tasks[0],
    id: 'task-rb-consent',
    plugin_id: plugin.id,
    kind: 'update' as const,
    spec: `rollback:${release.previous_artifact}`,
    status: 'failed' as const,
    progress: 50,
    stage: 'mount',
    error: 'plugin_manager/parallel_slots_busy: previous build still in use',
  };
  vi.mocked(hostApiClient.getPluginsOverview).mockResolvedValue({
    ...sampleOverview,
    plugins: [{ ...plugin, release: { ...release, previous_version: '0.9.0' } }],
    tasks: [failedRollback],
    patchRevision: 6,
  });
  vi.spyOn(hostApiClient, 'getBlockingUiLeases').mockResolvedValue([]);
  vi.spyOn(hostApiClient, 'reclaimUiLeases').mockResolvedValue({
    reclaimed_expired: 0,
    reclaimed_idle: 1,
    remaining: 0,
  });
  render(<PluginsPanel access={admin} />);
  fireEvent.click(await screen.findByRole('tab', { name: /Tasks/i }));
  const card = within(await screen.findByTestId('plugin-task-task-rb-consent'));
  expect(card.getByRole('button', { name: /Review rollback \(v0\.9\.0\)/i })).toBeVisible();
  const reclaimBtn = await screen.findByTestId('plugin-task-reclaim-task-rb-consent');
  await act(async () => { fireEvent.click(reclaimBtn); });
  await waitFor(() => {
    expect(hostApiClient.previewPluginRollback).toHaveBeenCalledWith(plugin.id, release.revision);
  });
  expect(hostApiClient.rollbackPlugin).not.toHaveBeenCalled();
});

