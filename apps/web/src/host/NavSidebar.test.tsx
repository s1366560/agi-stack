import { render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';

import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { HostViewContext, PluginUiSdk } from './PluginUiSdk';
import { NavSidebar } from './NavSidebar';

const baseAssembly: UiAssemblyDto = {
  active_plugins: [],
  views: [],
  slots: [],
  commands: [],
  settings_sections: [],
  host_access: {
    can_inspect_plugins: true,
    can_manage_plugins: true,
    can_manage_grants: true,
    can_admin_tenants: true,
    can_create_tenants: true,
    can_manage_users: true,
    can_inspect_events: true,
    can_publish_events: true,
    can_inspect_routes: true,
    can_manage_network_policy: true,
  },
};

const baseHostContext: HostViewContext = {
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
  onAssemblyChanged: vi.fn(async () => {}),
};

describe('NavSidebar plugin updates badge', () => {
  it('renders a compact update count pill on nav-host:plugins only when pluginUpdatesCount > 0', () => {
    const props = {
      assembly: baseAssembly,
      canvasViews: [],
      activeViewId: 'host:plugins',
      settingsOpen: false,
      rightIsFullscreen: false,
      showLeftDrawer: false,
      isOnline: true,
      profile: 'desktop',
      sidebarWidgets: [],
      hostContext: baseHostContext,
      makeSdk: () => ({}) as PluginUiSdk,
      onCollapse: vi.fn(),
      onSelectView: vi.fn(),
      onOpenSettings: vi.fn(),
      onDragLeft: vi.fn(),
    };

    const ui = render(<NavSidebar {...props} pluginUpdatesCount={0} />);
    expect(screen.getByTestId('nav-host:plugins')).toBeVisible();
    expect(screen.queryByTestId('nav-plugins-updates-badge')).toBeNull();

    ui.rerender(<NavSidebar {...props} pluginUpdatesCount={3} />);
    const badge = screen.getByTestId('nav-plugins-updates-badge');
    expect(badge).toBeVisible();
    expect(badge).toHaveTextContent('3');
  });
});
