import type { PluginSettingsTarget } from '@agistack/plugin-ui-sdk';
import type { InstalledPluginDto } from '@/generated/InstalledPluginDto';
import type { UiAssemblySettingsSectionDto as Section } from '@/generated/UiAssemblySettingsSectionDto';
import type { UiHostAccessDto } from '@/generated/UiHostAccessDto';
import type { I18nKey } from '@/i18n/localeRuntime';
import { PLUGIN_IDS } from '@/services/httpBase';

export type Access = Partial<UiHostAccessDto>;
export const common = ['models', 'agent-loop', 'workspace'];
export function categoryOf(section: Section) {
  const category = section.category?.trim().toLowerCase() ?? '';
  if (category === 'workspace') return 'workspace';
  const promoted = section.placement ? section.placement === 'settings' : common.includes(category);
  if (!promoted) return 'plugin';
  return common.includes(category) ? category : 'section:' + section.plugin_id;
}

// Earlier Hosts supplied the authorized client entry in the same field as iframe assets.
export function settingsModuleUrl(section?: Section) {
  if (section?.settings_view?.renderer !== 'client_module') return undefined;
  return section.settings_module_url ?? section.settings_asset_url ?? undefined;
}

export const targetOf = (section: Section) => section.plugin_id + ':' + (section.settings_view?.id ?? 'config');

export function canOpen(id: string, access?: Access) {
  if (id === 'host:plugins') return !!access?.can_inspect_plugins;
  if (id === 'host:security') return !!(access?.can_admin_tenants || access?.can_manage_users || access?.can_create_tenants);
  if (id === 'host:inspector') return !!(access?.can_inspect_events || access?.can_inspect_routes || access?.can_publish_events);
  return true;
}

export function inactiveSection(p: InstalledPluginDto): Section {
  return {
    plugin_id: p.id, plugin_name: p.name, scope: p.settings_scope, description: p.description,
    category: null, placement: 'plugin', schema: p.config_schema, ui_schema: p.ui_schema,
    secret_fields: p.secret_fields, value: {}, settings_view: null, settings_asset_url: null,
  };
}

function metadata(value: unknown) {
  return value && typeof value === 'object' ? value as Record<string, unknown> : {};
}

// Installed packages may still describe the Bot backend as the default for all commands.
// Keep the original field definitions, options and visibility rules for both search and editing.
export function desktopSettings(section: Section, locale: string, t: (key: I18nKey) => string): Section {
  if (section.plugin_id !== PLUGIN_IDS.TOOLS_WORKSPACE) return section;
  const ui_schema = { ...section.ui_schema };
  for (const field of ['backend', 'docker_image'] as const) {
    const meta = metadata(ui_schema[field]);
    const translations = metadata(meta.translations);
    const localized = {
      ...metadata(translations[locale]),
      label: t(`settings.desktop.${field}.label`),
      help: t(`settings.desktop.${field}.help`),
    };
    ui_schema[field] = { ...meta, translations: { ...translations, [locale]: localized } };
  }
  return { ...section, ui_schema };
}

export function searchResults(section: Section, term: string, locale = 'en') {
  // Index names and labels only, never defaults, submitted values or credentials.
  const has = (...parts: unknown[]) => parts.some(part =>
    typeof part === 'string' && part.toLowerCase().includes(term));
  const properties = metadata(section.schema?.properties);
  const rows: {section: Section; label?: string; target?: PluginSettingsTarget}[] = [];
  const aliases: Record<string,string> = {
    'agistack.tools-workspace': 'file access process file access 文件访问 文件范围',
    'agistack.agent-runtime': 'tool approval approval rules 工具审批 工具授权',
    'agistack.llm-router': 'connect model connect models 连接模型 配置模型',
  };
  const alias = aliases[section.plugin_id];
  const primary = section.plugin_id === 'agistack.tools-workspace' ? 'sandbox_mode'
    : section.plugin_id === 'agistack.agent-runtime' ? 'preset' : undefined;
  for (const [field, schema] of Object.entries(properties)) {
    const fieldMeta = metadata(section.ui_schema[field]);
    const { label, search_keywords, tab } = fieldMeta;
    if (fieldMeta.hidden) continue;
    if (fieldMeta.legacy_only && !section.value[field]) continue;
    const translations = metadata(fieldMeta.translations);
    const localized = metadata(translations[locale]);
    const shown = typeof localized.label === 'string' ? localized.label : label;
    const { title } = metadata(schema);
    if (has(field, title, label, shown, search_keywords, field === primary && alias,
        ...Object.values(translations).flatMap(entry=>[metadata(entry).label, ...Object.values(metadata(metadata(entry).option_labels))]),
        ...Object.values(metadata(fieldMeta.option_labels)))) {
      rows.push({ section, label: String(shown ?? title ?? field), target: {
        viewId: targetOf(section), tab: typeof tab === 'string' ? tab : '', params: { field },
      } });
    }
  }
  if (rows.length) return rows;
  if (has(alias, section.plugin_id, section.plugin_name, section.description, section.settings_view?.title,
    section.category, section.ui_schema.search_keywords)) rows.push({ section });
  return rows;
}
