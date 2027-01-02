import { botOwner, surfaceViewId } from '@/plugins/packages/surfacePolicy';
import { useMemo } from 'react';
import type { CommandAction } from '@/components/CommandPalette';
import { canOpen, categoryOf } from '@/host/settings/catalog';
import { localizeSectionName, localizeViewTitle, viewSearchAliases } from './layout/viewLabels';
import { useI18n } from '@/i18n/localeRuntime';
import { themeRuntime } from '@/theme/themeRuntime';
import type { PluginUiSdk } from '@/host/PluginUiSdk';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { UiAssemblyViewDto } from '@/generated/UiAssemblyViewDto';

export interface PaletteSessionRef {
  readonly id: string;
  readonly title: string;
}

export interface UsePaletteActionsOptions {
  assembly: UiAssemblyDto;
  canvasViews: readonly UiAssemblyViewDto[];
  sections: UiAssemblyDto['settings_sections'];
  recentSessions: readonly PaletteSessionRef[];
  availableRightbar: boolean;
  availableWorkflows: boolean;
  combinedSchedules?: boolean;
  availableBot: boolean;
  makeSdk: (pluginId: string) => PluginUiSdk;
  onSelectSession: (sessionId: string) => void;
  onSelectView: (viewId: string) => void;
  onOpenSettings: (category: string) => void;
  onToggleSidebar?: () => void;
  onToggleRightbar: () => void;
  onToggleBottom?: () => void;
  onNotify: (message: string) => void;
}

