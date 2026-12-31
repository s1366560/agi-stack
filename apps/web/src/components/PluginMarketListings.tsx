import type { ReactElement } from 'react';
import type { MarketPackSummaryDto } from '@/generated/MarketPackSummaryDto';
import type { MarketPluginSummaryDto } from '@/generated/MarketPluginSummaryDto';
import { useI18n } from '@/i18n/localeRuntime';
import { incompatibleProfile } from './pluginRequirements';
import { PluginMarketPacks, type PluginMarketPacksProps } from './PluginMarketPacks';

type Listing = { item: MarketPluginSummaryDto } | {
  pack: MarketPackSummaryDto;
  members: MarketPluginSummaryDto[];
};

type ListingsProps = Partial<PluginMarketPacksProps> & {
  listings: Listing[];
  children: (item: MarketPluginSummaryDto) => ReactElement;
};

// Only replace fresh official listings the user can see together. A search,
// custom source, update, incompatible release or partial page keeps its own CTA.
function canGroup(item: MarketPluginSummaryDto, profile?: string) {
  const status = item.resolution?.status;
  return !item.installed && !item.update_available && !!item.install_spec && !incompatibleProfile(item.platforms,profile) &&
    (item.index_id === 'agistack-github' || item.index_id === 'agistack-official') &&
    (!item.compatibility || item.compatibility.state === 'compatible') &&
    status !== 'upgrade_required' && status !== 'update_requires_upgrade' && status !== 'unsupported_or_unknown';
}

export function marketListings(items: MarketPluginSummaryDto[], packs: MarketPackSummaryDto[],
  allItems = items, profile?: string): Listing[] {
  const bundles = packs.flatMap(pack => {
    if (pack.category !== 'bundle' || pack.total_count - pack.installed_count < 2) return [];
    const releases = allItems.filter(item => !item.installed && pack.plugin_ids.includes(item.id));
    if (releases.length !== pack.total_count - pack.installed_count ||
      releases.some(item => !canGroup(item, profile) || item.index_id !== releases[0].index_id)) return [];
    const members = releases.filter(item => items.includes(item));
    if (members.length < 2) return [];
    // Automations carries signed components in a single root and needs the
    // dedicated takeover review. Never substitute a generic batch approval.
    if (pack.id === 'agistack.automations' && !members.some(item => item.id === pack.id)) return [];
    return [{ pack, members }];
  });
  return items.flatMap<Listing>(item => {
    const bundle = bundles.find(candidate => candidate.members.includes(item));
    if (!bundle) return [{ item }];
    return bundle.members[0] === item ? [bundle] : [];
  });
}

export function PluginMarketListings({
  listings, onPlanInstall, onBatchInstall, canManageGrants, writesPaused, children,
}: ListingsProps) {
  const { t } = useI18n();
  return <>{listings.map(listing => {
    if ('item' in listing) return children(listing.item);
    const { pack, members } = listing;
    if (!onPlanInstall || !onBatchInstall) return members.map(children);
    const root = pack.id === 'agistack.automations' ? members.find(item => item.id === pack.id) : undefined;
    return (
      <div key={'pack:' + pack.id} data-plugin-item={members[0].id} className="market-bundle">
        {root ? children(root) : <PluginMarketPacks packs={[pack]} canManageGrants={canManageGrants}
          writesPaused={writesPaused} onPlanInstall={onPlanInstall} onBatchInstall={onBatchInstall} />}
        <details>
          <summary>{t('plugin.catalog.bundle.separate')}</summary>
          {members.filter(item => item !== root).map(children)}
        </details>
      </div>
    );
  })}</>;
}
