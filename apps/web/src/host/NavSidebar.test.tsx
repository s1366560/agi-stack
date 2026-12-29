import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

const signOutMock = vi.fn<() => Promise<void>>();

vi.mock('@/host/rightbar/panelLeases', () => ({
  signOut: () => signOutMock(),
}));

import { NavSidebar } from './NavSidebar';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { HostViewContext, PluginUiSdk } from '@/host/PluginUiSdk';

afterEach(() => {
  cleanup();
  signOutMock.mockReset();
});

const minimalAssembly = {
  active_plugins: [],
  views: [],
  settings_sections: [],
  slots: [],
  host_access: { can_inspect_plugins: false, can_manage_plugins: false },
} as unknown as UiAssemblyDto;

const hostContext = {
  principal: null,
  sidebarOpen: true,
  rightbarOpen: false,
  onToggleSidebar: vi.fn(),
  onOpenFile: vi.fn(),
  onOpenChanges: vi.fn(),
  onOpenSettings: vi.fn(),
  onOpenCommandPalette: vi.fn(),
  onNavigateView: vi.fn(),
  onNotify: vi.fn(),
  onAssemblyChanged: vi.fn(),
} as unknown as HostViewContext;

describe('NavSidebar sign-out confirmation', () => {
  it('requires confirmation before signing out and disables repeated submits while pending', async () => {
    let finish!: () => void;
    signOutMock.mockImplementation(() => new Promise<void>((resolve) => { finish = resolve; }));

    render(
      <NavSidebar
        assembly={minimalAssembly}
        canvasViews={[]}
        activeViewId="chat"
        settingsOpen={false}
        rightIsFullscreen={false}
        showLeftDrawer={false}
        isOnline={true}
        profile="cloud"
        sidebarWidgets={[]}
        hostContext={hostContext}
        makeSdk={() => ({}) as PluginUiSdk}
        onCollapse={vi.fn()}
        onSelectView={vi.fn()}
        onOpenSettings={vi.fn()}
        onDragLeft={vi.fn()}
      />,
    );

    const btn = screen.getByTestId('host-sign-out');
    fireEvent.click(btn);
    expect(signOutMock).not.toHaveBeenCalled();

    const dialog = screen.getByRole('dialog');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));
    expect(signOutMock).not.toHaveBeenCalled();

    fireEvent.click(btn);
    const confirmBtn = within(screen.getByRole('dialog')).getByRole('button', { name: 'Sign out' });
    fireEvent.click(confirmBtn);
    expect(signOutMock).toHaveBeenCalledTimes(1);
    expect(btn).toBeDisabled();

    await act(async () => { finish(); });
    expect(screen.queryByRole('dialog')).toBeNull();
  });

  it('hides duplicate healthy online/profile footer metadata on desktop until offline or Developer Mode', async () => {
    const { developerModeRuntime } = await import('./developerMode');
    developerModeRuntime.resetDefaults();
    try {
      const renderSidebar = (isOnline: boolean) => (
        <NavSidebar
          assembly={minimalAssembly}
          canvasViews={[]}
          activeViewId="chat"
          settingsOpen={false}
          rightIsFullscreen={false}
          showLeftDrawer={false}
          isOnline={isOnline}
          profile="desktop"
          sidebarWidgets={[]}
          hostContext={hostContext}
          makeSdk={() => ({}) as PluginUiSdk}
          onCollapse={vi.fn()}
          onSelectView={vi.fn()}
          onOpenSettings={vi.fn()}
          onDragLeft={vi.fn()}
        />
      );
      const view = render(renderSidebar(true));
      expect(screen.queryByText('desktop')).toBeNull();
      expect(screen.queryByText(/online/i)).toBeNull();

      view.rerender(renderSidebar(false));
      expect(screen.getByText(/offline/i)).toBeVisible();

      view.rerender(renderSidebar(true));
      act(() => developerModeRuntime.setEnabled(true));
      expect(screen.getByText('desktop')).toBeVisible();
    } finally {
      developerModeRuntime.resetDefaults();
    }
  });
});