/** Builds Command Palette entries indexing sessions, plugin views, settings categories, and commands. */
export function usePaletteActions({
  assembly,
  canvasViews,
  sections,
  recentSessions,
  availableRightbar,
  availableWorkflows,
  combinedSchedules = false,
  availableBot,
  makeSdk,
  onSelectSession,
  onSelectView,
  onOpenSettings,
  onToggleSidebar,
  onToggleRightbar,
  onToggleBottom,
  onNotify,
}: UsePaletteActionsOptions): CommandAction[] {
  const { t } = useI18n();

  return useMemo<CommandAction[]>(() => {
    const items: CommandAction[] = [];

    for (const session of recentSessions) {
      items.push({
        id: `session:${session.id}`,
        group: t('palette.group.sessions'),
        label: session.title,
        keywords: `session chat ${session.id}`,
        run: () => {
          onSelectSession(session.id);
          const chatView = canvasViews.find((v) => v.full_view_id === surfaceViewId(assembly,'chat'));
          if (chatView) onSelectView(chatView.full_view_id);
        },
      });
    }

    const pages = new Map<string, CommandAction>();
    for (const { full_view_id: id, view, plugin_id } of assembly.views) {
      if (plugin_id === botOwner && !availableBot) continue;
      const combined = combinedSchedules && id === 'agistack.orchestration:schedules';
      pages.set(id, {
        id: `view:${id}`,
        group: t('palette.group.views'),
        label: combined ? t('shell.automationsCenter') : localizeViewTitle(t, id, view.title),
        keywords: [plugin_id, view.id, id, ...viewSearchAliases(id, view.title)].join(' '),
        run: () => onSelectView(id),
      });
    }

    if (availableWorkflows) {
      pages.set('host:workflows', {
        id: 'host:workflows',
        group: t('palette.group.views'),
        label: t('shell.workflows'),
        keywords: '工作流 workflows',
        run: () => onSelectView('host:workflows'),
      });
    }
    items.push(...pages.values());
    for (const { plugin_id, command } of assembly.commands) {
      const { view_id, event_topic, title, id } = command;
      const target = view_id?.includes(':') ? view_id : `${plugin_id}:${view_id}`;
      const page = view_id && target.startsWith(plugin_id + ':') ? pages.get(target) : undefined;
      const keywords = [plugin_id, id, ...command.keywords].join(' ');
      if (!event_topic) {
        if (page) page.keywords = [page.keywords, title, keywords].join(' ');
        continue;
      }
      items.push({
        id: `plugin:${plugin_id}:${id}`,
        group: t('palette.group.commands'),
        label: title,
        keywords,
        run: () => {
          page?.run();
          void makeSdk(plugin_id)
            .events.publish(event_topic, {})
            .catch(() => onNotify(t('notice.failed')));
        },
      });
    }

    if (onToggleSidebar) {
      items.push({
        id: 'host:sidebar',
        group: t('shell.hostPlatform'),
        label: t('palette.toggleSidebar'),
        keywords: 'sidebar nav navigation 侧栏 导航',
        run: onToggleSidebar,
      });
    }

    if (availableRightbar) {
      items.push({
        id: 'host:rightbar',
        group: t('shell.hostPlatform'),
        label: t('shell.openRightSidebar'),
        keywords: 'rightbar files diff terminal split sidebar',
        run: onToggleRightbar,
      });
    }

    if (onToggleBottom) {
      items.push({
        id: 'host:bottom',
        group: t('shell.hostPlatform'),
        label: t('shell.toggleBottom'),
        keywords: 'bottom panel 底部 工作台',
        run: onToggleBottom,
      });
    }

    items.push(
      {
        id: 'host:theme:system',
        group: t('palette.group.commands'),
        label: t('palette.themeSystem'),
        keywords: 'theme appearance system auto 主题 跟随系统 外观',
        run: () => themeRuntime.setPreference('system'),
      },
      {
        id: 'host:theme:light',
        group: t('palette.group.commands'),
        label: t('palette.themeLight'),
        keywords: 'theme appearance light 主题 浅色 外观',
        run: () => themeRuntime.setPreference('light'),
      },
      {
        id: 'host:theme:dark',
        group: t('palette.group.commands'),
        label: t('palette.themeDark'),
        keywords: 'theme appearance dark 主题 深色 外观',
        run: () => themeRuntime.setPreference('dark'),
      },
    );

    const settingsEntries: Array<[string, string, string, string]> = [
      [
        'host:settings',
        'general',
        t('settings.title'),
        '设置 配置 外观 语言 settings config schema secrets theme language',
      ],
      [
        'host:network',
        'network',
        t('settings.cat.network'),
        '网络安全 network security ssrf proxy allowlist blocklist policy',
      ],
      [
        'host:security',
        'security',
        t('settings.cat.security'),
        '用户 权限 security tenants users roles api keys audit',
      ],
      ['host:inspector', 'inspector', t('settings.cat.inspector'), '事件 路由 events bus routes inspector'],
    ];
    for (const [id, cat, label, keywords] of settingsEntries) {
      if (canOpen(id, assembly.host_access)) {
        items.push({
          id,
          group: t('palette.group.settings'),
          label,
          keywords,
          run: () => onOpenSettings(cat),
        });
      }
    }

    for (const cat of ['models', 'agent-loop', 'workspace'] as const) {
      if (sections.some((section) => categoryOf(section) === cat)) {
        const labelKey =
          cat === 'models'
            ? 'settings.cat.models'
            : cat === 'agent-loop'
              ? 'settings.cat.agentLoop'
              : 'settings.cat.workspace';
        items.push({
          id: `host:settings:${cat}`,
          group: t('palette.group.settings'),
          label: t(labelKey),
          keywords: `${cat} settings`,
          run: () => onOpenSettings(cat),
        });
      }
    }

    for (const section of sections) {
      const category = categoryOf(section);
      if (!category.startsWith('section:')) continue;
      items.push({
        id: `host:settings:${category}`,
        group: t('palette.group.settings'),
        label: localizeSectionName(t, section.plugin_id, section.plugin_name),
        keywords: `${section.plugin_id} ${section.plugin_name} settings 设置`,
        run: () => onOpenSettings(category),
      });
    }

    if (canOpen('host:plugins', assembly.host_access)) {
      items.push({
        id: 'host:plugins',
        group: t('shell.hostPlatform'),
        label: t('settings.cat.plugins'),
        keywords: '插件 市场 plugins market wasm mcp native',
        run: () => onSelectView('host:plugins'),
      });
    }

    return items;
  }, [
    assembly.surface_bindings, assembly.sandbox_plugins,
    assembly.commands,
    assembly.host_access,
    assembly.views,
    availableRightbar,
    availableWorkflows,
    combinedSchedules,
    availableBot,
    canvasViews,
    makeSdk,
    onNotify,
    onOpenSettings,
    onSelectSession,
    onSelectView,
    onToggleSidebar,
    onToggleRightbar,
    onToggleBottom,
    recentSessions,
    sections,
    t,
  ]);
}
