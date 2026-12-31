import { useEffect, useState, type ReactElement } from 'react';
import { ChevronDown, ChevronRight } from 'lucide-react';
import type { InstalledPluginDto } from '@/generated/InstalledPluginDto';
import type { MarketPackSummaryDto } from '@/generated/MarketPackSummaryDto';
import type { PluginUpdateCandidateDto } from '@/generated/PluginUpdateCandidateDto';
import { catalogDefault } from '@/i18n/dictionaries/pluginMarket';
import { useI18n } from '@/i18n/localeRuntime';
import type { MarketIndexConfigDto } from '@/generated/MarketIndexConfigDto';
import type { usePanel } from '@/host/notifications/panels';
import { hostApiClient } from '@/services/hostApiClient';
import type { RenderTask } from './PluginListNavigation';

export type InstalledBundle = { pack: MarketPackSummaryDto; members: InstalledPluginDto[] };

function bundleCandidate(plugin: InstalledPluginDto) {
  return plugin.id.startsWith('agistack.') && !plugin.multi_instance &&
    (plugin.source === 'packaged' || plugin.source.startsWith('local:') ||
      plugin.source === 'market:agistack-official' || plugin.source === 'market:agistack-github');
}

export function useBundleCatalog(
  plugins: InstalledPluginDto[], installed: boolean, market: boolean, indexes: MarketIndexConfigDto[],
  panel: ReturnType<typeof usePanel>,
) {
  const [packs, setPacks] = useState<MarketPackSummaryDto[]>([]);
  const needsBundles = installed && plugins.filter(bundleCandidate).length > 1;
  useEffect(() => {
    if (!needsBundles && !market) {
      setPacks([]);
      return;
    }
    let current = true;
    // This endpoint uses only host metadata. Never sync a remote index here.
    void hostApiClient.listMarketPacks().then(next => {
      if (current) { setPacks(next); panel.resolve('packs'); }
    }).catch(() => {
      if (!current) return;
      setPacks([]);
      // Keep all single rows available when using an older host.
      if (market) panel.report('packs', 'notice.pluginsRead');
    });
    return () => { current = false; };
  }, [market, indexes, panel, needsBundles]);
  return packs;
}

export function installedBundles(
  plugins: InstalledPluginDto[], packs: MarketPackSummaryDto[],
  updates: PluginUpdateCandidateDto[], progress?: RenderTask,
): InstalledBundle[] {
  const healthy = plugins.filter(plugin => bundleCandidate(plugin) && plugin.enabled &&
    plugin.state === 'active' && !plugin.last_error && !plugin.execution?.last_error &&
    plugin.compatibility.state === 'compatible' &&
    !updates.some(update => update.plugin_id === plugin.id && update.current_version === plugin.version) &&
    !progress?.(plugin.id));
  return packs.flatMap(pack => {
    if (pack.category !== 'bundle') return [];
    // The explicit Automations package owns updates and detaching. Leave it
    // and any independently managed modules on their native control rows.
    if (pack.id === 'agistack.automations') return [];
    const members = healthy.filter(plugin => pack.plugin_ids.includes(plugin.id) &&
      (!plugin.installation_id || plugin.installation_id === pack.id));
    return members.length > 1 ? [{ pack, members }] : [];
  });
}

export function installedCount(plugins: InstalledPluginDto[], bundles: InstalledBundle[]) {
  // A failed or disabled feature stays visible for repair, but it does not
  // create another installation. Older hosts have no installation identity.
  const legacy = new Map(bundles.flatMap(({ pack, members }) =>
    members.map(member => [member.id, pack.id] as const)));
  return new Set(plugins.map(plugin =>
    plugin.installation_id ?? legacy.get(plugin.id) ?? plugin.id)).size;
}

export function PluginInstalledRows({ plugins, bundles, expanded, children }: {
  plugins: InstalledPluginDto[];
  bundles: InstalledBundle[];
  expanded: string | null;
  children: (plugin: InstalledPluginDto, hidden: boolean) => ReactElement;
}) {
  const { t } = useI18n();
  const [open, setOpen] = useState<Record<string, boolean>>({});
  // Keep the original keyed rows mounted. A refresh or a collapsed summary
  // must not reset an in-progress permission edit or retarget a confirmation.
  return <>{plugins.flatMap(plugin => {
    const bundle = bundles.find(candidate => candidate.members.some(member => plugin.id === member.id));
    if (!bundle) return [children(plugin, false)];
    const { pack } = bundle;
    const members = bundle.members.filter(member => plugins.includes(member));
    if (members.length < 2) return [children(plugin, false)];
    if (members[0].id !== plugin.id) return [];
    const shown = open[pack.id] ?? members.some(member => member.id === expanded);
    const Arrow = shown ? ChevronDown : ChevronRight;
    return [
      <div key={'pack:' + pack.id} className="card installed-plugin" data-testid={'installed-bundle-' + pack.id}>
        <div className="plugin-summary">
          <button className="plugin-name" type="button" aria-expanded={shown}
            onClick={() => setOpen(current => ({ ...current, [pack.id]: !shown }))}>
            <strong><Arrow aria-hidden size={14} /> {catalogDefault(t, 'pack.' + pack.id + '.name', pack.name)}</strong>
            <span>{members.map(member => member.name).join(' · ')}</span>
          </button>
          <span className="pill ok">{t('plugin.installedTab.active')} · {members.length}</span>
        </div>
      </div>,
      ...members.map(member => children(member, !shown)),
    ];
  })}</>;
}
