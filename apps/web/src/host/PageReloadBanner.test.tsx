import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';

import { registerRestartGuard } from './desktopRestart';
import { NotificationStore } from './notifications/store';
import { useSafePageReload } from './PageReloadBanner';

function Harness({
  pageUpdates,
  onReload,
}: {
  pageUpdates: readonly string[];
  onReload: () => void;
}) {
  const notices = new NotificationStore();
  const { banner } = useSafePageReload({
    pageUpdates,
    profile: 'cloud',
    notices,
    work: { owner: 'u1', active: ['demo.plugin'], guard: 'g1' },
    onReload,
  });
  return <div>{banner}</div>;
}

afterEach(() => vi.restoreAllMocks());

it('reloads directly when clean, confirms when dirty, blocks when busy, and supports dismiss', async () => {
  const onReload = vi.fn();
  const ui = render(<Harness pageUpdates={['demo.plugin']} onReload={onReload} />);
  expect(screen.getByTestId('global-page-reload-banner')).toBeVisible();

  // Clean reload invokes onReload immediately without dialog
  await act(async () => {
    fireEvent.click(screen.getByTestId('global-page-reload-btn'));
  });
  expect(onReload).toHaveBeenCalledTimes(1);

  // Dirty guard opens ConfirmDialog instead of reloading immediately
  let mode: 'dirty' | 'busy' = 'dirty';
  const stop = registerRestartGuard('settings', () => mode);
  try {
    await act(async () => {
      fireEvent.click(screen.getByTestId('global-page-reload-btn'));
    });
    expect(onReload).toHaveBeenCalledTimes(1);
    const dialog = await screen.findByRole('dialog');
    expect(dialog).toHaveTextContent(/Unsaved.*Settings/);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Reload anyway' }));
    });
    expect(onReload).toHaveBeenCalledTimes(2);

    // Busy guard blocks reload with inline alert
    mode = 'busy';
    await act(async () => {
      fireEvent.click(screen.getByTestId('global-page-reload-btn'));
    });
    expect(onReload).toHaveBeenCalledTimes(2);
    expect(await screen.findByTestId('global-page-reload-blocked')).toHaveTextContent(/Settings/);
  } finally {
    stop();
  }

  // Dismiss hides banner until a new plugin update arrives
  fireEvent.click(screen.getByTestId('global-page-reload-dismiss'));
  expect(screen.queryByTestId('global-page-reload-banner')).toBeNull();
  ui.rerender(<Harness pageUpdates={['demo.plugin', 'demo.other']} onReload={onReload} />);
  expect(screen.getByTestId('global-page-reload-banner')).toBeVisible();
});

it('re-checks TOCTOU before reloading when new dirty or busy work appears while confirm dialog is open', async () => {
  const onReload = vi.fn();
  let settingsMode: 'dirty' | 'busy' = 'dirty';
  let editorMode: 'ready' | 'dirty' = 'ready';
  const stopSettings = registerRestartGuard('settings', () => settingsMode);
  const stopEditor = registerRestartGuard('editor', () => editorMode);
  try {
    render(<Harness pageUpdates={['demo.plugin']} onReload={onReload} />);
    await act(async () => {
      fireEvent.click(screen.getByTestId('global-page-reload-btn'));
    });
    expect(await screen.findByRole('dialog')).toHaveTextContent(/Unsaved.*Settings/);

    // New dirty item appears while dialog is open -> confirm must re-prompt instead of reloading
    editorMode = 'dirty';
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Reload anyway' }));
    });
    expect(onReload).not.toHaveBeenCalled();
    expect(await screen.findByRole('dialog')).toHaveTextContent(/Unsaved.*Editor/);

    // Busy guard activates before second confirm -> must abort and show blocked banner
    settingsMode = 'busy';
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Reload anyway' }));
    });
    expect(onReload).not.toHaveBeenCalled();
    expect(await screen.findByTestId('global-page-reload-blocked')).toBeVisible();
  } finally {
    stopSettings();
    stopEditor();
  }
});

