import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { PluginUiSdk } from '@/host/PluginUiSdk';
import { CommandPalette } from '@/components/CommandPalette';
import { localeRuntime } from '@/i18n/localeRuntime';
import { hostAdminEn, hostAdminZh } from '@/i18n/dictionaries/hostAdmin';
import { usePaletteActions } from './usePaletteActions';

const chat = 'agistack.agent-runtime';
const official = Object.entries(hostAdminEn).filter(([key]) => key.startsWith('shell.view.'));
function view(full_view_id: string, title: string) {
  const [plugin_id, id] = full_view_id.split(':');
  return {
    plugin_id,
    plugin_name: plugin_id,
    full_view_id,
    asset_url: null,
    module_url: null,
    view: {
      id,
      title,
      description: '',
      icon: '',
      nav_group: '',
      order: 0,
      chrome: 'standard' as const,
      renderer: 'declarative',
      entry: null,
      declarative_spec: null,
    },
  };
}
const views = official.map(([key, title]) => view(key.slice('shell.view.'.length), title));
const command = (id: string, title: string, view_id: string | null, event_topic: string | null = null) => ({
  plugin_id: chat,
  command: { id, title, view_id, event_topic, keywords: ['jump here'] },
});
const assembly: UiAssemblyDto = {
  views,
  active_plugins: views.map((v) => v.plugin_id),
  slots: [],
  settings_sections: [],
  commands: [
    command('jump', 'Open Agent Chat', 'chat'),
    command('go', 'Go to conversation', chat + ':chat'),
    command('start', 'Start a new chat', 'chat', 'chat.start'),
    command('archive', 'Archive active', null, 'chat.archive'),
    command('cross', 'Wrong target', 'elsewhere:chat'),
    command('gone', 'Unavailable', 'missing'),
    command('empty', 'No action', null),
  ],
};
const navigate = vi.fn(),
  publish = vi.fn(async () => {});
function Palette({ source = assembly, enabled = true, combined = false }: { source?: UiAssemblyDto; enabled?: boolean; combined?: boolean }) {
  const actions = usePaletteActions({
    assembly: source,
    canvasViews: source.views,
    sections: [],
    recentSessions: [],
    availableRightbar: false,
    availableBot: enabled,
    availableWorkflows: enabled,
    combinedSchedules: combined,
    onToggleBottom: enabled ? vi.fn() : undefined,
    makeSdk: () => ({ events: { publish } }) as unknown as PluginUiSdk,
    onSelectSession: vi.fn(),
    onSelectView: navigate,
    onOpenSettings: vi.fn(),
    onToggleRightbar: vi.fn(),
    onNotify: vi.fn(),
  });
  return <CommandPalette open actions={actions} onClose={vi.fn()} />;
}
afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  act(() => localeRuntime.setLocale('en'));
});

it('finds every official page by either sidebar name in both locales', () => {
  render(<Palette />);
  for (const locale of ['zh-CN', 'en'] as const) {
    act(() => localeRuntime.setLocale(locale));
    const input = screen.getByRole('combobox');
    for (const [raw, en] of official) {
      const zh = hostAdminZh[raw as keyof typeof hostAdminZh];
      for (const term of [zh, en]) {
        fireEvent.change(input, { target: { value: term } });
        expect(screen.getByText(locale === 'zh-CN' ? zh : en)).toBeVisible();
      }
    }
  }
});

it('merges pure jumps to the same view with all aliases, retaining separate actions', () => {
  act(() => localeRuntime.setLocale('zh-CN'));
  render(<Palette />);
  expect(screen.queryByText('Open Agent Chat')).toBeNull();
  expect(screen.queryByText('Go to conversation')).toBeNull();
  expect(screen.queryByText(/Wrong target|Unavailable|No action/)).toBeNull();
  expect(screen.getByText('Archive active')).toBeVisible();
  expect(screen.getByText('Start a new chat')).toBeVisible();
  fireEvent.change(screen.getByRole('combobox'), { target: { value: 'Open Agent Chat' } });
  const [option] = screen.getAllByRole('option');
  expect(option).toHaveTextContent('智能体对话');
  fireEvent.click(option);
  expect(navigate).toHaveBeenCalledExactlyOnceWith(chat + ':chat');
  expect(publish).not.toHaveBeenCalled();
});

it('executes both parts of an explicit event and preserves custom titles', () => {
  act(() => localeRuntime.setLocale('zh-CN'));
  render(<Palette source={{ ...assembly, views: [view(chat + ':chat', 'Studio')] }} />);
  expect(screen.getByText('Studio')).toBeVisible();
  expect(screen.queryByText('智能体对话')).toBeNull();
  fireEvent.click(screen.getByText('Start a new chat'));
  expect(navigate).toHaveBeenCalledExactlyOnceWith(chat + ':chat');
  expect(publish).toHaveBeenCalledExactlyOnceWith('chat.start', {});
});

it('removes actions immediately when a grant, tool or workflow lease is lost', () => {
  const { rerender } = render(<Palette />);
  const labels = ['Bot', 'Workflows', 'Toggle bottom panel'];
  for (const label of labels) expect(screen.getByText(label)).toBeVisible();
  fireEvent.change(screen.getByRole('combobox'), { target: { value: '工作流' } });
  fireEvent.keyDown(screen.getByRole('combobox'), { key: 'Enter' });
  expect(navigate).toHaveBeenCalledExactlyOnceWith('host:workflows');
  rerender(<Palette key="revoked" enabled={false} />);
  fireEvent.change(screen.getByRole('combobox'), { target: { value: '' } });
  for (const label of labels) expect(screen.queryByText(label)).toBeNull();
});

it('finds the combined sidebar label exactly once and keeps a direct workflow action', () => {
  act(() => localeRuntime.setLocale('zh-CN'));
  render(<Palette combined />);
  const input = screen.getByRole('combobox');
  fireEvent.change(input, {target:{value:'定时任务与工作流'}});
  fireEvent.click(screen.getByText('定时任务与工作流'));
  expect(navigate).toHaveBeenCalledExactlyOnceWith('agistack.orchestration:schedules');
  fireEvent.change(input, {target:{value:'工作流'}});
  fireEvent.click(screen.getByText('工作流'));
  expect(navigate).toHaveBeenLastCalledWith('host:workflows');
});
