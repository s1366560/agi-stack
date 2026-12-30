import { useCallback, useRef, useState, type RefObject } from 'react';
import type { PluginSettingsTarget } from '@agistack/plugin-ui-sdk';
import type { UiAssemblySettingsSectionDto as Section } from '@/generated/UiAssemblySettingsSectionDto';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { InstalledPluginDto } from '@/generated/InstalledPluginDto';
import { categoryOf, inactiveSection, targetOf } from './catalog';

export type SettingsLocation = {
  category: string;
  field?: string;
  testUrl?: string;
  viewId?: string;
  target?: PluginSettingsTarget;
  unavailable?: boolean;
};

export type GuardNavigation = (proceed: () => void) => boolean;

export function orderedSections(sections: Section[]) {
  return [...sections].sort((a, b) => (a.settings_view?.order ?? 0) - (b.settings_view?.order ?? 0));
}

// Resolve legacy category-only links once. Never substitute another instance
// when the user followed a link to an explicit settings view.
export function settingsLocation(sections: Section[], category: string, target?: PluginSettingsTarget): SettingsLocation {
  if (category === 'network' && target?.viewId === 'host:network' &&
      ['general','market','mcp','web_fetch'].includes(target.tab)) {
    const host = target.tab === 'market' ? target.params?.host : undefined;
    // A market diagnostic may suggest a hostname, never a signed path or credentials.
    const testUrl = host && /^[a-z0-9.-]{1,253}$/i.test(host) && host.includes('.')
      ? 'https://' + host + '/' : undefined;
    return {category, field:target.tab, testUrl};
  }
  if (category === 'plugin' && !target) return {category: 'general', unavailable: true};
  const section = target
    ? sections.find(s => targetOf(s) === target.viewId)
    : orderedSections(sections).find(s => categoryOf(s) === category);
  if (section) return {category: categoryOf(section), viewId: targetOf(section), target};
  return target ? {category: 'general', unavailable: true} : {category};
}

export function useSettingsNavigation(assembly: RefObject<UiAssemblyDto>) {
  const [location, select] = useState<SettingsLocation>();
  const [inactive, setInactive] = useState<Section>();
  const guard = useRef<GuardNavigation | null>(null);
  const close = useCallback(() => {
    select(undefined);
    setInactive(undefined);
  }, []);

  const show = useCallback((category: string, target?: PluginSettingsTarget, plugin?: InstalledPluginDto) => {
    const {host_access, settings_sections} = assembly.current;
    const extra = plugin && host_access?.can_manage_plugins ? inactiveSection(plugin) : undefined;
    setInactive(extra);
    select(settingsLocation(extra ? [...settings_sections, extra] : settings_sections, category, target));
  }, [assembly]);

  const open = useCallback((category: string, target?: PluginSettingsTarget, plugin?: InstalledPluginDto) => {
    const apply = () => show(category, target, plugin);
    if (guard.current) guard.current(apply);
    else apply();
  }, [show]);

  const configure = useCallback((plugin: InstalledPluginDto) => {
    const section = assembly.current.settings_sections.find(s => s.plugin_id === plugin.id);
    if (!section && (plugin.enabled || !assembly.current.host_access?.can_manage_plugins)) return;
    open('plugin', {viewId: targetOf(section ?? inactiveSection(plugin)), tab: ''}, section ? undefined : plugin);
  }, [assembly, open]);

  return {location, select, inactive, setInactive, guard, open, show, close, configure};
}
